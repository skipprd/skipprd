//! Grouped writes end to end against a filesystem catalog.

use super::*;
use arrow::array::{ArrayRef, Int64Array};
use arrow::datatypes::{DataType, Field};
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use futures::TryStreamExt;
use iceberg::io::FileIO;
use iceberg::spec::{
    ManifestListWriter, ManifestWriterBuilder, NestedField, PrimitiveType, Schema, Transform, Type,
    UnboundPartitionSpec,
};
use iceberg::TableCreation;
use serde_json::json;
use skippr_iceberg_catalog_fs::FsCatalog;
use skippr_runtime_sdk::plugins::{
    DataSink, GroupedBatchReader, GroupedBatchReaderConfig, GroupedSinkWriteContext,
    LiveWalSegments, SinkCallResult,
};
use skippr_runtime_sdk::protocol::RuntimeOutputLayout;
use skippr_runtime_sdk::protocol::RuntimeWalPartRef;
use skippr_runtime_sdk::wal_slice_ref::{decode_wal_slices, WalSliceRef, SNAPSHOT_WAL_SLICES};
use std::collections::BTreeSet;

skippr_runtime_sdk::declare_sink_spec!(
    GroupedTestSpec,
    skippr_runtime_sdk::plugins::cdc::sink_capabilities::SKIPPRLAKE,
    skippr_runtime_sdk::plugins::TransactionalTableCommit,
    alter = skippr_runtime_sdk::plugins::AlterSupport::Iceberg
);

pub(crate) const NAMESPACE: &str = "orders";

/// Counts trait-level `load_table` calls; the catalog's own internal reads
/// inside `update_table` are not routed through it.
#[derive(Debug)]
pub(crate) struct CountingCatalog {
    inner: FsCatalog,
    loads: std::sync::atomic::AtomicUsize,
    /// Next `update_table` calls that fail with `CatalogCommitConflicts`.
    conflicts: std::sync::atomic::AtomicUsize,
}

impl CountingCatalog {
    fn new(inner: FsCatalog) -> Self {
        Self {
            inner,
            loads: Default::default(),
            conflicts: Default::default(),
        }
    }

    pub fn loads(&self) -> usize {
        self.loads.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn inject_conflicts(&self, count: usize) {
        self.conflicts
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl Catalog for CountingCatalog {
    async fn list_namespaces(
        &self,
        parent: Option<&NamespaceIdent>,
    ) -> iceberg::Result<Vec<NamespaceIdent>> {
        self.inner.list_namespaces(parent).await
    }
    async fn create_namespace(
        &self,
        namespace: &NamespaceIdent,
        properties: HashMap<String, String>,
    ) -> iceberg::Result<iceberg::Namespace> {
        self.inner.create_namespace(namespace, properties).await
    }
    async fn get_namespace(
        &self,
        namespace: &NamespaceIdent,
    ) -> iceberg::Result<iceberg::Namespace> {
        self.inner.get_namespace(namespace).await
    }
    async fn namespace_exists(&self, namespace: &NamespaceIdent) -> iceberg::Result<bool> {
        self.inner.namespace_exists(namespace).await
    }
    async fn update_namespace(
        &self,
        namespace: &NamespaceIdent,
        properties: HashMap<String, String>,
    ) -> iceberg::Result<()> {
        self.inner.update_namespace(namespace, properties).await
    }
    async fn drop_namespace(&self, namespace: &NamespaceIdent) -> iceberg::Result<()> {
        self.inner.drop_namespace(namespace).await
    }
    async fn list_tables(&self, namespace: &NamespaceIdent) -> iceberg::Result<Vec<TableIdent>> {
        self.inner.list_tables(namespace).await
    }
    async fn create_table(
        &self,
        namespace: &NamespaceIdent,
        creation: TableCreation,
    ) -> iceberg::Result<iceberg::table::Table> {
        self.inner.create_table(namespace, creation).await
    }
    async fn load_table(&self, table: &TableIdent) -> iceberg::Result<iceberg::table::Table> {
        self.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.load_table(table).await
    }
    async fn drop_table(&self, table: &TableIdent) -> iceberg::Result<()> {
        self.inner.drop_table(table).await
    }
    async fn table_exists(&self, table: &TableIdent) -> iceberg::Result<bool> {
        self.inner.table_exists(table).await
    }
    async fn rename_table(&self, src: &TableIdent, dest: &TableIdent) -> iceberg::Result<()> {
        self.inner.rename_table(src, dest).await
    }
    async fn register_table(
        &self,
        table: &TableIdent,
        metadata_location: String,
    ) -> iceberg::Result<iceberg::table::Table> {
        self.inner.register_table(table, metadata_location).await
    }
    async fn update_table(
        &self,
        commit: iceberg::TableCommit,
    ) -> iceberg::Result<iceberg::table::Table> {
        let conflicted = self
            .conflicts
            .fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |left| left.checked_sub(1),
            )
            .is_ok();
        if conflicted {
            return Err(iceberg::Error::new(
                iceberg::ErrorKind::CatalogCommitConflicts,
                "injected conflict",
            ));
        }
        self.inner.update_table(commit).await
    }
}

pub(crate) struct Harness {
    pub dir: tempfile::TempDir,
    pub counting: Arc<CountingCatalog>,
    pub catalog: Arc<dyn Catalog>,
    pub writer: IcebergWriter<GroupedTestSpec>,
}

impl Harness {
    pub async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let counting = Arc::new(CountingCatalog::new(
            FsCatalog::new(Self::warehouse_of(&dir), FileIO::new_with_fs()).unwrap(),
        ));
        let catalog: Arc<dyn Catalog> = counting.clone();
        catalog
            .create_namespace(&NamespaceIdent::new("lake".into()), HashMap::new())
            .await
            .unwrap();
        let writer = Self::writer_for(&dir, Arc::clone(&catalog)).await;
        Self {
            dir,
            counting,
            catalog,
            writer,
        }
    }

    fn warehouse_of(dir: &tempfile::TempDir) -> String {
        format!("file://{}", dir.path().display())
    }

    pub async fn with_clock(now_ms: fn() -> i64) -> Self {
        let mut harness = Self::new().await;
        harness.writer.now_ms = now_ms;
        harness
    }

    /// Another writer process on the same table, with its own table cache.
    pub async fn peer_writer(&self) -> IcebergWriter<GroupedTestSpec> {
        Self::writer_for(&self.dir, Arc::clone(&self.catalog)).await
    }

    /// A new migrate process: catalog is on disk, schema_state is empty.
    pub async fn migrate_writer(&self) -> IcebergWriter<GroupedTestSpec> {
        Self::bare_writer(&self.dir, Arc::clone(&self.catalog)).await
    }

    async fn writer_for(
        dir: &tempfile::TempDir,
        catalog: Arc<dyn Catalog>,
    ) -> IcebergWriter<GroupedTestSpec> {
        let writer = Self::bare_writer(dir, catalog).await;
        let metadata: OutputMetadata = serde_json::from_value(json!({
            "out_field_name": "",
            "determined_type": "record",
            "determined_type_values": "",
            "fields": {
                "id": {
                    "out_field_name": "id",
                    "determined_type": "long",
                    "determined_type_values": "",
                    "field_id": 1,
                    "schema_id": 1,
                    "lineage_id": "orders:id",
                    "nullable": false,
                    "default_value": null,
                    "fields": {}
                }
            }
        }))
        .unwrap();
        writer
            .install_schema_snapshot(&RuntimeSchemaState {
                version: 1,
                namespaces: BTreeMap::from([(NAMESPACE.to_string(), metadata)]),
                namespace_versions: BTreeMap::from([(NAMESPACE.to_string(), 1)]),
            })
            .await
            .unwrap();
        writer
    }

    async fn bare_writer(
        dir: &tempfile::TempDir,
        catalog: Arc<dyn Catalog>,
    ) -> IcebergWriter<GroupedTestSpec> {
        let warehouse = Self::warehouse_of(dir);
        IcebergWriter::<GroupedTestSpec>::new(
            RuntimeExecutionContext {
                pipeline_name: "p".to_string(),
                workspace_name: "w".to_string(),
                data_dir: dir.path().display().to_string(),
                execution_mode: Default::default(),
                output_layout: Default::default(),
                inject_fields: BTreeMap::new(),
                pipeline_type: Default::default(),
            },
            RuntimeBinding::Primary,
            "lake".to_string(),
            catalog,
            IcebergWriterConfig {
                policies: SinkWritePolicySupport {
                    supports_merge_by_key: true,
                    supports_replace_partition: true,
                    supports_replace_table: true,
                },
                table_namespace: "lake".to_string(),
                location_root: format!("{warehouse}/lake"),
            },
        )
        .await
        .unwrap()
    }

    pub fn ident(&self) -> TableIdent {
        TableIdent::new(
            NamespaceIdent::new("lake".into()),
            self.writer.table_name(NAMESPACE),
        )
    }

    pub async fn table(&self) -> iceberg::table::Table {
        self.catalog.load_table(&self.ident()).await.unwrap()
    }

    /// One grouped compaction named `key` over WAL segment `seg-{key}`.
    pub async fn write(&self, key: &str, ids: std::ops::Range<i64>) -> SinkCallResult {
        self.write_with(&self.writer, key, ids).await
    }

    pub async fn write_with(
        &self,
        writer: &IcebergWriter<GroupedTestSpec>,
        key: &str,
        ids: std::ops::Range<i64>,
    ) -> SinkCallResult {
        self.write_fenced(writer, key, ids, None).await
    }

    pub async fn write_fenced(
        &self,
        writer: &IcebergWriter<GroupedTestSpec>,
        key: &str,
        ids: std::ops::Range<i64>,
        live: Option<LiveWalSegments>,
    ) -> SinkCallResult {
        self.write_rows(writer, key, ids.collect(), live, None, None)
            .await
    }

    pub async fn write_rows(
        &self,
        writer: &IcebergWriter<GroupedTestSpec>,
        key: &str,
        ids: Vec<i64>,
        live: Option<LiveWalSegments>,
        source_contract: Option<&SourceNamespaceContract>,
        cdc_ctx: Option<&skippr_runtime_sdk::plugins::cdc::SyncContext>,
    ) -> SinkCallResult {
        self.try_write_rows(writer, key, ids, live, source_contract, cdc_ctx)
            .await
            .unwrap()
    }

    pub async fn try_write_rows(
        &self,
        writer: &IcebergWriter<GroupedTestSpec>,
        key: &str,
        ids: Vec<i64>,
        live: Option<LiveWalSegments>,
        source_contract: Option<&SourceNamespaceContract>,
        cdc_ctx: Option<&skippr_runtime_sdk::plugins::cdc::SyncContext>,
    ) -> Result<SinkCallResult, std::io::Error> {
        let wal_refs = vec![RuntimeWalPartRef {
            segment_id: format!("seg-{key}"),
            source: format!("wal://seg-{key}"),
            start: 0,
            len: 1,
            sink_ref: "data_sinks.lake".to_string(),
            namespace: NAMESPACE.to_string(),
            partition: String::new(),
            time: None,
            schema_fingerprint: "fp".to_string(),
            cdc_meta_hash: None,
        }];
        let ctx = GroupedSinkWriteContext::try_from(SinkWriteContext {
            filename: format!("namespace={NAMESPACE}"),
            compaction_id: format!("compaction-{key}"),
            idempotency_key: format!("apply-{key}"),
            wal_refs,
            write_semantics: skippr_runtime_sdk::plugins::SinkWriteSemantics::ExactOnce,
            schema_fingerprint: "fp".to_string(),
            cdc_ctx,
            source_contract,
            sync_phase: skippr_runtime_sdk::plugins::cdc::derive_sync_phase_from_ctx(
                cdc_ctx,
                skippr_runtime_sdk::plugins::cdc::SourceIngestPhase::SnapshotOrFiniteBatch,
            ),
        })
        .unwrap()
        .with_live_wal_segments(live);
        let schema = Arc::new(ArrowSchema::new(vec![Field::new(
            "id",
            DataType::Int64,
            false,
        )]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Int64Array::from_iter_values(ids))],
        )
        .unwrap();
        let stream: SendableRecordBatchStream = Box::pin(RecordBatchStreamAdapter::new(
            schema,
            futures::stream::iter(vec![Ok(batch)]),
        ));
        let reader = GroupedBatchReader::new(
            stream,
            ctx.grouping_key.clone(),
            GroupedBatchReaderConfig::default(),
        );
        writer.sync_grouped_call_result(reader, ctx).await
    }

    pub async fn native_write(&self, filename: &str, ids: Vec<i64>) {
        let schema = Arc::new(ArrowSchema::new(vec![Field::new(
            "id",
            DataType::Int64,
            false,
        )]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Int64Array::from_iter_values(ids))],
        )
        .unwrap();
        let stream: SendableRecordBatchStream = Box::pin(RecordBatchStreamAdapter::new(
            schema,
            futures::stream::iter(vec![Ok(batch)]),
        ));
        self.writer
            .sync(stream, filename.to_string(), None)
            .await
            .unwrap();
    }

    pub fn warehouse_data_dir(&self) -> PathBuf {
        let location = self.writer.table_location(NAMESPACE);
        PathBuf::from(location.strip_prefix("file://").unwrap()).join("data")
    }

    pub async fn native_write_batch(&self, filename: &str, batch: RecordBatch) {
        let schema = batch.schema();
        let stream: SendableRecordBatchStream = Box::pin(RecordBatchStreamAdapter::new(
            schema,
            futures::stream::iter(vec![Ok(batch)]),
        ));
        self.writer
            .sync(stream, filename.to_string(), None)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn grouped_write_reports_bytes_objects_and_phase_latency() {
    let harness = Harness::new().await;

    let applied = harness.write("1", 0..3).await;

    assert_eq!(applied.outcome, SinkWriteOutcome::Applied);
    assert_eq!(applied.stats.rows, None);
    assert_eq!(applied.stats.objects, Some(1));
    assert!(applied.stats.bytes.is_some_and(|bytes| bytes > 0));
    assert!(applied.stats.upload_duration_ms.is_some());
    assert!(applied.stats.commit_duration_ms.is_some());

    let replay = harness.write("1", 0..3).await;
    assert_eq!(replay.outcome, SinkWriteOutcome::AlreadyApplied);
    assert_eq!(replay.stats, SinkWriteStats::default());
}

#[tokio::test]
async fn warm_grouped_commit_does_not_reload_the_table() {
    let harness = Harness::new().await;
    harness.write("1", 0..3).await;

    let before = harness.counting.loads();
    let applied = harness.write("2", 3..6).await;

    assert_eq!(applied.outcome, SinkWriteOutcome::Applied);
    assert_eq!(harness.counting.loads(), before);
    assert_eq!(harness.table().await.metadata().snapshots().count(), 2);
}

#[tokio::test]
async fn stale_cached_table_reloads_and_keeps_both_commits() {
    let harness = Harness::new().await;
    harness.write("1", 0..3).await;
    let peer = harness.peer_writer().await;
    assert_eq!(
        harness.write_with(&peer, "2", 3..6).await.outcome,
        SinkWriteOutcome::Applied
    );

    let applied = harness.write("3", 6..9).await;

    assert_eq!(applied.outcome, SinkWriteOutcome::Applied);
    let table = harness.table().await;
    assert_eq!(table.metadata().snapshots().count(), 3);
    let summary = table.metadata().current_snapshot().unwrap().summary();
    assert_eq!(
        summary
            .additional_properties
            .get("total-records")
            .map(String::as_str),
        Some("9")
    );
}

pub(crate) async fn scanned_ids(table: &iceberg::table::Table) -> Vec<i64> {
    use futures::TryStreamExt;
    let batches: Vec<RecordBatch> = table
        .scan()
        .select_all()
        .build()
        .unwrap()
        .to_arrow()
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    let mut ids: Vec<i64> = batches
        .iter()
        .flat_map(|batch| {
            batch
                .column_by_name("id")
                .unwrap()
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .values()
                .to_vec()
        })
        .collect();
    ids.sort_unstable();
    ids
}

pub(crate) async fn manifest_count(table: &iceberg::table::Table) -> usize {
    table
        .metadata()
        .current_snapshot()
        .unwrap()
        .load_manifest_list(table.file_io(), table.metadata())
        .await
        .unwrap()
        .entries()
        .len()
}

#[tokio::test]
async fn five_hundred_grouped_commits_keep_the_manifest_list_bounded() {
    let harness = Harness::new().await;
    for i in 0..500_i64 {
        let applied = harness.write(&i.to_string(), i..i + 1).await;
        assert_eq!(applied.outcome, SinkWriteOutcome::Applied);
    }

    let table = harness.table().await;
    let manifests = manifest_count(&table).await;
    assert!(manifests <= 101, "manifests={manifests}");
    assert_eq!(scanned_ids(&table).await, (0..500).collect::<Vec<_>>());
}

fn a_day_and_an_hour_from_now() -> i64 {
    wall_clock_ms() + 25 * 60 * 60 * 1000
}

fn live(segment_ids: &[&str]) -> Option<LiveWalSegments> {
    Some(LiveWalSegments::new(
        segment_ids.iter().map(|id| id.to_string()),
    ))
}

fn snapshot_wal_slices(table: &iceberg::table::Table) -> BTreeSet<WalSliceRef> {
    let mut slices = BTreeSet::new();
    for snapshot in table.metadata().snapshots() {
        if let Some(value) = snapshot
            .summary()
            .additional_properties
            .get(SNAPSHOT_WAL_SLICES)
        {
            slices.extend(decode_wal_slices(value).unwrap());
        }
    }
    slices
}

fn metadata_files(harness: &Harness, prefix: &str) -> usize {
    let dir = harness
        .dir
        .path()
        .join("lake")
        .join(harness.writer.table_name(NAMESPACE))
        .join("metadata");
    std::fs::read_dir(dir)
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(prefix)
        })
        .count()
}

#[tokio::test]
async fn expiry_keeps_live_wal_and_newest_snapshots_and_every_row() {
    let harness = Harness::with_clock(a_day_and_an_hour_from_now).await;
    for i in 0..130_i64 {
        let applied = harness
            .write_fenced(&harness.writer, &i.to_string(), i..i + 1, live(&["seg-5"]))
            .await;
        assert_eq!(applied.outcome, SinkWriteOutcome::Applied);
    }

    let table = harness.table().await;
    let snapshots = table.metadata().snapshots().count();
    assert!(snapshots > 100 && snapshots < 130, "snapshots={snapshots}");
    let mut sequence_numbers: Vec<i64> = table
        .metadata()
        .snapshots()
        .map(|snapshot| snapshot.sequence_number())
        .collect();
    sequence_numbers.sort_unstable();
    let newest = &sequence_numbers[sequence_numbers.len() - 100..];
    assert_eq!(newest[99] - newest[0], 99, "the newest 100 are all kept");
    let slices = snapshot_wal_slices(&table);
    assert!(slices.contains(&WalSliceRef::try_from_parts("seg-5", 0).unwrap()));
    assert!(slices.contains(&WalSliceRef::try_from_parts("seg-129", 0).unwrap()));
    assert!(!slices.contains(&WalSliceRef::try_from_parts("seg-0", 0).unwrap()));
    assert_eq!(metadata_files(&harness, "snap-"), snapshots);
    assert_eq!(scanned_ids(&table).await, (0..130).collect::<Vec<_>>());
}

#[tokio::test]
async fn crash_window_replay_of_a_live_segment_is_already_committed_after_expiry() {
    let harness = Harness::with_clock(a_day_and_an_hour_from_now).await;
    for i in 0..130_i64 {
        harness
            .write_fenced(&harness.writer, &i.to_string(), i..i + 1, live(&["seg-5"]))
            .await;
    }
    let (_, manifest) = harness
        .writer
        .idempotency_manifest_location(NAMESPACE, "apply-5")
        .unwrap()
        .parts();
    std::fs::remove_file(manifest).unwrap();

    let replay = harness
        .write_fenced(&harness.peer_writer().await, "5", 5..6, live(&["seg-5"]))
        .await;

    assert_eq!(replay.outcome, SinkWriteOutcome::AlreadyApplied);
    assert_eq!(
        scanned_ids(&harness.table().await).await,
        (0..130).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn expiry_without_a_fence_keeps_all_history() {
    let harness = Harness::with_clock(a_day_and_an_hour_from_now).await;
    for i in 0..120_i64 {
        harness.write(&i.to_string(), i..i + 1).await;
    }

    assert_eq!(snapshot_wal_slices(&harness.table().await).len(), 120);
}

async fn referenced_manifests(table: &iceberg::table::Table) -> std::collections::BTreeSet<String> {
    let mut paths = std::collections::BTreeSet::new();
    for snapshot in table.metadata().snapshots() {
        let list = snapshot
            .load_manifest_list(table.file_io(), table.metadata())
            .await
            .unwrap();
        for manifest in list.entries() {
            let name = manifest.manifest_path.rsplit('/').next().unwrap();
            paths.insert(name.to_string());
        }
    }
    paths
}

#[tokio::test]
async fn expiry_with_merged_manifests_deletes_exactly_the_unreferenced_manifests() {
    let harness = Harness::with_clock(a_day_and_an_hour_from_now).await;
    for i in 0..260_i64 {
        harness
            .write_fenced(&harness.writer, &i.to_string(), i..i + 1, live(&[]))
            .await;
    }

    let table = harness.table().await;
    let on_disk: std::collections::BTreeSet<String> = std::fs::read_dir(
        harness
            .dir
            .path()
            .join("lake")
            .join(harness.writer.table_name(NAMESPACE))
            .join("metadata"),
    )
    .unwrap()
    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
    .filter(|name| name.ends_with(".avro") && !name.starts_with("snap-"))
    .collect();
    assert!(table.metadata().snapshots().count() < 260);
    assert_eq!(on_disk, referenced_manifests(&table).await);
    let metadata_window = table.metadata().metadata_log().len() + 1;
    assert!(metadata_window <= 101, "metadata_window={metadata_window}");
    assert_eq!(metadata_files(&harness, "version-hint"), 1);
    assert_eq!(metadata_files(&harness, "v"), metadata_window + 1);
    assert_eq!(metadata_files(&harness, "00"), metadata_window);
    assert_eq!(scanned_ids(&table).await, (0..260).collect::<Vec<_>>());
}

#[tokio::test]
#[ignore = "long-history run: cargo test -p skippr-iceberg-writer two_thousand -- --ignored --nocapture"]
async fn two_thousand_commit_history_keeps_metadata_flat() {
    const COMMITS: i64 = 2_000;
    const WINDOW: usize = 200;
    let harness = Harness::with_clock(a_day_and_an_hour_from_now).await;
    let mut samples: Vec<(u64, u128)> = Vec::new();
    for i in 0..COMMITS {
        let started = std::time::Instant::now();
        harness
            .write_fenced(&harness.writer, &i.to_string(), i..i + 1, live(&[]))
            .await;
        let commit_ms = started.elapsed().as_millis();
        let table = harness.table().await;
        let location = table.metadata_location().unwrap();
        let bytes = std::fs::metadata(location.trim_start_matches("file://"))
            .unwrap()
            .len();
        samples.push((bytes, commit_ms));
    }
    let windows: Vec<(u64, f64)> = samples
        .chunks(WINDOW)
        .map(|window| {
            let bytes = window.iter().map(|(bytes, _)| *bytes).max().unwrap();
            let ms = window.iter().map(|(_, ms)| *ms as f64).sum::<f64>() / window.len() as f64;
            (bytes, ms)
        })
        .collect();
    for (index, (bytes, ms)) in windows.iter().enumerate() {
        println!(
            "commits {:>4}..{:>4}: max metadata.json {:>7} bytes, mean commit {:>6.1} ms",
            index * WINDOW,
            (index + 1) * WINDOW,
            bytes,
            ms
        );
    }
    let table = harness.table().await;
    println!(
        "final: snapshots={} manifests={} live data files={}",
        table.metadata().snapshots().count(),
        manifest_count(&table).await,
        table
            .metadata()
            .current_snapshot()
            .unwrap()
            .summary()
            .additional_properties
            .get("total-data-files")
            .unwrap()
    );
    let steady = windows[1].0;
    let last = windows.last().unwrap().0;
    assert!(
        last <= steady + steady / 4,
        "metadata grew from {steady} to {last} bytes"
    );
    assert_eq!(scanned_ids(&table).await, (0..COMMITS).collect::<Vec<_>>());
}

#[tokio::test]
async fn grouped_file_location_keeps_an_absolute_file_warehouse() {
    let harness = Harness::new().await;
    let table = harness.writer.table_location(NAMESPACE);
    let root = parse_object_location(&table).unwrap();
    let (bucket, prefix) = root.parts();
    assert!(bucket.is_empty());
    assert!(prefix.starts_with('/'), "{prefix}");

    let (bucket, key, uri) = harness
        .writer
        .grouped_file_location(NAMESPACE, PendingFileContent::Data, "roll")
        .unwrap();
    assert!(bucket.is_empty());
    assert_eq!(key, format!("{prefix}/data/roll.parquet"));
    assert_eq!(uri, format!("file://{key}"));
}

#[tokio::test]
async fn two_native_appends_with_the_same_filename_keep_every_row() {
    let harness = Harness::new().await;
    let filename = format!("namespace={NAMESPACE}");
    harness.native_write(&filename, vec![0, 1, 2]).await;
    harness.native_write(&filename, vec![3, 4, 5]).await;

    let warehouse = harness.dir.path();
    let files: Vec<PathBuf> = std::fs::read_dir(harness.warehouse_data_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("parquet"))
        .collect();
    assert_eq!(files.len(), 2, "files={files:?}");
    assert!(
        files
            .iter()
            .all(|path| path.is_absolute() && path.starts_with(warehouse)),
        "files={files:?} warehouse={warehouse:?}"
    );
    assert_eq!(
        scanned_ids(&harness.table().await).await,
        vec![0, 1, 2, 3, 4, 5]
    );
}

fn time_partition_metadata() -> serde_json::Value {
    json!({
        "out_field_name": "",
        "determined_type": "record",
        "determined_type_values": "",
        "fields": {
            "id": {
                "out_field_name": "id",
                "determined_type": "long",
                "determined_type_values": "",
                "field_id": 1,
                "schema_id": 1,
                "lineage_id": "orders:id",
                "nullable": false,
                "default_value": null,
                "fields": {}
            },
            "event_ts": {
                "out_field_name": "event_ts",
                "determined_type": "timestamp",
                "determined_type_values": "",
                "field_id": 2,
                "schema_id": 1,
                "lineage_id": "orders:event_ts",
                "nullable": false,
                "default_value": null,
                "fields": {}
            }
        }
    })
}

async fn time_partition_harness(metadata: serde_json::Value) -> Harness {
    time_partition_harness_for(metadata, RuntimeBinding::Primary, NAMESPACE, &["event_ts"]).await
}

async fn time_partition_harness_layout(
    metadata: serde_json::Value,
    binding: RuntimeBinding,
    namespace: &str,
    layout: RuntimeOutputLayout,
) -> Harness {
    time_partition_harness_with(metadata, binding, namespace, layout).await
}

async fn time_partition_harness_for(
    metadata: serde_json::Value,
    binding: RuntimeBinding,
    namespace: &str,
    time_fields: &[&str],
) -> Harness {
    time_partition_harness_with(
        metadata,
        binding,
        namespace,
        RuntimeOutputLayout {
            time_partition_granularity: Some("day".into()),
            batch_time_fields: time_fields
                .iter()
                .map(|field| (*field).to_string())
                .collect(),
            ..RuntimeOutputLayout::default()
        },
    )
    .await
}

async fn time_partition_harness_with(
    metadata: serde_json::Value,
    binding: RuntimeBinding,
    namespace: &str,
    layout: RuntimeOutputLayout,
) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let counting = Arc::new(CountingCatalog::new(
        FsCatalog::new(
            format!("file://{}", dir.path().display()),
            FileIO::new_with_fs(),
        )
        .unwrap(),
    ));
    let catalog: Arc<dyn Catalog> = counting.clone();
    catalog
        .create_namespace(&NamespaceIdent::new("lake".into()), HashMap::new())
        .await
        .unwrap();
    let warehouse = format!("file://{}", dir.path().display());
    let writer = IcebergWriter::<GroupedTestSpec>::new(
        RuntimeExecutionContext {
            pipeline_name: "p".to_string(),
            workspace_name: "w".to_string(),
            data_dir: dir.path().display().to_string(),
            execution_mode: Default::default(),
            output_layout: layout,
            inject_fields: BTreeMap::new(),
            pipeline_type: Default::default(),
        },
        binding,
        "lake".to_string(),
        Arc::clone(&catalog),
        IcebergWriterConfig {
            policies: SinkWritePolicySupport {
                supports_merge_by_key: true,
                supports_replace_partition: true,
                supports_replace_table: true,
            },
            table_namespace: "lake".to_string(),
            location_root: format!("{warehouse}/lake"),
        },
    )
    .await
    .unwrap();
    let metadata: OutputMetadata = serde_json::from_value(metadata).unwrap();
    writer
        .install_schema_snapshot(&RuntimeSchemaState {
            version: 1,
            namespaces: BTreeMap::from([(namespace.to_string(), metadata)]),
            namespace_versions: BTreeMap::from([(namespace.to_string(), 1)]),
        })
        .await
        .unwrap();
    Harness {
        dir,
        counting,
        catalog,
        writer,
    }
}

fn assert_hidden_time_spec(table: &iceberg::table::Table, source: &str, transform: Transform) {
    let iceberg_schema = table.metadata().current_schema();
    for name in ["year", "month", "day", "hour", "minute"] {
        assert!(
            iceberg_schema.field_by_name(name).is_none(),
            "Iceberg must not materialize calendar column {name}"
        );
    }
    let source_field = iceberg_schema
        .field_by_name(source)
        .unwrap_or_else(|| panic!("missing {source}"));
    let spec = table.metadata().default_partition_spec();
    let time_fields: Vec<_> = spec
        .fields()
        .iter()
        .filter(|field| field.source_id == source_field.id)
        .collect();
    assert_eq!(time_fields.len(), 1, "spec={:?}", spec.fields());
    assert_eq!(time_fields[0].transform, transform);
}

#[tokio::test]
async fn iceberg_day_unit_creates_day_transform_without_calendar_columns() {
    let harness = time_partition_harness(time_partition_metadata()).await;
    let filename = format!("namespace={NAMESPACE}");
    let posix = 1_794_063_845i64;
    let schema = Arc::new(ArrowSchema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("event_ts", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(vec![1i64])) as ArrayRef,
            Arc::new(Int64Array::from(vec![posix])) as ArrayRef,
        ],
    )
    .unwrap();
    harness.native_write_batch(&filename, batch).await;

    let table = harness.table().await;
    assert_hidden_time_spec(&table, "event_ts", Transform::Day);
    let iceberg_schema = table.metadata().current_schema();
    assert!(matches!(
        iceberg_schema
            .field_by_name("event_ts")
            .unwrap()
            .field_type
            .as_ref(),
        Type::Primitive(PrimitiveType::Timestamp)
    ));

    let batches: Vec<RecordBatch> = table
        .scan()
        .select_all()
        .build()
        .unwrap()
        .to_arrow()
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert!(batches[0].column_by_name("year").is_none());
    assert!(batches[0].column_by_name("day").is_none());
    assert_eq!(batches[0].num_rows(), 1);
}

#[tokio::test]
async fn iceberg_source_year_column_is_not_a_time_partition() {
    let mut metadata = time_partition_metadata();
    metadata["fields"]["year"] = json!({
        "out_field_name": "year",
        "determined_type": "long",
        "determined_type_values": "",
        "field_id": 3,
        "schema_id": 1,
        "lineage_id": "orders:year",
        "nullable": false,
        "default_value": null,
        "fields": {}
    });
    let harness = time_partition_harness(metadata).await;
    let filename = format!("namespace={NAMESPACE}");
    let schema = Arc::new(ArrowSchema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("event_ts", DataType::Int64, false),
        Field::new("year", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(vec![1i64])) as ArrayRef,
            Arc::new(Int64Array::from(vec![1_794_063_845i64])) as ArrayRef,
            Arc::new(Int64Array::from(vec![1999i64])) as ArrayRef,
        ],
    )
    .unwrap();
    harness.native_write_batch(&filename, batch).await;
    let table = harness.table().await;
    let spec = table.metadata().default_partition_spec();
    assert_eq!(spec.fields().len(), 1);
    assert_eq!(spec.fields()[0].transform, Transform::Day);
    let year = table
        .metadata()
        .current_schema()
        .field_by_name("year")
        .unwrap();
    assert!(matches!(
        year.field_type.as_ref(),
        Type::Primitive(PrimitiveType::Long)
    ));
}

fn numeric_time_metadata() -> serde_json::Value {
    json!({
        "out_field_name": "",
        "determined_type": "record",
        "determined_type_values": "",
        "fields": {
            "id": {
                "out_field_name": "id",
                "determined_type": "long",
                "determined_type_values": "",
                "field_id": 1,
                "schema_id": 1,
                "lineage_id": "orders:id",
                "nullable": false,
                "default_value": null,
                "fields": {}
            },
            "time": {
                "out_field_name": "time",
                "determined_type": "timestamp",
                "determined_type_values": "",
                "field_id": 2,
                "schema_id": 1,
                "lineage_id": "orders:time",
                "nullable": false,
                "default_value": null,
                "fields": {}
            }
        }
    })
}

fn deadletter_metadata() -> serde_json::Value {
    json!({
        "out_field_name": "",
        "determined_type": "record",
        "determined_type_values": "",
        "fields": {
            "id": {
                "out_field_name": "id",
                "determined_type": "string",
                "determined_type_values": "",
                "field_id": 1,
                "schema_id": 1,
                "lineage_id": "dl:id",
                "nullable": false,
                "default_value": null,
                "fields": {}
            },
            "namespace": {
                "out_field_name": "namespace",
                "determined_type": "string",
                "determined_type_values": "",
                "field_id": 2,
                "schema_id": 1,
                "lineage_id": "dl:namespace",
                "nullable": false,
                "default_value": null,
                "fields": {}
            },
            "record": {
                "out_field_name": "record",
                "determined_type": "string",
                "determined_type_values": "",
                "field_id": 3,
                "schema_id": 1,
                "lineage_id": "dl:record",
                "nullable": false,
                "default_value": null,
                "fields": {}
            },
            "error": {
                "out_field_name": "error",
                "determined_type": "string",
                "determined_type_values": "",
                "field_id": 4,
                "schema_id": 1,
                "lineage_id": "dl:error",
                "nullable": false,
                "default_value": null,
                "fields": {}
            },
            "event_time": {
                "out_field_name": "event_time",
                "determined_type": "long",
                "determined_type_values": "",
                "field_id": 5,
                "schema_id": 1,
                "lineage_id": "dl:event_time",
                "nullable": true,
                "default_value": null,
                "fields": {}
            }
        }
    })
}

#[tokio::test]
async fn iceberg_stamps_posix_millis_on_numeric_time_field() {
    let harness = time_partition_harness_for(
        numeric_time_metadata(),
        RuntimeBinding::Primary,
        NAMESPACE,
        &["time"],
    )
    .await;
    let filename = format!("namespace={NAMESPACE}");
    let posix = 1_794_063_845i64;
    let schema = Arc::new(ArrowSchema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("time", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(vec![1i64])) as ArrayRef,
            Arc::new(Int64Array::from(vec![posix * 1000])) as ArrayRef,
        ],
    )
    .unwrap();
    harness.native_write_batch(&filename, batch).await;

    let table = harness.table().await;
    let batches: Vec<RecordBatch> = table
        .scan()
        .select_all()
        .build()
        .unwrap()
        .to_arrow()
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert!(batches[0].column_by_name("day").is_none());
    assert_hidden_time_spec(&table, "time", Transform::Day);
}

#[tokio::test]
async fn iceberg_deadletter_does_not_identity_partition_by_time() {
    let namespace = skippr_runtime_sdk::sink_compat::deadletter::table_name_for_pipeline("p");
    let harness = time_partition_harness_for(
        deadletter_metadata(),
        RuntimeBinding::Deadletter,
        &namespace,
        &["time"],
    )
    .await;
    let filename = format!("namespace={namespace}");
    let schema = Arc::new(ArrowSchema::new(vec![
        Field::new("id", DataType::Utf8, false),
        Field::new("namespace", DataType::Utf8, false),
        Field::new("record", DataType::Utf8, false),
        Field::new("error", DataType::Utf8, false),
        Field::new("event_time", DataType::Int64, true),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(arrow::array::StringArray::from(vec!["row-1"])) as ArrayRef,
            Arc::new(arrow::array::StringArray::from(vec!["device_modify"])) as ArrayRef,
            Arc::new(arrow::array::StringArray::from(vec!["{}"])) as ArrayRef,
            Arc::new(arrow::array::StringArray::from(vec![
                "missing or unresolvable event time",
            ])) as ArrayRef,
            Arc::new(Int64Array::from(vec![None::<i64>])) as ArrayRef,
        ],
    )
    .unwrap();
    harness.native_write_batch(&filename, batch).await;

    let ident = TableIdent::new(
        NamespaceIdent::new("lake".into()),
        harness.writer.table_name(&namespace),
    );
    let table = harness.catalog.load_table(&ident).await.unwrap();
    assert!(
        table
            .metadata()
            .current_schema()
            .field_by_name("year")
            .is_none(),
        "deadletter Iceberg tables must stay unpartitioned"
    );
    assert!(table
        .metadata()
        .default_partition_spec()
        .fields()
        .is_empty());
    let batches: Vec<RecordBatch> = table
        .scan()
        .select_all()
        .build()
        .unwrap()
        .to_arrow()
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(batches[0].num_rows(), 1);
}

fn skippr_event_time_metadata() -> serde_json::Value {
    json!({
        "out_field_name": "",
        "determined_type": "record",
        "determined_type_values": "",
        "fields": {
            "id": {
                "out_field_name": "id",
                "determined_type": "long",
                "determined_type_values": "",
                "field_id": 1,
                "schema_id": 1,
                "lineage_id": "orders:id",
                "nullable": false,
                "default_value": null,
                "fields": {}
            },
            "_skippr_event_time": {
                "out_field_name": "_skippr_event_time",
                "determined_type": "timestamp",
                "determined_type_values": "",
                "field_id": 2,
                "schema_id": 1,
                "lineage_id": "orders:_skippr_event_time",
                "nullable": false,
                "default_value": null,
                "fields": {}
            }
        }
    })
}

#[tokio::test]
async fn iceberg_day_unit_stamps_from_skippr_event_time() {
    let harness = time_partition_harness_for(
        skippr_event_time_metadata(),
        RuntimeBinding::Primary,
        NAMESPACE,
        &["_skippr_event_time"],
    )
    .await;
    let filename = format!("namespace={NAMESPACE}");
    let posix = 1_794_063_845i64;
    let schema = Arc::new(ArrowSchema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("_skippr_event_time", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(vec![1i64])) as ArrayRef,
            Arc::new(Int64Array::from(vec![posix])) as ArrayRef,
        ],
    )
    .unwrap();
    harness.native_write_batch(&filename, batch).await;
    let table = harness.table().await;
    let batches: Vec<RecordBatch> = table
        .scan()
        .select_all()
        .build()
        .unwrap()
        .to_arrow()
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert!(batches[0].column_by_name("day").is_none());
    assert_hidden_time_spec(&table, "_skippr_event_time", Transform::Day);
}

#[tokio::test]
async fn missing_skippr_event_time_fail_closes_day_partition() {
    let harness = time_partition_harness_for(
        skippr_event_time_metadata(),
        RuntimeBinding::Primary,
        NAMESPACE,
        &["_skippr_event_time"],
    )
    .await;
    let filename = format!("namespace={NAMESPACE}");
    let schema = Arc::new(ArrowSchema::new(vec![Field::new(
        "id",
        DataType::Int64,
        false,
    )]));
    let batch = RecordBatch::try_new(
        schema,
        vec![Arc::new(Int64Array::from(vec![1i64])) as ArrayRef],
    )
    .unwrap();
    let err = {
        let stream: SendableRecordBatchStream = Box::pin(RecordBatchStreamAdapter::new(
            batch.schema(),
            futures::stream::iter(vec![Ok(batch)]),
        ));
        harness
            .writer
            .sync(stream, filename, None)
            .await
            .unwrap_err()
    };
    assert!(
        err.to_string()
            .contains("missing or unresolvable event time"),
        "{err}"
    );
}

fn rmc_time_metadata() -> serde_json::Value {
    let mut metadata = time_partition_metadata();
    metadata["fields"]["detail_rmc"] = json!({
        "out_field_name": "detail_rmc",
        "determined_type": "string",
        "determined_type_values": "",
        "field_id": 3,
        "schema_id": 1,
        "lineage_id": "orders:rmc",
        "nullable": false,
        "default_value": null,
        "fields": {}
    });
    metadata
}

#[tokio::test]
async fn iceberg_identity_rmc_then_day_time() {
    let harness = time_partition_harness_layout(
        rmc_time_metadata(),
        RuntimeBinding::Primary,
        NAMESPACE,
        RuntimeOutputLayout {
            partition_fields: vec!["detail.rmc".into()],
            time_partition_granularity: Some("day".into()),
            batch_time_fields: vec!["event_ts".into()],
            ..RuntimeOutputLayout::default()
        },
    )
    .await;
    let filename = format!("namespace={NAMESPACE}");
    let schema = Arc::new(ArrowSchema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("event_ts", DataType::Int64, false),
        Field::new("detail_rmc", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(vec![1i64])) as ArrayRef,
            Arc::new(Int64Array::from(vec![1_794_063_845i64])) as ArrayRef,
            Arc::new(arrow::array::StringArray::from(vec!["EU1"])) as ArrayRef,
        ],
    )
    .unwrap();
    harness.native_write_batch(&filename, batch).await;
    let table = harness.table().await;
    let spec = table.metadata().default_partition_spec();
    assert_eq!(spec.fields().len(), 2);
    assert_eq!(spec.fields()[0].transform, Transform::Identity);
    assert_eq!(spec.fields()[1].transform, Transform::Day);
}

#[tokio::test]
async fn iceberg_minute_unit_fail_closes() {
    let harness = time_partition_harness_layout(
        time_partition_metadata(),
        RuntimeBinding::Primary,
        NAMESPACE,
        RuntimeOutputLayout {
            time_partition_granularity: Some("minute".into()),
            batch_time_fields: vec!["event_ts".into()],
            ..RuntimeOutputLayout::default()
        },
    )
    .await;
    let filename = format!("namespace={NAMESPACE}");
    let schema = Arc::new(ArrowSchema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("event_ts", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(vec![1i64])) as ArrayRef,
            Arc::new(Int64Array::from(vec![1_794_063_845i64])) as ArrayRef,
        ],
    )
    .unwrap();
    let err = {
        let stream: SendableRecordBatchStream = Box::pin(RecordBatchStreamAdapter::new(
            batch.schema(),
            futures::stream::iter(vec![Ok(batch)]),
        ));
        harness
            .writer
            .sync(stream, filename, None)
            .await
            .unwrap_err()
    };
    assert!(err.to_string().contains("no minute()"), "{err}");
}

#[tokio::test]
async fn iceberg_hour_on_date_fail_closes() {
    let mut metadata = time_partition_metadata();
    metadata["fields"]["event_ts"]["determined_type"] = json!("date");
    let harness = time_partition_harness_layout(
        metadata,
        RuntimeBinding::Primary,
        NAMESPACE,
        RuntimeOutputLayout {
            time_partition_granularity: Some("hour".into()),
            batch_time_fields: vec!["event_ts".into()],
            ..RuntimeOutputLayout::default()
        },
    )
    .await;
    let filename = format!("namespace={NAMESPACE}");
    let schema = Arc::new(ArrowSchema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("event_ts", DataType::Date32, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(vec![1i64])) as ArrayRef,
            Arc::new(arrow::array::Date32Array::from(vec![20_764i32])) as ArrayRef,
        ],
    )
    .unwrap();
    let err = {
        let stream: SendableRecordBatchStream = Box::pin(RecordBatchStreamAdapter::new(
            batch.schema(),
            futures::stream::iter(vec![Ok(batch)]),
        ));
        harness
            .writer
            .sync(stream, filename, None)
            .await
            .unwrap_err()
    };
    assert!(
        err.to_string().contains("hour() requires timestamp"),
        "{err}"
    );
}

#[tokio::test]
async fn iceberg_hour_month_year_hidden_transforms() {
    for (unit, transform) in [
        ("hour", Transform::Hour),
        ("month", Transform::Month),
        ("year", Transform::Year),
    ] {
        let harness = time_partition_harness_layout(
            time_partition_metadata(),
            RuntimeBinding::Primary,
            NAMESPACE,
            RuntimeOutputLayout {
                time_partition_granularity: Some(unit.into()),
                batch_time_fields: vec!["event_ts".into()],
                ..RuntimeOutputLayout::default()
            },
        )
        .await;
        let filename = format!("namespace={NAMESPACE}");
        let schema = Arc::new(ArrowSchema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("event_ts", DataType::Int64, false),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![1i64])) as ArrayRef,
                Arc::new(Int64Array::from(vec![1_794_063_845i64])) as ArrayRef,
            ],
        )
        .unwrap();
        harness.native_write_batch(&filename, batch).await;
        assert_hidden_time_spec(&harness.table().await, "event_ts", transform);
    }
}

#[tokio::test]
async fn iceberg_mixed_days_in_one_file_fail_closed() {
    let harness = time_partition_harness(time_partition_metadata()).await;
    let filename = format!("namespace={NAMESPACE}");
    let schema = Arc::new(ArrowSchema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("event_ts", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(vec![1i64, 2])) as ArrayRef,
            Arc::new(Int64Array::from(vec![1_794_063_845i64, 1_794_149_645i64])) as ArrayRef,
        ],
    )
    .unwrap();
    let err = {
        let stream: SendableRecordBatchStream = Box::pin(RecordBatchStreamAdapter::new(
            batch.schema(),
            futures::stream::iter(vec![Ok(batch)]),
        ));
        harness
            .writer
            .sync(stream, filename, None)
            .await
            .unwrap_err()
    };
    assert!(err.to_string().contains("mixes partition values"), "{err}");
}

#[tokio::test]
async fn iceberg_recreate_when_live_spec_is_identity_calendar_ints() {
    let harness = time_partition_harness(time_partition_metadata()).await;
    let schema = Schema::builder()
        .with_schema_id(0)
        .with_fields(vec![
            NestedField::required(1, "id", Type::Primitive(PrimitiveType::Long)).into(),
            NestedField::required(2, "event_ts", Type::Primitive(PrimitiveType::Timestamp)).into(),
            NestedField::required(3, "year", Type::Primitive(PrimitiveType::Int)).into(),
            NestedField::required(4, "month", Type::Primitive(PrimitiveType::Int)).into(),
            NestedField::required(5, "day", Type::Primitive(PrimitiveType::Int)).into(),
        ])
        .build()
        .unwrap();
    let mut builder = UnboundPartitionSpec::builder();
    builder = builder
        .add_partition_field(3, "year", Transform::Identity)
        .unwrap()
        .add_partition_field(4, "month", Transform::Identity)
        .unwrap()
        .add_partition_field(5, "day", Transform::Identity)
        .unwrap();
    let creation = TableCreation::builder()
        .name(harness.writer.table_name(NAMESPACE))
        .schema(schema)
        .partition_spec_opt(Some(builder.build()))
        .build();
    let creation = TableCreation {
        location: Some(harness.writer.table_location(NAMESPACE)),
        ..creation
    };
    harness
        .catalog
        .create_table(&NamespaceIdent::new("lake".into()), creation)
        .await
        .unwrap();

    let filename = format!("namespace={NAMESPACE}");
    let arrow = Arc::new(ArrowSchema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("event_ts", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        arrow,
        vec![
            Arc::new(Int64Array::from(vec![1i64])) as ArrayRef,
            Arc::new(Int64Array::from(vec![1_794_063_845i64])) as ArrayRef,
        ],
    )
    .unwrap();
    harness.native_write_batch(&filename, batch).await;
    let table = harness.table().await;
    assert_hidden_time_spec(&table, "event_ts", Transform::Day);
    for calendar in ["year", "month", "day"] {
        assert!(
            table
                .metadata()
                .current_schema()
                .field_by_name(calendar)
                .is_none(),
            "{calendar}"
        );
    }
}

fn alter_field(name: &str, ty: &str, field_id: i32) -> serde_json::Value {
    json!({
        "out_field_name": name,
        "determined_type": ty,
        "determined_type_values": "",
        "field_id": field_id,
        "schema_id": 1,
        "lineage_id": format!("orders:{name}"),
        "nullable": false,
        "default_value": null,
        "fields": {}
    })
}

fn alter_metadata(fields: serde_json::Value) -> OutputMetadata {
    serde_json::from_value(json!({
        "out_field_name": "",
        "determined_type": "record",
        "determined_type_values": "",
        "fields": fields
    }))
    .unwrap()
}

#[tokio::test]
async fn apply_alter_renames_live_schema_without_rewrite() {
    let harness = Harness::new().await;
    harness.write("alter-src", 0..2).await;
    let table = harness.table().await;
    let field_id = table
        .metadata()
        .current_schema()
        .field_by_name("id")
        .unwrap()
        .id;
    let metadata = alter_metadata(json!({ "id": alter_field("id", "long", field_id) }));
    <IcebergWriter<GroupedTestSpec> as DataSink>::apply_alter(
        &harness.writer,
        NAMESPACE,
        &metadata,
        &committed_rename("id", "order_id", field_id, 1, SkipprDataType::Long),
    )
    .await
    .unwrap();
    let renamed = harness.table().await;
    let schema = renamed.metadata().current_schema();
    assert_eq!(schema.field_by_name("order_id").unwrap().id, field_id);
    assert!(schema.field_by_name("id").is_none());
}

#[tokio::test]
async fn apply_alter_merge_rewrites_live_data_files() {
    let harness = Harness::new().await;
    let metadata = alter_metadata(json!({
        "id": alter_field("id", "long", 1),
        "extra": alter_field("extra", "long", 2)
    }));
    harness
        .writer
        .install_schema_snapshot(&RuntimeSchemaState {
            version: 2,
            namespaces: BTreeMap::from([(NAMESPACE.to_string(), metadata.clone())]),
            namespace_versions: BTreeMap::from([(NAMESPACE.to_string(), 2)]),
        })
        .await
        .unwrap();
    let schema = Arc::new(ArrowSchema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("extra", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(vec![1i64, 2])) as ArrayRef,
            Arc::new(Int64Array::from(vec![10i64, 20])) as ArrayRef,
        ],
    )
    .unwrap();
    harness
        .native_write_batch(&format!("namespace={NAMESPACE}"), batch)
        .await;
    let table = harness.table().await;
    let id = table
        .metadata()
        .current_schema()
        .field_by_name("id")
        .unwrap()
        .id;
    let extra = table
        .metadata()
        .current_schema()
        .field_by_name("extra")
        .unwrap()
        .id;
    let before = table
        .metadata()
        .current_snapshot()
        .map(|snap| snap.snapshot_id());
    let migrate = harness.migrate_writer().await;
    <IcebergWriter<GroupedTestSpec> as DataSink>::apply_alter(
        &migrate,
        NAMESPACE,
        &metadata,
        &committed_merge("extra", "id", extra, id, 0, SkipprDataType::Long),
    )
    .await
    .unwrap();
    let merged = harness.table().await;
    let schema = merged.metadata().current_schema();
    assert_eq!(schema.field_by_name("id").unwrap().id, id);
    assert!(schema.field_by_name("extra").is_none());
    let after = merged
        .metadata()
        .current_snapshot()
        .map(|snap| snap.snapshot_id());
    assert_ne!(before, after);
}

#[tokio::test]
async fn apply_alter_rename_keeps_equality_deletes() {
    let harness = Harness::new().await;
    let contract = SourceNamespaceContract {
        namespace: NAMESPACE.to_string(),
        primary_key: vec![FieldPath::single("id")],
        cursor: None,
        partition_key: Vec::new(),
        write_policy: WritePolicy::MergeByKey,
        refresh_window: None,
        description: String::new(),
        semantics: None,
    };
    harness
        .write_rows(&harness.writer, "1", vec![1], None, Some(&contract), None)
        .await;
    harness
        .write_rows(&harness.writer, "2", vec![1], None, Some(&contract), None)
        .await;
    let table = harness.table().await;
    let field_id = table
        .metadata()
        .current_schema()
        .field_by_name("id")
        .unwrap()
        .id;
    let metadata = alter_metadata(json!({ "id": alter_field("id", "long", field_id) }));
    <IcebergWriter<GroupedTestSpec> as DataSink>::apply_alter(
        &harness.writer,
        NAMESPACE,
        &metadata,
        &committed_rename("id", "order_id", field_id, 0, SkipprDataType::Long),
    )
    .await
    .unwrap();
    let renamed = harness.table().await;
    let schema = renamed.metadata().current_schema();
    assert_eq!(schema.field_by_name("order_id").unwrap().id, field_id);
    assert!(schema.field_by_name("id").is_none());
}

async fn append_position_delete_manifest(table: &iceberg::table::Table) {
    let snapshot = table.metadata().current_snapshot().unwrap();
    let schema = table.metadata().current_schema().clone();
    let spec = table.metadata().default_partition_spec().as_ref().clone();
    let file_io = table.file_io();
    let delete_manifest_path = format!(
        "{}/metadata/alter-pos-del-manifest.avro",
        table.metadata().location()
    );
    let mut writer = ManifestWriterBuilder::new(
        file_io.new_output(&delete_manifest_path).unwrap(),
        Some(snapshot.snapshot_id()),
        None,
        schema,
        spec,
    )
    .build_v2_deletes();
    let pos = DataFileBuilder::default()
        .content(DataContentType::PositionDeletes)
        .file_path(format!(
            "{}/data/alter-pos-del.parquet",
            table.metadata().location()
        ))
        .file_format(DataFileFormat::Parquet)
        .file_size_in_bytes(100)
        .record_count(1)
        .partition_spec_id(table.metadata().default_partition_spec_id())
        .partition(Struct::empty())
        .build()
        .unwrap();
    writer.add_file(pos, snapshot.sequence_number()).unwrap();
    let delete_manifest = writer.write_manifest_file().await.unwrap();
    let list = snapshot
        .load_manifest_list(file_io, table.metadata())
        .await
        .unwrap();
    let mut entries = list.entries().to_vec();
    entries.push(delete_manifest);
    let mut list_writer = ManifestListWriter::v2(
        file_io.new_output(snapshot.manifest_list()).unwrap(),
        snapshot.snapshot_id(),
        snapshot.parent_snapshot_id(),
        snapshot.sequence_number(),
    );
    list_writer.add_manifests(entries.into_iter()).unwrap();
    list_writer.close().await.unwrap();
}

#[tokio::test]
async fn apply_alter_rename_rejects_position_deletes() {
    let harness = Harness::new().await;
    harness.write("1", 0..2).await;
    let table = harness.table().await;
    append_position_delete_manifest(&table).await;
    let field_id = table
        .metadata()
        .current_schema()
        .field_by_name("id")
        .unwrap()
        .id;
    let metadata = alter_metadata(json!({ "id": alter_field("id", "long", field_id) }));
    let err = <IcebergWriter<GroupedTestSpec> as DataSink>::apply_alter(
        &harness.writer,
        NAMESPACE,
        &metadata,
        &committed_rename("id", "order_id", field_id, 0, SkipprDataType::Long),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("position delete"), "{err}");
}

#[tokio::test]
async fn leftover_legacy_grouped_object_is_not_replayed() {
    let harness = Harness::new().await;
    let table_location = format!("file://{}/lake/{}", harness.dir.path().display(), NAMESPACE);
    let (bucket, table_prefix) = super::parse_object_location(&table_location)
        .unwrap()
        .parts();
    assert!(bucket.is_empty(), "{bucket}");
    let keys = super::legacy_grouped_object_keys(&table_prefix, "apply-legacy");
    let leftover = std::path::PathBuf::from(&keys[0]);
    if let Some(parent) = leftover.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&leftover, b"leftover-grouped").unwrap();
    let err = harness
        .try_write_rows(&harness.writer, "legacy", vec![1], None, None, None)
        .await
        .unwrap_err();
    let _ = std::fs::remove_file(&leftover);
    assert!(
        err.to_string()
            .contains("legacy grouped compaction objects are not replayed"),
        "{err}"
    );
}

async fn evolve_fixture(harness: &Harness) -> (iceberg::table::Table, Schema) {
    let live = Schema::builder()
        .with_schema_id(0)
        .with_fields(vec![NestedField::optional(
            1,
            "id",
            Type::Primitive(PrimitiveType::Long),
        )
        .into()])
        .build()
        .unwrap();
    let creation = TableCreation::builder()
        .name(harness.writer.table_name(NAMESPACE))
        .schema(live)
        .build();
    let creation = TableCreation {
        location: Some(harness.writer.table_location(NAMESPACE)),
        ..creation
    };
    let table = harness
        .catalog
        .create_table(&NamespaceIdent::new("lake".into()), creation)
        .await
        .unwrap();
    let desired = Schema::builder()
        .with_schema_id(0)
        .with_fields(vec![
            NestedField::optional(1, "id", Type::Primitive(PrimitiveType::Long)).into(),
            NestedField::optional(2, "region", Type::Primitive(PrimitiveType::String)).into(),
        ])
        .build()
        .unwrap();
    (table, desired)
}

#[tokio::test]
async fn schema_evolve_retries_catalog_conflict_until_published_columns_land() {
    let harness = Harness::new().await;
    let (table, desired) = evolve_fixture(&harness).await;
    harness.counting.inject_conflicts(1);
    let evolved = super::ensure_live_table_has_published_schema(
        harness.catalog.as_ref(),
        table,
        NAMESPACE,
        &desired,
    )
    .await
    .unwrap();
    assert!(evolved
        .metadata()
        .current_schema()
        .field_by_name("region")
        .is_some());
}

#[tokio::test]
async fn schema_evolve_fails_closed_when_conflicts_outlast_attempts() {
    let harness = Harness::new().await;
    let (table, desired) = evolve_fixture(&harness).await;
    harness.counting.inject_conflicts(usize::MAX);
    let err = super::ensure_live_table_has_published_schema(
        harness.catalog.as_ref(),
        table,
        NAMESPACE,
        &desired,
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("left published columns missing"),
        "{err}"
    );
}

#[tokio::test]
async fn create_race_on_existing_table_adds_missing_published_fields() {
    let harness = Harness::new().await;
    let (_, desired) = evolve_fixture(&harness).await;
    let table = harness
        .writer
        .create_table_with_iceberg_schema(harness.catalog.as_ref(), NAMESPACE, desired)
        .await
        .unwrap();
    assert!(table
        .metadata()
        .current_schema()
        .field_by_name("region")
        .is_some());
}
