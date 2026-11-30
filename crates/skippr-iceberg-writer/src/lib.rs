pub use skippr_runtime_sdk::{
    converters, discover, helpers, ingest, lineage, metrics, plugins, serdes,
};

#[path = "../../../plugins/shared/cdc_encode.rs"]
pub mod cdc_encode;

#[path = "../../../plugins/shared/parquet_util.rs"]
pub mod parquet_util;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::marker::PhantomData;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll as TaskPoll};
use std::time::Duration;

use arrow::array::{
    Array, ArrayRef, BooleanArray, Date32Array, Int32Array, Int64Array, RecordBatch, StringArray,
    TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
    TimestampSecondArray, UInt32Array,
};
use arrow::compute::{filter_record_batch, take};
use arrow::datatypes::{Schema as ArrowSchema, SchemaRef};
use arrow::util::display::array_value_to_string;
use async_trait::async_trait;
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::operation::get_object::GetObjectError;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
use aws_sdk_s3::Client as S3Client;
use datafusion::error::DataFusionError;
use datafusion::execution::SendableRecordBatchStream;
use datafusion::physical_plan::RecordBatchStream;
use futures::stream::FuturesUnordered;
use futures::Stream;
use futures::StreamExt;
use futures::TryStreamExt;
use iceberg::spec::{
    DataContentType, DataFileBuilder, DataFileFormat, Datum, ListType, Literal, MapType,
    NestedField, PartitionField, PrimitiveLiteral, PrimitiveType, Schema, Struct, StructType,
    Transform, Type,
};
use iceberg::transaction::{ApplyTransactionAction, Transaction};
use iceberg::transform::create_transform_function;
use iceberg::{Catalog, NamespaceIdent, TableCreation, TableIdent};
use parquet::arrow::PARQUET_FIELD_ID_META_KEY;
use serde_derive::{Deserialize, Serialize};
use skippr_iceberg_catalog::to_iceberg_s3_uri;
use skippr_object_writer::{
    CompletionMetadata, MultipartUpload, ObjectPartReceipt, ObjectWriteBackend, ObjectWriteError,
    ObjectWriteRequest, ObjectWriteSession, ObjectWriterConfig, PartMetadata,
};
use tokio::sync::{Mutex, RwLock};
use tracing::{info, warn};

mod history;
mod maintenance;
mod snapshot_commit;
mod time_partition;
use skippr_runtime_sdk::wal_slice_ref::{encode_wal_slices, SNAPSHOT_WAL_SLICES};
pub use time_partition::layout_partition_spec;

const ICEBERG_FILE_MAX_ROWS: usize = 100_000;
const ICEBERG_FILE_MAX_INPUT_BYTES: usize = 64 * 1024 * 1024;
const SNAPSHOT_FILE_MAX_ROWS: usize = 400_000;
const SNAPSHOT_FILE_MAX_INPUT_BYTES: usize = 256 * 1024 * 1024;
const SNAPSHOT_COMPACTION_IDS: &str = "skippr.compaction-ids";
const ICEBERG_MAX_FILE_WRITES_IN_FLIGHT: usize = 4;
const ICEBERG_CDC_STATE_SHARDS: u8 = skippr_cdc::ICEBERG_CDC_STATE_SHARDS;
const ICEBERG_MAX_ENVELOPE_KEYS: usize = 1_000_000;
const ICEBERG_GROUPED_PENDING_VERSION: u32 = 2;
const SNAPSHOT_COMPACTION_ID: &str = "skippr.compaction-id";
const SNAPSHOT_IDEMPOTENCY_KEY: &str = "skippr.idempotency-key";
const SNAPSHOT_SCHEMA_FINGERPRINT: &str = "skippr.schema-fingerprint";
const SNAPSHOT_WAL_FINGERPRINT: &str = "skippr.wal-refs-fingerprint-v2";
const SNAPSHOT_WAL_REF_COUNT: &str = "skippr.wal-ref-count";
const ALTER_SEQ: &str = "skippr.alter-seq";

fn snapshot_must_park(snapshot: bool, has_equality_deletes: bool) -> io::Result<bool> {
    if snapshot && has_equality_deletes {
        return Err(io::Error::other(
            "Iceberg snapshot grouped writes cannot include equality deletes",
        ));
    }
    Ok(snapshot)
}

use skippr_runtime_sdk::discover::schema_alter::{apply_alter, CanonicalAlter, CommittedAlter};

#[cfg(test)]
fn test_origin() -> skippr_runtime_sdk::discover::schema_alter::AlterOrigin {
    use skippr_runtime_sdk::discover::schema_alter::{
        AlterOrigin, MigrationDirection, MigrationId,
    };
    AlterOrigin {
        migration: MigrationId::new("test"),
        direction: MigrationDirection::Up,
    }
}

#[cfg(test)]
fn test_column(
    name: &str,
    id: i32,
    ty: SkipprDataType,
) -> skippr_runtime_sdk::discover::schema_alter::AlterColumn {
    use skippr_runtime_sdk::discover::schema_alter::{AlterColumn, FlattenMode, OutputName};
    AlterColumn {
        name: OutputName::parse_sql(FlattenMode::Nested, name).expect("test column"),
        id,
        ty,
    }
}

#[cfg(test)]
fn committed_rename(
    from: &str,
    to_leaf: &str,
    id: i32,
    seq: u64,
    ty: SkipprDataType,
) -> CommittedAlter {
    CommittedAlter {
        origin: test_origin(),
        seq,
        alter: CanonicalAlter::Rename {
            column: test_column(from, id, ty),
            to_leaf: to_leaf.to_string(),
        },
    }
}

#[cfg(test)]
fn committed_merge(
    src: &str,
    dst: &str,
    src_id: i32,
    dst_id: i32,
    seq: u64,
    ty: SkipprDataType,
) -> CommittedAlter {
    CommittedAlter {
        origin: test_origin(),
        seq,
        alter: CanonicalAlter::Merge {
            src: test_column(src, src_id, ty.clone()),
            dst: test_column(dst, dst_id, ty),
        },
    }
}
use skippr_runtime_sdk::discover::{OutputMetadata, SkipprDataType};
use skippr_runtime_sdk::plugins::alter_ddl::InstalledDestSchema;
use skippr_runtime_sdk::plugins::cdc::SyncPhase;
use skippr_runtime_sdk::plugins::source_contract::{
    ensure_source_contract_for_policy, namespace_source_contract, validate_write_policy_for_sink,
    FieldPath, SinkWritePolicySupport, SourceNamespaceContract, WritePolicy,
};
use skippr_runtime_sdk::plugins::{
    AlterSupport, DataSink, SinkCallResult, SinkPreflightOutcome, SinkSpec, SinkWriteContext,
    SinkWriteOutcome,
};
use skippr_runtime_sdk::protocol::{
    RuntimeBinding, RuntimeExecutionContext, RuntimeSchemaState, SchemaDelta, SinkWriteStats,
};
use skippr_runtime_sdk::sink_compat::{deadletter, BufferChunker};
use skippr_runtime_sdk::sink_idempotency::{manifest_object_name, ObjectWriteManifest};

/// Everything the writer needs that is not the catalog itself. Plugins resolve their own
/// config into this; the writer never sees plugin config, catalog kind or query engine.
#[derive(Clone, Debug)]
pub struct IcebergWriterConfig {
    /// Which non-append write policies this sink may execute.
    pub policies: SinkWritePolicySupport,
    /// Iceberg namespace that holds sink-managed tables.
    pub table_namespace: String,
    /// `{warehouse}/{table_namespace}`. Every table lives at `{location_root}/{table_name}`.
    pub location_root: String,
}

#[derive(Clone)]
struct CachedIcebergTable {
    schema_version: u64,
    table: iceberg::table::Table,
}

pub struct IcebergWriter<S: SinkSpec> {
    context: RuntimeExecutionContext,
    binding: RuntimeBinding,
    #[allow(dead_code)]
    buffer_name: String,
    config: IcebergWriterConfig,
    s3_client: S3Client,
    schema_state: RwLock<InstalledDestSchema>,
    catalog: Arc<dyn Catalog>,
    table_cache: RwLock<HashMap<String, CachedIcebergTable>>,
    table_lanes: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    snapshot_commits: Mutex<HashMap<String, SnapshotCommitState>>,
    maintenance_idle: Mutex<HashMap<String, maintenance::TableTotals>>,
    /// Epoch milliseconds; injected so history expiry is deterministic in tests.
    now_ms: fn() -> i64,
    _spec: PhantomData<fn() -> S>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PendingFileContent {
    Data,
    EqualityDeletes,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct PendingIcebergFile {
    content: PendingFileContent,
    file_uri: String,
    rows: u64,
    bytes: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    equality_ids: Vec<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    partition: Vec<Option<StoredPartitionValue>>,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(untagged)]
enum StoredPartitionValue {
    Bool(bool),
    Int(i64),
    String(String),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct IcebergGroupedPending {
    version: u32,
    manifest: ObjectWriteManifest,
    namespace: String,
    /// Producing process clock. Kept on the receipt for replay identity; apply
    /// uses currently installed namespace metadata from the schema family.
    schema_version: u64,
    transport_chunk_count: u32,
    rows: u64,
    files: Vec<PendingIcebergFile>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    state_delta: BTreeMap<String, StoredWinnerFile>,
}

/// Outputs uploaded for one maintenance plan, kept until its commit lands.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct MaintenanceReceipt {
    starting_snapshot_id: i64,
    fingerprint: String,
    files: Vec<PendingIcebergFile>,
}

struct MaintenanceOutputs<'a> {
    namespace: &'a str,
    identity_prefix: String,
    date_fields: Arc<HashSet<String>>,
    iceberg_schema: Arc<Schema>,
    partition_spec: Arc<iceberg::spec::PartitionSpec>,
    require_homogeneous: bool,
}

struct GroupedCommitResult {
    table: iceberg::table::Table,
    already_committed: bool,
}

struct ParkedSnapshotWrite {
    pending: IcebergGroupedPending,
    upload_duration: Option<Duration>,
    reply: Option<tokio::sync::oneshot::Sender<Result<SinkCallResult, String>>>,
}

struct SnapshotCommitState {
    queue: snapshot_commit::SnapshotTableQueue,
    parked: Vec<ParkedSnapshotWrite>,
}

enum SnapshotParkResult {
    Wait(tokio::sync::oneshot::Receiver<Result<SinkCallResult, String>>),
    Flush(Vec<ParkedSnapshotWrite>),
}

impl SnapshotCommitState {
    fn new() -> Self {
        Self {
            queue: snapshot_commit::SnapshotTableQueue::new(),
            parked: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct StoredWinnerFile {
    order: String,
    seq: u64,
    ordinal: u32,
    row: u64,
}

/// Live shard names are `{shard:02}.json`. Staged names include a unique
/// infix. Vacuum deletes a staged object after the grace period when no live
/// catalog entry names it.
pub(crate) const CDC_STATE_STAGE_GRACE_MS: i64 = 60 * 60 * 1000;

pub(crate) fn cdc_staged_object_may_delete(file_name: &str, age_ms: i64, grace_ms: i64) -> bool {
    let live = file_name.len() == 7 && file_name.ends_with(".json");
    !live && age_ms >= grace_ms
}

impl StoredWinnerFile {
    fn stored(&self) -> Result<skippr_cdc::StoredWinner, String> {
        let order = hex::decode(&self.order).map_err(|err| err.to_string())?;
        Ok(skippr_cdc::StoredWinner {
            order,
            tie: skippr_cdc::Tie {
                seq: self.seq,
                ordinal: self.ordinal,
                row: self.row,
            },
        })
    }

    fn incoming_replaces(&self, incoming: &Self) -> Result<bool, String> {
        if self.order.len() != incoming.order.len() {
            return Err(format!(
                "CDC order token width changed from {} to {}",
                self.order.len(),
                incoming.order.len()
            ));
        }
        Ok(skippr_cdc::beats(&incoming.stored()?, &self.stored()?))
    }
}

fn apply_cdc_state_delta(
    loaded: &mut BTreeMap<String, StoredWinnerFile>,
    updates: &[(&String, &StoredWinnerFile)],
) -> Result<(), String> {
    for (business_key, incoming) in updates {
        let should_update = loaded
            .get(*business_key)
            .map(|seen| seen.incoming_replaces(incoming))
            .transpose()?
            .unwrap_or(true);
        if should_update {
            loaded.insert((*business_key).clone(), (*incoming).clone());
        }
    }
    Ok(())
}

fn content_etag(bytes: &[u8]) -> String {
    format!("\"{}\"", hex::encode(md5::compute(bytes).0))
}

#[derive(Default)]
struct CdcStateSession {
    loaded_shards: HashMap<u8, LoadedCdcStateShard>,
    delta: BTreeMap<String, StoredWinnerFile>,
}

struct LoadedCdcStateShard {
    values: BTreeMap<String, StoredWinnerFile>,
    etag: Option<String>,
}

#[derive(Clone)]
struct S3ObjectWriteBackend {
    client: S3Client,
    bucket: String,
}

impl S3ObjectWriteBackend {
    fn upload_key<'a>(&self, upload: &'a MultipartUpload) -> Result<&'a str, io::Error> {
        upload
            .metadata
            .get("object_key")
            .map(String::as_str)
            .ok_or_else(|| io::Error::other("S3 multipart upload is missing object_key metadata"))
    }
}

#[async_trait]
impl ObjectWriteBackend for S3ObjectWriteBackend {
    type Error = io::Error;

    async fn begin(&self, request: &ObjectWriteRequest) -> Result<MultipartUpload, Self::Error> {
        let output = self
            .client
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(&request.object_key)
            .content_type(&request.content_type)
            .send()
            .await
            .map_err(|err| io::Error::other(format!("create multipart upload failed: {err}")))?;
        let upload_id = output
            .upload_id()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| io::Error::other("S3 create multipart upload returned no upload id"))?
            .to_string();
        Ok(MultipartUpload {
            upload_id,
            metadata: BTreeMap::from([("object_key".to_string(), request.object_key.clone())]),
        })
    }

    async fn upload_part(
        &self,
        upload: &MultipartUpload,
        part_number: u32,
        bytes: bytes::Bytes,
    ) -> Result<PartMetadata, Self::Error> {
        let part_number = i32::try_from(part_number)
            .map_err(|_| io::Error::other("S3 multipart part number overflowed i32"))?;
        let output = self
            .client
            .upload_part()
            .bucket(&self.bucket)
            .key(self.upload_key(upload)?)
            .upload_id(&upload.upload_id)
            .part_number(part_number)
            .body(ByteStream::from(bytes))
            .send()
            .await
            .map_err(|err| io::Error::other(format!("upload multipart part failed: {err}")))?;
        Ok(PartMetadata {
            etag: output.e_tag().map(str::to_string),
            checksum: output.checksum_sha256().map(str::to_string),
            metadata: BTreeMap::new(),
        })
    }

    async fn complete(
        &self,
        upload: &MultipartUpload,
        parts: &[ObjectPartReceipt],
    ) -> Result<CompletionMetadata, Self::Error> {
        let completed_parts = parts
            .iter()
            .map(|part| {
                let part_number = i32::try_from(part.part_number)
                    .map_err(|_| io::Error::other("S3 multipart part number overflowed i32"))?;
                Ok(CompletedPart::builder()
                    .set_e_tag(part.etag.clone())
                    .part_number(part_number)
                    .build())
            })
            .collect::<Result<Vec<_>, io::Error>>()?;
        let output = self
            .client
            .complete_multipart_upload()
            .bucket(&self.bucket)
            .key(self.upload_key(upload)?)
            .upload_id(&upload.upload_id)
            .multipart_upload(
                CompletedMultipartUpload::builder()
                    .set_parts(Some(completed_parts))
                    .build(),
            )
            .send()
            .await
            .map_err(|err| io::Error::other(format!("complete multipart upload failed: {err}")))?;
        Ok(CompletionMetadata {
            etag: output.e_tag().map(str::to_string),
            checksum: output.checksum_sha256().map(str::to_string),
            version_id: output.version_id().map(str::to_string),
            metadata: BTreeMap::new(),
        })
    }

    async fn abort(&self, upload: &MultipartUpload) -> Result<(), Self::Error> {
        self.client
            .abort_multipart_upload()
            .bucket(&self.bucket)
            .key(self.upload_key(upload)?)
            .upload_id(&upload.upload_id)
            .send()
            .await
            .map_err(|err| io::Error::other(format!("abort multipart upload failed: {err}")))?;
        Ok(())
    }
}

impl<S: SinkSpec> skippr_runtime_sdk::plugins::HasSinkSpec for IcebergWriter<S> {
    type Spec = S;
}

#[async_trait]
impl<S: SinkSpec> DataSink for IcebergWriter<S> {
    async fn preflight(
        &self,
        ctx: SinkWriteContext<'_>,
    ) -> Result<SinkPreflightOutcome, io::Error> {
        if !ctx.is_grouped() {
            return Ok(SinkPreflightOutcome::Ready);
        }
        ctx.validate_grouped::<S::WriteSupport>()
            .map_err(|err| io::Error::new(io::ErrorKind::Unsupported, err))?;
        let namespace = BufferChunker::decode_file_namespace(&ctx.filename);
        let manifest = ObjectWriteManifest::from_context(
            ctx.compaction_id,
            ctx.idempotency_key.clone(),
            ctx.schema_fingerprint,
            &ctx.wal_refs,
        )?;
        let location = self.idempotency_manifest_location(&namespace, &ctx.idempotency_key)?;
        let (bucket, key) = location.parts();
        if self.manifest_matches(&bucket, &key, &manifest).await? {
            return Ok(SinkPreflightOutcome::AlreadyApplied {
                authority: location.iceberg_uri(),
            });
        }
        Ok(SinkPreflightOutcome::Ready)
    }

    async fn sync(
        &self,
        stream: SendableRecordBatchStream,
        filename: String,
        cdc_ctx: Option<&skippr_runtime_sdk::plugins::cdc::SyncContext>,
    ) -> Result<(), io::Error> {
        self.sync_with_context(
            stream,
            SinkWriteContext {
                filename,
                compaction_id: String::new(),
                idempotency_key: String::new(),
                wal_refs: Vec::new(),
                write_semantics: skippr_runtime_sdk::plugins::SinkWriteSemantics::AtLeastOnce,
                schema_fingerprint: String::new(),
                cdc_ctx,
                source_contract: None,
                sync_phase: skippr_runtime_sdk::plugins::cdc::derive_sync_phase_from_ctx(
                    cdc_ctx,
                    skippr_runtime_sdk::plugins::cdc::SourceIngestPhase::LiveStream,
                ),
            },
        )
        .await
    }

    async fn sync_with_context(
        &self,
        stream: SendableRecordBatchStream,
        ctx: SinkWriteContext<'_>,
    ) -> Result<(), io::Error> {
        let stream = match ctx.cdc_ctx {
            Some(cdc) => crate::cdc_encode::augment_cdc_stream(stream, cdc),
            None => stream,
        };
        let object_stem = if ctx.idempotency_key.is_empty() {
            None
        } else {
            Some(ctx.idempotency_key.as_str())
        };
        if ctx.cdc_ctx.is_some() {
            return self
                .native_append(stream, ctx.filename, ctx.cdc_ctx, object_stem)
                .await;
        }
        let namespace = BufferChunker::decode_file_namespace(&ctx.filename);
        let resolved_contract = ctx
            .source_contract
            .cloned()
            .or_else(|| namespace_source_contract(&namespace));
        let policy = resolved_contract
            .as_ref()
            .map(|c| c.write_policy)
            .unwrap_or(WritePolicy::Append);
        if let Some(ref contract) = resolved_contract {
            validate_write_policy_for_sink(contract, S::NAME, self.config.policies)
                .map_err(|err| io::Error::new(io::ErrorKind::Unsupported, err.to_string()))?;
        }
        ensure_source_contract_for_policy(&namespace, policy, resolved_contract.as_ref())?;
        match policy {
            WritePolicy::Append => {
                self.native_append(stream, ctx.filename, None, object_stem)
                    .await
            }
            WritePolicy::MergeByKey | WritePolicy::ReplacePartition | WritePolicy::ReplaceTable => {
                let contract = resolved_contract.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "Iceberg write policy {:?} requires a source namespace contract",
                            policy
                        ),
                    )
                })?;
                self.native_policy_write(stream, ctx.filename, &contract, policy, object_stem)
                    .await
            }
        }
    }

    async fn sync_grouped(
        &self,
        reader: skippr_runtime_sdk::plugins::GroupedBatchReader,
        ctx: skippr_runtime_sdk::plugins::GroupedSinkWriteContext<'_>,
    ) -> Result<SinkWriteOutcome, io::Error> {
        self.sync_grouped_call_result(reader, ctx)
            .await
            .map(|result| result.outcome)
    }

    async fn sync_grouped_call_result(
        &self,
        reader: skippr_runtime_sdk::plugins::GroupedBatchReader,
        ctx: skippr_runtime_sdk::plugins::GroupedSinkWriteContext<'_>,
    ) -> Result<SinkCallResult, io::Error> {
        let already_applied = || Ok(SinkCallResult::outcome(SinkWriteOutcome::AlreadyApplied));
        ctx.to_sink_write_context()
            .validate_grouped::<S::WriteSupport>()
            .map_err(|err| io::Error::new(io::ErrorKind::Unsupported, err))?;
        let namespace = BufferChunker::decode_file_namespace(&ctx.filename);
        let manifest = ObjectWriteManifest::from_context(
            ctx.compaction_id.clone(),
            ctx.idempotency_key.clone(),
            ctx.schema_fingerprint.clone(),
            &ctx.wal_refs.clone_vec(),
        )?;
        let location = self.idempotency_manifest_location(&namespace, &ctx.idempotency_key)?;
        let (manifest_bucket, manifest_key) = location.parts();
        if let Some(existing) = self.read_manifest(&manifest_bucket, &manifest_key).await? {
            if existing.matches_manifest(&manifest) {
                return already_applied();
            }
            return Err(io::Error::other(format!(
                "Iceberg grouped manifest mismatch for compaction '{}'",
                ctx.compaction_id
            )));
        }

        if self
            .legacy_grouped_manifest_exists(&namespace, &ctx)
            .await?
        {
            let lane = self.table_lane(&namespace).await;
            let _lane_guard = lane.lock().await;
            if let Some(existing) = self.read_manifest(&manifest_bucket, &manifest_key).await? {
                if existing.matches_manifest(&manifest) {
                    return already_applied();
                }
                return Err(io::Error::other(format!(
                    "Iceberg grouped manifest mismatch for compaction '{}'",
                    ctx.compaction_id
                )));
            }
            return Err(io::Error::other(
                "legacy grouped compaction objects are not replayed; compact again",
            ));
        }

        let snapshot = ctx.sync_phase == SyncPhase::Snapshot;
        let snapshot_open = std::sync::atomic::AtomicBool::new(false);
        if snapshot {
            self.snapshot_begin(&namespace).await;
            snapshot_open.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let pending_key = grouped_pending_key(&manifest_key);
        let mut reader = Some(reader);
        let mut upload_duration = None;
        let produce_result: Result<SinkCallResult, io::Error> = async {
            let mut prepared = self
                .read_grouped_pending(&manifest_bucket, &pending_key)
                .await?;
            if let Some(pending) = prepared.as_ref() {
                validate_grouped_pending(pending, &namespace, &manifest, &ctx.compaction_id)?;
            }
            if prepared.is_none() && !grouped_preparation_requires_lane(&ctx, &namespace) {
                let started = std::time::Instant::now();
                prepared = Some(
                    self.produce_grouped_pending(
                        reader.take().ok_or_else(|| {
                            io::Error::other("grouped reader was already consumed")
                        })?,
                        &ctx,
                        &namespace,
                        manifest.clone(),
                    )
                    .await?,
                );
                upload_duration = Some(started.elapsed());
            }

            let lane = self.table_lane(&namespace).await;
            let _lane_guard = lane.lock().await;
            if let Some(existing) = self.read_manifest(&manifest_bucket, &manifest_key).await? {
                if existing.matches_manifest(&manifest) {
                    if snapshot {
                        let parked = self.snapshot_abort(&namespace).await;
                        snapshot_open.store(false, std::sync::atomic::Ordering::SeqCst);
                        if !parked.is_empty() {
                            self.commit_parked_snapshots(
                                &namespace,
                                parked,
                                ctx.live_wal_segments.as_ref(),
                            )
                            .await?;
                        }
                    }
                    return already_applied();
                }
                return Err(io::Error::other(format!(
                    "Iceberg grouped manifest mismatch for compaction '{}'",
                    ctx.compaction_id
                )));
            }
            let pending = match self
                .read_grouped_pending(&manifest_bucket, &pending_key)
                .await?
            {
                Some(pending) => {
                    validate_grouped_pending(&pending, &namespace, &manifest, &ctx.compaction_id)?;
                    pending
                }
                None => {
                    let pending = match prepared {
                        Some(pending) => pending,
                        None => {
                            let started = std::time::Instant::now();
                            let pending = self
                                .produce_grouped_pending(
                                    reader.take().ok_or_else(|| {
                                        io::Error::other("grouped reader was already consumed")
                                    })?,
                                    &ctx,
                                    &namespace,
                                    manifest.clone(),
                                )
                                .await?;
                            upload_duration = Some(started.elapsed());
                            pending
                        }
                    };
                    self.write_grouped_pending(&manifest_bucket, &pending_key, &pending)
                        .await?;
                    pending
                }
            };
            let has_deletes = pending
                .files
                .iter()
                .any(|file| file.content == PendingFileContent::EqualityDeletes);
            if !snapshot_must_park(snapshot, has_deletes)? {
                let parked = if snapshot {
                    let parked = self.snapshot_abort(&namespace).await;
                    snapshot_open.store(false, std::sync::atomic::Ordering::SeqCst);
                    parked
                } else {
                    self.take_snapshot_flush(&namespace).await
                };
                if !parked.is_empty() {
                    self.commit_parked_snapshots(
                        &namespace,
                        parked,
                        ctx.live_wal_segments.as_ref(),
                    )
                    .await?;
                }
                let commit_started = std::time::Instant::now();
                let committed = self.apply_grouped_pending(&namespace, &pending).await?;
                self.write_manifest(&manifest_bucket, &manifest_key, &manifest)
                    .await?;
                if committed.already_committed {
                    return already_applied();
                }
                let table = self.maintain(&namespace, committed.table).await;
                self.expire_history(&namespace, table, ctx.live_wal_segments.as_ref())
                    .await;
                let mut result = SinkCallResult::outcome(SinkWriteOutcome::Applied);
                result.stats =
                    grouped_write_stats(&pending, upload_duration, commit_started.elapsed());
                return Ok(result);
            }

            match self
                .snapshot_park(&namespace, pending, upload_duration)
                .await?
            {
                SnapshotParkResult::Wait(rx) => {
                    snapshot_open.store(false, std::sync::atomic::Ordering::SeqCst);
                    drop(_lane_guard);
                    rx.await
                        .map_err(|_| io::Error::other("snapshot commit waiter dropped"))?
                        .map_err(io::Error::other)
                }
                SnapshotParkResult::Flush(parked) => {
                    snapshot_open.store(false, std::sync::atomic::Ordering::SeqCst);
                    self.commit_parked_snapshots(&namespace, parked, ctx.live_wal_segments.as_ref())
                        .await
                }
            }
        }
        .await;
        if snapshot_open.load(std::sync::atomic::Ordering::SeqCst) {
            let lane = self.table_lane(&namespace).await;
            let _abort_guard = lane.lock().await;
            let parked = self.snapshot_abort(&namespace).await;
            if !parked.is_empty() {
                self.commit_parked_snapshots(&namespace, parked, ctx.live_wal_segments.as_ref())
                    .await?;
            }
        }
        produce_result
    }

    fn capability(&self) -> &'static skippr_runtime_sdk::plugins::cdc::SinkCapability {
        &S::CAPABILITY
    }

    async fn install_schema_state(
        &self,
        schema_version: u64,
        namespaces: &BTreeMap<String, OutputMetadata>,
    ) -> Result<(), io::Error> {
        let invalidate = {
            let mut guard = self.schema_state.write().await;
            let previous_version = guard.version();
            if !guard.install_state(schema_version, namespaces) {
                return Ok(());
            }
            schema_version_invalidates_table_cache(previous_version, schema_version)
        };
        if invalidate {
            self.table_cache.write().await.clear();
        }
        Ok(())
    }

    async fn install_schema_snapshot(
        &self,
        schema_state: &RuntimeSchemaState,
    ) -> Result<(), io::Error> {
        let changed = {
            let mut guard = self.schema_state.write().await;
            guard.install_snapshot(schema_state)
        };
        if changed {
            self.table_cache.write().await.clear();
        }
        Ok(())
    }

    async fn install_schema_delta(&self, delta: &SchemaDelta) -> Result<(), io::Error> {
        let changed = self.schema_state.write().await.install_delta(delta);
        if !changed.is_empty() {
            let mut cache = self.table_cache.write().await;
            for namespace in changed {
                cache.remove(&namespace);
            }
        }
        Ok(())
    }

    fn alter_support(&self) -> AlterSupport {
        AlterSupport::Iceberg
    }

    async fn apply_alter(
        &self,
        namespace: &str,
        metadata: &OutputMetadata,
        alter: &CommittedAlter,
    ) -> Result<(), io::Error> {
        use iceberg::ErrorKind;
        use skippr_runtime_sdk::discover::iceberg_schema::iceberg_schema_after_alter;

        let ident = self.table_ident(namespace)?;
        let loaded = match self.catalog.load_table(&ident).await {
            Ok(table) => table,
            Err(err) if err.kind() == ErrorKind::TableNotFound => return Ok(()),
            Err(err) => return Err(io::Error::other(err.to_string())),
        };
        let current_seq = skippr_runtime_sdk::plugins::alter_ddl::parse_dest_high_water(
            loaded
                .metadata()
                .properties()
                .get(ALTER_SEQ)
                .map(String::as_str),
        )?;
        if current_seq.is_some_and(|seq| seq >= alter.seq) {
            return Ok(());
        }
        let next = iceberg_schema_after_alter(loaded.metadata().current_schema(), &alter.alter)
            .map_err(io::Error::other)?;
        let files = live_alter_files(&loaded).await?;
        if files.has_position_deletes {
            return Err(io::Error::other(
                "ALTER cannot run while position delete files exist",
            ));
        }
        let to_io = |err: iceberg::Error| io::Error::other(err.to_string());
        let tx = Transaction::new(&loaded);
        let tx = tx.replace_schema(next.clone()).apply(tx).map_err(to_io)?;
        let tx = if alter.alter.rewrites_data() && !files.data.is_empty() {
            let starting_snapshot_id = loaded
                .metadata()
                .current_snapshot_id()
                .ok_or_else(|| io::Error::other("ALTER rewrite requires a current snapshot"))?;
            let receipt_key = format!("alter-{}-{starting_snapshot_id}", alter.seq);
            let rewritten = self
                .rewrite_table(
                    namespace,
                    &loaded,
                    &files.data,
                    Some(&alter.alter),
                    next,
                    &receipt_key,
                    metadata,
                )
                .await?;
            let added = rewritten
                .iter()
                .map(|file| {
                    self.build_data_file(
                        &loaded,
                        DataContentType::Data,
                        file.file_uri.clone(),
                        file.rows,
                        file.bytes,
                        None,
                        stored_partition_to_struct(&file.partition),
                    )
                })
                .collect::<io::Result<Vec<_>>>()?;
            let properties = HashMap::from([(
                history::SNAPSHOT_PIPELINE.to_string(),
                self.context.pipeline_name.clone(),
            )]);
            let mut removed = files.data;
            removed.extend(files.equality_deletes);
            tx.rewrite_files()
                .add_data_files(added)
                .remove_files(removed)
                .set_snapshot_properties(properties)
                .apply(tx)
                .map_err(to_io)?
        } else {
            tx
        };
        let tx = tx
            .update_table_properties()
            .set(ALTER_SEQ.to_string(), alter.seq.to_string())
            .apply(tx)
            .map_err(to_io)?;
        tx.commit_without_rebase(self.catalog.as_ref())
            .await
            .map_err(|err| io::Error::other(err.to_string()))?;
        self.table_cache.write().await.remove(namespace);
        Ok(())
    }
}

impl<S: SinkSpec> IcebergWriter<S> {
    pub async fn new(
        context: RuntimeExecutionContext,
        binding: RuntimeBinding,
        buffer_name: String,
        catalog: Arc<dyn Catalog>,
        config: IcebergWriterConfig,
    ) -> io::Result<Self> {
        let aws_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .load()
            .await;
        let s3_client = S3Client::new(&aws_config);
        Ok(Self {
            context,
            binding,
            buffer_name,
            config,
            s3_client,
            schema_state: RwLock::new(InstalledDestSchema::default()),
            catalog,
            table_cache: RwLock::new(HashMap::new()),
            table_lanes: Mutex::new(HashMap::new()),
            snapshot_commits: Mutex::new(HashMap::new()),
            maintenance_idle: Mutex::new(HashMap::new()),
            now_ms: wall_clock_ms,
            _spec: PhantomData,
        })
    }

    async fn table_lane(&self, namespace: &str) -> Arc<Mutex<()>> {
        let mut lanes = self.table_lanes.lock().await;
        lanes
            .entry(namespace.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn is_deadletter_target(&self, namespace: &str) -> bool {
        self.binding == RuntimeBinding::Deadletter
            || namespace == deadletter::table_name_for_pipeline(&self.context.pipeline_name)
    }

    fn require_homogeneous_partitions(&self, namespace: &str) -> bool {
        time_partition::require_homogeneous_iceberg_partitions(
            &self.context.output_layout,
            self.is_deadletter_target(namespace),
        )
    }

    fn desired_iceberg_schema(
        &self,
        namespace: &str,
        metadata: &OutputMetadata,
    ) -> Result<Schema, io::Error> {
        let schema = iceberg_schema_from_output_metadata(
            namespace,
            metadata,
            S::CAPABILITY.can_manage_skippr_columns,
        )?;
        append_identity_date_columns(namespace, schema, &self.context.output_layout)
    }

    fn live_spec_matches(
        &self,
        table: &iceberg::table::Table,
        namespace: &str,
    ) -> Result<bool, io::Error> {
        let live_fields: Vec<(i32, Transform)> = table
            .metadata()
            .default_partition_spec()
            .fields()
            .iter()
            .map(|field| (field.source_id, field.transform))
            .collect();
        time_partition::live_spec_matches_layout(
            table.metadata().current_schema(),
            &live_fields,
            &self.context.output_layout,
            self.is_deadletter_target(namespace),
        )
    }

    fn stamp_time_partition_for(
        &self,
        namespace: &str,
        batch: RecordBatch,
        iceberg_schema: &Schema,
    ) -> Result<RecordBatch, io::Error> {
        if self.is_deadletter_target(namespace) {
            return Ok(batch);
        }
        time_partition::stamp_time_partition_columns(
            batch,
            &self.context.output_layout,
            iceberg_schema,
        )
    }

    async fn namespace_schema_state(
        &self,
        namespace: &str,
    ) -> Result<(u64, OutputMetadata), io::Error> {
        self.schema_state.read().await.get(namespace)
    }

    pub async fn table_for_write(
        &self,
        namespace: &str,
        schema_version: u64,
        metadata: &OutputMetadata,
    ) -> Result<iceberg::table::Table, io::Error> {
        if let Some(cached) = self.table_cache.read().await.get(namespace).cloned() {
            if cached.schema_version == schema_version {
                return Ok(cached.table);
            }
        }
        let catalog = Arc::clone(&self.catalog);
        let table = self
            .ensure_table(catalog.as_ref(), namespace, metadata)
            .await?;
        self.table_cache.write().await.insert(
            namespace.to_string(),
            CachedIcebergTable {
                schema_version,
                table: table.clone(),
            },
        );
        Ok(table)
    }

    async fn drop_table_if_exists(
        &self,
        catalog: &dyn Catalog,
        namespace: &str,
    ) -> Result<(), io::Error> {
        let table_ident = self.table_ident(namespace)?;
        if catalog
            .table_exists(&table_ident)
            .await
            .map_err(|err| io::Error::other(err.to_string()))?
        {
            catalog
                .drop_table(&table_ident)
                .await
                .map_err(|err| io::Error::other(err.to_string()))?;
        }
        self.table_cache.write().await.remove(namespace);
        Ok(())
    }

    async fn recreate_table_for_grouped(
        &self,
        namespace: &str,
        schema_version: u64,
        metadata: &OutputMetadata,
    ) -> Result<iceberg::table::Table, io::Error> {
        let catalog = Arc::clone(&self.catalog);
        self.drop_table_if_exists(catalog.as_ref(), namespace)
            .await?;
        let table = self
            .ensure_table(catalog.as_ref(), namespace, metadata)
            .await?;
        self.table_cache.write().await.insert(
            namespace.to_string(),
            CachedIcebergTable {
                schema_version,
                table: table.clone(),
            },
        );
        Ok(table)
    }

    async fn legacy_grouped_manifest_exists(
        &self,
        namespace: &str,
        ctx: &skippr_runtime_sdk::plugins::GroupedSinkWriteContext<'_>,
    ) -> io::Result<bool> {
        for identity in [&ctx.idempotency_key, &ctx.compaction_id] {
            let chunk_identity = format!("{identity}-chunk-00000000");
            let location = self.idempotency_manifest_location(namespace, &chunk_identity)?;
            let (bucket, key) = location.parts();
            if self.s3_object_exists(&bucket, &key).await? {
                return Ok(true);
            }
        }
        let table_location = self.table_location(namespace);
        let (bucket, table_prefix) = parse_object_location(&table_location)?.parts();
        for key in legacy_grouped_object_keys(&table_prefix, &ctx.idempotency_key) {
            if self.s3_object_exists(&bucket, &key).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn s3_object_exists(&self, bucket: &str, key: &str) -> io::Result<bool> {
        self.object_exists(bucket, key).await
    }

    async fn object_exists(&self, bucket: &str, key: &str) -> io::Result<bool> {
        if bucket.is_empty() {
            return Ok(tokio::fs::try_exists(key).await.unwrap_or(false));
        }
        match self
            .s3_client
            .head_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
        {
            Ok(_) => Ok(true),
            Err(err)
                if err
                    .raw_response()
                    .is_some_and(|response| response.status().as_u16() == 404)
                    || is_s3_not_found_error_text(&err.to_string()) =>
            {
                Ok(false)
            }
            Err(err) => Err(io::Error::other(err.to_string())),
        }
    }

    async fn get_object_bytes(&self, bucket: &str, key: &str) -> io::Result<Option<bytes::Bytes>> {
        if bucket.is_empty() {
            return match tokio::fs::read(key).await {
                Ok(bytes) => Ok(Some(bytes.into())),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err),
            };
        }
        let response = match self
            .s3_client
            .get_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) if is_s3_get_object_not_found_error(&err) => return Ok(None),
            Err(err) => return Err(io::Error::other(err.to_string())),
        };
        Ok(Some(
            response
                .body
                .collect()
                .await
                .map_err(|err| io::Error::other(err.to_string()))?
                .into_bytes(),
        ))
    }

    async fn put_object_bytes(
        &self,
        bucket: &str,
        key: &str,
        body: bytes::Bytes,
    ) -> io::Result<()> {
        if bucket.is_empty() {
            if let Some(parent) = PathBuf::from(key).parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            tokio::fs::write(key, body).await?;
            return Ok(());
        }
        self.s3_client
            .put_object()
            .bucket(bucket)
            .key(key)
            .body(ByteStream::from(body))
            .send()
            .await
            .map_err(|err| io::Error::other(err.to_string()))?;
        Ok(())
    }

    async fn read_grouped_pending(
        &self,
        bucket: &str,
        key: &str,
    ) -> io::Result<Option<IcebergGroupedPending>> {
        let Some(bytes) = self.get_object_bytes(bucket, key).await? else {
            return Ok(None);
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|err| io::Error::other(err.to_string()))
    }

    async fn write_grouped_pending(
        &self,
        bucket: &str,
        key: &str,
        pending: &IcebergGroupedPending,
    ) -> io::Result<()> {
        let bytes = serde_json::to_vec(pending).map_err(|err| io::Error::other(err.to_string()))?;
        self.put_object_bytes(bucket, key, bytes.into()).await
    }

    async fn apply_grouped_pending(
        &self,
        namespace: &str,
        pending: &IcebergGroupedPending,
    ) -> Result<GroupedCommitResult, io::Error> {
        let (installed_version, metadata) = self.namespace_schema_state(namespace).await?;
        let table = self
            .table_for_write(namespace, installed_version, &metadata)
            .await?;
        let commit_files = pending
            .files
            .iter()
            .map(|file| {
                self.build_data_file(
                    &table,
                    match file.content {
                        PendingFileContent::Data => DataContentType::Data,
                        PendingFileContent::EqualityDeletes => DataContentType::EqualityDeletes,
                    },
                    file.file_uri.clone(),
                    file.rows,
                    file.bytes,
                    (!file.equality_ids.is_empty()).then(|| file.equality_ids.clone()),
                    stored_partition_to_struct(&file.partition),
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let catalog = Arc::clone(&self.catalog);
        let staged = if pending.state_delta.is_empty() {
            BTreeMap::new()
        } else {
            self.persist_cdc_state_delta(namespace, &pending.state_delta)
                .await?
        };
        let committed = self
            .commit_grouped_append_with_retries(
                catalog.as_ref(),
                table.identifier().clone(),
                Some(table),
                commit_files,
                &pending.manifest,
            )
            .await?;
        if !staged.is_empty() {
            self.promote_cdc_state(namespace, &staged).await?;
        }
        self.table_cache.write().await.insert(
            namespace.to_string(),
            CachedIcebergTable {
                schema_version: installed_version,
                table: committed.table.clone(),
            },
        );
        Ok(committed)
    }

    async fn snapshot_begin(&self, namespace: &str) {
        let mut guard = self.snapshot_commits.lock().await;
        guard
            .entry(namespace.to_string())
            .or_insert_with(SnapshotCommitState::new)
            .queue
            .begin_upload();
    }

    async fn snapshot_abort(&self, namespace: &str) -> Vec<ParkedSnapshotWrite> {
        let mut guard = self.snapshot_commits.lock().await;
        let Some(state) = guard.get_mut(namespace) else {
            return Vec::new();
        };
        if state.queue.abort_upload() == snapshot_commit::SnapshotParkDecision::Flush {
            let _ = state.queue.take_flush();
            std::mem::take(&mut state.parked)
        } else {
            Vec::new()
        }
    }

    async fn take_snapshot_flush(&self, namespace: &str) -> Vec<ParkedSnapshotWrite> {
        let mut guard = self.snapshot_commits.lock().await;
        let Some(state) = guard.get_mut(namespace) else {
            return Vec::new();
        };
        if !state.queue.force_flush() {
            return Vec::new();
        }
        let _ = state.queue.take_flush();
        std::mem::take(&mut state.parked)
    }

    async fn snapshot_park(
        &self,
        namespace: &str,
        pending: IcebergGroupedPending,
        upload_duration: Option<Duration>,
    ) -> Result<SnapshotParkResult, io::Error> {
        let file_count = pending.files.len();
        let mut guard = self.snapshot_commits.lock().await;
        let state = guard
            .entry(namespace.to_string())
            .or_insert_with(SnapshotCommitState::new);
        match state.queue.park_files(file_count) {
            snapshot_commit::SnapshotParkDecision::Flush => {
                let _ = state.queue.take_flush();
                let mut parked = std::mem::take(&mut state.parked);
                parked.push(ParkedSnapshotWrite {
                    pending,
                    upload_duration,
                    reply: None,
                });
                Ok(SnapshotParkResult::Flush(parked))
            }
            snapshot_commit::SnapshotParkDecision::Wait => {
                let (tx, rx) = tokio::sync::oneshot::channel();
                state.parked.push(ParkedSnapshotWrite {
                    pending,
                    upload_duration,
                    reply: Some(tx),
                });
                Ok(SnapshotParkResult::Wait(rx))
            }
        }
    }

    async fn commit_parked_snapshots(
        &self,
        namespace: &str,
        parked: Vec<ParkedSnapshotWrite>,
        live_wal: Option<&skippr_runtime_sdk::plugins::LiveWalSegments>,
    ) -> Result<SinkCallResult, io::Error> {
        if parked.is_empty() {
            return Ok(SinkCallResult::outcome(SinkWriteOutcome::Applied));
        }
        let pendings: Vec<&IcebergGroupedPending> =
            parked.iter().map(|write| &write.pending).collect();
        let commit_started = std::time::Instant::now();
        let (committed, already_ids) =
            match self.apply_grouped_pending_batch(namespace, &pendings).await {
                Ok(result) => result,
                Err(err) => {
                    let message = err.to_string();
                    for write in parked {
                        if let Some(reply) = write.reply {
                            let _ = reply.send(Err(message.clone()));
                        }
                    }
                    return Err(err);
                }
            };
        let mut flusher = None;
        for write in parked {
            let location = self.idempotency_manifest_location(
                namespace,
                &write.pending.manifest.idempotency_key,
            )?;
            let (bucket, key) = location.parts();
            self.write_manifest(&bucket, &key, &write.pending.manifest)
                .await?;
            let already = already_ids.contains(&write.pending.manifest.compaction_id);
            let mut result = SinkCallResult::outcome(if already {
                SinkWriteOutcome::AlreadyApplied
            } else {
                SinkWriteOutcome::Applied
            });
            if !already {
                result.stats = grouped_write_stats(
                    &write.pending,
                    write.upload_duration,
                    commit_started.elapsed(),
                );
            }
            match write.reply {
                Some(reply) => {
                    let _ = reply.send(Ok(result));
                }
                None => flusher = Some(result),
            }
        }
        if !committed.already_committed {
            let table = self.maintain(namespace, committed.table).await;
            self.expire_history(namespace, table, live_wal).await;
        }
        Ok(flusher.unwrap_or_else(|| SinkCallResult::outcome(SinkWriteOutcome::Applied)))
    }

    async fn apply_grouped_pending_batch(
        &self,
        namespace: &str,
        pendings: &[&IcebergGroupedPending],
    ) -> Result<(GroupedCommitResult, HashSet<String>), io::Error> {
        let (installed_version, metadata) = self.namespace_schema_state(namespace).await?;
        let table = self
            .table_for_write(namespace, installed_version, &metadata)
            .await?;
        let mut already_ids = HashSet::new();
        let mut new_pendings = Vec::new();
        for pending in pendings {
            if table_has_compaction_id(&table, &pending.manifest.compaction_id) {
                already_ids.insert(pending.manifest.compaction_id.clone());
            } else {
                new_pendings.push(*pending);
            }
        }
        if new_pendings.is_empty() {
            return Ok((
                GroupedCommitResult {
                    table,
                    already_committed: true,
                },
                already_ids,
            ));
        }
        let commit_files = new_pendings
            .iter()
            .flat_map(|pending| {
                pending.files.iter().map(|file| {
                    self.build_data_file(
                        &table,
                        match file.content {
                            PendingFileContent::Data => DataContentType::Data,
                            PendingFileContent::EqualityDeletes => DataContentType::EqualityDeletes,
                        },
                        file.file_uri.clone(),
                        file.rows,
                        file.bytes,
                        (!file.equality_ids.is_empty()).then(|| file.equality_ids.clone()),
                        stored_partition_to_struct(&file.partition),
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let manifests: Vec<&ObjectWriteManifest> = new_pendings
            .iter()
            .map(|pending| &pending.manifest)
            .collect();
        let mut merged_delta = BTreeMap::new();
        for pending in &new_pendings {
            if pending.state_delta.is_empty() {
                continue;
            }
            let updates: Vec<(&String, &StoredWinnerFile)> = pending.state_delta.iter().collect();
            apply_cdc_state_delta(&mut merged_delta, &updates).map_err(io::Error::other)?;
        }
        let staged = if merged_delta.is_empty() {
            BTreeMap::new()
        } else {
            self.persist_cdc_state_delta(namespace, &merged_delta)
                .await?
        };
        let catalog = Arc::clone(&self.catalog);
        let committed = self
            .commit_grouped_batch_with_retries(
                catalog.as_ref(),
                table.identifier().clone(),
                Some(table),
                commit_files,
                &manifests,
            )
            .await?;
        if !staged.is_empty() {
            self.promote_cdc_state(namespace, &staged).await?;
        }
        self.table_cache.write().await.insert(
            namespace.to_string(),
            CachedIcebergTable {
                schema_version: installed_version,
                table: committed.table.clone(),
            },
        );
        Ok((committed, already_ids))
    }

    /// Runs under the table lane after a grouped commit. Failure keeps history
    /// and never fails the write that already committed.
    async fn expire_history(
        &self,
        namespace: &str,
        table: iceberg::table::Table,
        live: Option<&skippr_runtime_sdk::plugins::LiveWalSegments>,
    ) {
        let Some(live) = live else {
            return;
        };
        let fence = history::ExpiryFence {
            pipeline: &self.context.pipeline_name,
            live,
            now_ms: (self.now_ms)(),
        };
        let expired = history::expirable_snapshot_ids(table.metadata(), &fence);
        if expired.is_empty() {
            return;
        }
        let tx = Transaction::new(&table);
        let tx = match tx.expire_snapshots(expired.clone()).apply(tx) {
            Ok(tx)
                if table
                    .metadata()
                    .properties()
                    .contains_key(history::DELETE_AFTER_COMMIT) =>
            {
                Ok(tx)
            }
            Ok(tx) => tx
                .update_table_properties()
                .set(history::DELETE_AFTER_COMMIT.to_string(), "true".to_string())
                .apply(tx),
            Err(err) => Err(err),
        };
        let committed = match tx {
            Ok(tx) => tx.commit_without_rebase(self.catalog.as_ref()).await,
            Err(err) => Err(err),
        };
        let committed = match committed {
            Ok(committed) => committed,
            Err(err) => {
                warn!(
                    "Iceberg history expiry skipped for {}: {}",
                    table.identifier(),
                    err
                );
                return;
            }
        };
        if let Some(cached) = self.table_cache.write().await.get_mut(namespace) {
            cached.table = committed;
        }
        match history::delete_expired_files(table.file_io(), table.metadata(), &expired).await {
            Ok(stats) => info!(
                "Iceberg history expired {} snapshots for {} (manifest_lists={} manifests={} files={})",
                expired.len(),
                table.identifier(),
                stats.manifest_lists,
                stats.manifests,
                stats.files
            ),
            Err(err) => warn!(
                "Iceberg history expired {} snapshots for {} but left files behind: {}",
                expired.len(),
                table.identifier(),
                err
            ),
        }
    }

    /// Runs under the table lane after a grouped commit. Failure keeps the
    /// files as they are and never fails the write that already committed.
    async fn maintain(
        &self,
        namespace: &str,
        table: iceberg::table::Table,
    ) -> iceberg::table::Table {
        match self.maintenance_pass(namespace, &table).await {
            Ok(Some(committed)) => committed,
            Ok(None) => table,
            Err(err) => {
                warn!(
                    "Iceberg maintenance skipped for {}: {}",
                    table.identifier(),
                    err
                );
                if let Some(snapshot) = table.metadata().current_snapshot() {
                    self.maintenance_idle.lock().await.insert(
                        namespace.to_string(),
                        maintenance::TableTotals::of(snapshot.summary()),
                    );
                }
                table
            }
        }
    }

    /// One bounded rewrite planned from `table`'s current snapshot, committed
    /// only if that snapshot is still current. `None` when nothing is due.
    async fn maintenance_pass(
        &self,
        namespace: &str,
        table: &iceberg::table::Table,
    ) -> io::Result<Option<iceberg::table::Table>> {
        let Some(snapshot) = table.metadata().current_snapshot() else {
            return Ok(None);
        };
        let totals = maintenance::TableTotals::of(snapshot.summary());
        let last_idle = self.maintenance_idle.lock().await.get(namespace).copied();
        if !totals.worth_planning(last_idle) {
            return Ok(None);
        }
        let plan = self.plan_maintenance(table).await?;
        for partition in &plan.too_large {
            warn!(
                "lake_maintenance_partition_too_large table={} partition={} ceiling_bytes={} ceiling_files={}",
                table.identifier(),
                partition,
                maintenance::PASS_MAX_INPUT_BYTES,
                maintenance::PASS_MAX_INPUT_FILES
            );
        }
        if plan.is_empty() {
            self.maintenance_idle
                .lock()
                .await
                .insert(namespace.to_string(), totals);
            return Ok(None);
        }
        let receipt = self.prepare_maintenance(namespace, table, &plan).await?;
        let committed = self.commit_maintenance(table, &plan, &receipt).await?;
        self.maintenance_idle.lock().await.remove(namespace);
        if let Some(cached) = self.table_cache.write().await.get_mut(namespace) {
            cached.table = committed.clone();
        }
        let (bucket, key) = self
            .maintenance_receipt_location(namespace, &receipt.fingerprint)?
            .parts();
        if let Err(err) = self.delete_object(&bucket, &key).await {
            warn!("Iceberg maintenance receipt {key} left behind: {err}");
        }
        info!(
            "lake_maintenance table={} partitions={} inputs={} removed_deletes={} outputs={}",
            table.identifier(),
            plan.partitions.len(),
            plan.partitions
                .iter()
                .map(|p| p.inputs.len())
                .sum::<usize>(),
            plan.partitions
                .iter()
                .map(|p| p.removed_deletes.len())
                .sum::<usize>(),
            receipt.files.len()
        );
        Ok(Some(committed))
    }

    async fn plan_maintenance(
        &self,
        table: &iceberg::table::Table,
    ) -> io::Result<maintenance::MaintenancePlan> {
        let Some(snapshot) = table.metadata().current_snapshot() else {
            return Ok(maintenance::MaintenancePlan::default());
        };
        let to_io = |err: iceberg::Error| io::Error::other(err.to_string());
        let spec_id = table.metadata().default_partition_spec_id();
        let list = snapshot
            .load_manifest_list(table.file_io(), table.metadata())
            .await
            .map_err(to_io)?;
        let mut files = Vec::new();
        let mut foreign_partitions = HashSet::new();
        for manifest in list.entries() {
            let loaded = manifest
                .load_manifest(table.file_io())
                .await
                .map_err(to_io)?;
            for entry in loaded.entries() {
                if !entry.is_alive() {
                    continue;
                }
                let file = entry.data_file();
                let partition_key = format!("{:?}", file.partition());
                if file.partition_spec_id() != spec_id
                    || entry.content_type() == DataContentType::PositionDeletes
                {
                    foreign_partitions.insert(partition_key);
                    continue;
                }
                files.push(maintenance::LiveFile {
                    partition_key,
                    file: file.clone(),
                });
            }
        }
        files.retain(|live| !foreign_partitions.contains(&live.partition_key));
        Ok(maintenance::plan(files))
    }

    /// Rewrites the planned partitions with every live delete applied, or
    /// reuses the receipt an interrupted pass over the same snapshot left.
    async fn prepare_maintenance(
        &self,
        namespace: &str,
        table: &iceberg::table::Table,
        plan: &maintenance::MaintenancePlan,
    ) -> io::Result<MaintenanceReceipt> {
        let starting_snapshot_id = table
            .metadata()
            .current_snapshot_id()
            .ok_or_else(|| io::Error::other("maintenance requires a current snapshot"))?;
        let fingerprint = plan.fingerprint(starting_snapshot_id);
        let (bucket, key) = self
            .maintenance_receipt_location(namespace, &fingerprint)?
            .parts();
        if let Some(bytes) = self.get_object_bytes(&bucket, &key).await? {
            let receipt: MaintenanceReceipt =
                serde_json::from_slice(&bytes).map_err(|err| io::Error::other(err.to_string()))?;
            if receipt.starting_snapshot_id == starting_snapshot_id
                && receipt.fingerprint == fingerprint
            {
                return Ok(receipt);
            }
        }
        let to_io = |err: iceberg::Error| io::Error::other(err.to_string());
        let (_, metadata) = self.namespace_schema_state(namespace).await?;
        let outputs = MaintenanceOutputs {
            namespace,
            identity_prefix: format!("maintenance-{fingerprint}"),
            date_fields: Arc::new(iceberg_date_field_names(&metadata)),
            iceberg_schema: table.metadata().current_schema().clone(),
            partition_spec: Arc::clone(table.metadata().default_partition_spec()),
            require_homogeneous: self.require_homogeneous_partitions(namespace),
        };
        let mut tasks: HashMap<String, iceberg::scan::FileScanTask> = table
            .scan()
            .snapshot_id(starting_snapshot_id)
            .select_all()
            .build()
            .map_err(to_io)?
            .plan_files()
            .await
            .map_err(to_io)?
            .map_ok(|task| (task.data_file_path.clone(), task))
            .try_collect()
            .await
            .map_err(to_io)?;
        let mut roll_index = 0u64;
        let mut files = Vec::new();
        for partition in &plan.partitions {
            let partition_tasks = partition
                .inputs
                .iter()
                .map(|input| {
                    tasks.remove(input.file_path()).ok_or_else(|| {
                        io::Error::other(format!(
                            "maintenance input {} is not in the scan",
                            input.file_path()
                        ))
                    })
                })
                .collect::<io::Result<Vec<_>>>()?;
            // One file at a time keeps the rewritten bytes identical across
            // retries, so a replayed upload never changes a named output.
            let mut batches = iceberg::arrow::ArrowReaderBuilder::new(table.file_io().clone())
                .with_data_file_concurrency_limit(1)
                .build()
                .read(Box::pin(futures::stream::iter(
                    partition_tasks.into_iter().map(Ok),
                )))
                .map_err(to_io)?;
            let mut pending_batches = Vec::new();
            let mut pending_rows = 0usize;
            let mut pending_bytes = 0usize;
            while let Some(batch) = batches.try_next().await.map_err(to_io)? {
                let batch = crate::parquet_util::coerce_timestamps_to_microseconds(batch)?;
                pending_rows += batch.num_rows();
                pending_bytes += record_batch_memory_size(&batch);
                pending_batches.push(batch);
                if pending_rows >= ICEBERG_FILE_MAX_ROWS
                    || pending_bytes >= ICEBERG_FILE_MAX_INPUT_BYTES
                {
                    let rolls = roll_record_batches(std::mem::take(&mut pending_batches));
                    files.extend(
                        self.upload_maintenance_rolls(&outputs, rolls, &mut roll_index)
                            .await?,
                    );
                    pending_rows = 0;
                    pending_bytes = 0;
                }
            }
            files.extend(
                self.upload_maintenance_rolls(
                    &outputs,
                    roll_record_batches(pending_batches),
                    &mut roll_index,
                )
                .await?,
            );
        }
        let receipt = MaintenanceReceipt {
            starting_snapshot_id,
            fingerprint,
            files,
        };
        let bytes =
            serde_json::to_vec(&receipt).map_err(|err| io::Error::other(err.to_string()))?;
        self.put_object_bytes(&bucket, &key, bytes.into()).await?;
        Ok(receipt)
    }

    async fn rewrite_table(
        &self,
        namespace: &str,
        table: &iceberg::table::Table,
        inputs: &[iceberg::spec::DataFile],
        transform: Option<&CanonicalAlter>,
        out_schema: Schema,
        identity_prefix: &str,
        metadata: &OutputMetadata,
    ) -> io::Result<Vec<PendingIcebergFile>> {
        let to_io = |err: iceberg::Error| io::Error::other(err.to_string());
        let outputs = MaintenanceOutputs {
            namespace,
            identity_prefix: identity_prefix.to_string(),
            date_fields: Arc::new(iceberg_date_field_names(&metadata)),
            iceberg_schema: Arc::new(out_schema),
            partition_spec: Arc::clone(table.metadata().default_partition_spec()),
            require_homogeneous: self.require_homogeneous_partitions(namespace),
        };
        let starting_snapshot_id = table
            .metadata()
            .current_snapshot_id()
            .ok_or_else(|| io::Error::other("rewrite_table requires a current snapshot"))?;
        let mut tasks: HashMap<String, iceberg::scan::FileScanTask> = table
            .scan()
            .snapshot_id(starting_snapshot_id)
            .select_all()
            .build()
            .map_err(to_io)?
            .plan_files()
            .await
            .map_err(to_io)?
            .map_ok(|task| (task.data_file_path.clone(), task))
            .try_collect()
            .await
            .map_err(to_io)?;
        let mut roll_index = 0u64;
        let mut files = Vec::new();
        for input in inputs {
            let task = tasks.remove(input.file_path()).ok_or_else(|| {
                io::Error::other(format!(
                    "ALTER input {} is not in the scan",
                    input.file_path()
                ))
            })?;
            let mut batches = iceberg::arrow::ArrowReaderBuilder::new(table.file_io().clone())
                .with_data_file_concurrency_limit(1)
                .build()
                .read(Box::pin(futures::stream::iter(std::iter::once(Ok(task)))))
                .map_err(to_io)?;
            let mut pending_batches = Vec::new();
            let mut pending_rows = 0usize;
            let mut pending_bytes = 0usize;
            while let Some(batch) = batches.try_next().await.map_err(to_io)? {
                let mut batch = crate::parquet_util::coerce_timestamps_to_microseconds(batch)?;
                if let Some(alter) = transform {
                    batch = apply_alter(batch, alter)
                        .map_err(|err| io::Error::other(err.to_string()))?;
                }
                pending_rows += batch.num_rows();
                pending_bytes += record_batch_memory_size(&batch);
                pending_batches.push(batch);
                if pending_rows >= ICEBERG_FILE_MAX_ROWS
                    || pending_bytes >= ICEBERG_FILE_MAX_INPUT_BYTES
                {
                    let rolls = roll_record_batches(std::mem::take(&mut pending_batches));
                    files.extend(
                        self.upload_maintenance_rolls(&outputs, rolls, &mut roll_index)
                            .await?,
                    );
                    pending_rows = 0;
                    pending_bytes = 0;
                }
            }
            files.extend(
                self.upload_maintenance_rolls(
                    &outputs,
                    roll_record_batches(pending_batches),
                    &mut roll_index,
                )
                .await?,
            );
        }
        Ok(files)
    }

    async fn upload_maintenance_rolls(
        &self,
        outputs: &MaintenanceOutputs<'_>,
        rolls: Vec<Vec<RecordBatch>>,
        roll_index: &mut u64,
    ) -> io::Result<Vec<PendingIcebergFile>> {
        let mut files = Vec::with_capacity(rolls.len());
        for roll in rolls {
            let identity = grouped_file_identity(
                &outputs.identity_prefix,
                PendingFileContent::Data,
                *roll_index,
            );
            *roll_index += 1;
            files.push(
                self.upload_grouped_file(
                    outputs.namespace.to_string(),
                    PendingFileContent::Data,
                    identity,
                    roll,
                    outputs.date_fields.clone(),
                    outputs.iceberg_schema.clone(),
                    Arc::clone(&outputs.partition_spec),
                    outputs.require_homogeneous,
                    Vec::new(),
                )
                .await?,
            );
        }
        Ok(files)
    }

    async fn commit_maintenance(
        &self,
        table: &iceberg::table::Table,
        plan: &maintenance::MaintenancePlan,
        receipt: &MaintenanceReceipt,
    ) -> io::Result<iceberg::table::Table> {
        let to_io = |err: iceberg::Error| io::Error::other(err.to_string());
        let added = receipt
            .files
            .iter()
            .map(|file| {
                self.build_data_file(
                    table,
                    DataContentType::Data,
                    file.file_uri.clone(),
                    file.rows,
                    file.bytes,
                    None,
                    stored_partition_to_struct(&file.partition),
                )
            })
            .collect::<io::Result<Vec<_>>>()?;
        let removed = plan
            .partitions
            .iter()
            .flat_map(|partition| partition.inputs.iter().chain(&partition.removed_deletes))
            .cloned();
        let properties = HashMap::from([
            (
                history::SNAPSHOT_PIPELINE.to_string(),
                self.context.pipeline_name.clone(),
            ),
            (
                maintenance::SNAPSHOT_MAINTENANCE.to_string(),
                receipt.fingerprint.clone(),
            ),
        ]);
        let tx = Transaction::new(table);
        let tx = tx
            .rewrite_files()
            .add_data_files(added)
            .remove_files(removed)
            .set_snapshot_properties(properties)
            .apply(tx)
            .map_err(to_io)?;
        tx.commit_without_rebase(self.catalog.as_ref())
            .await
            .map_err(to_io)
    }

    fn maintenance_receipt_location(
        &self,
        namespace: &str,
        fingerprint: &str,
    ) -> io::Result<ObjectLocation> {
        Ok(
            parse_object_location(&self.table_location(namespace))?.join(&format!(
                "metadata/skippr-maintenance/{fingerprint}.pending.json"
            )),
        )
    }

    async fn delete_object(&self, bucket: &str, key: &str) -> io::Result<()> {
        if bucket.is_empty() {
            return match tokio::fs::remove_file(key).await {
                Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
                _ => Ok(()),
            };
        }
        self.s3_client
            .delete_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
            .map(|_| ())
            .map_err(|err| io::Error::other(err.to_string()))
    }

    async fn produce_grouped_pending(
        &self,
        mut reader: skippr_runtime_sdk::plugins::GroupedBatchReader,
        ctx: &skippr_runtime_sdk::plugins::GroupedSinkWriteContext<'_>,
        namespace: &str,
        manifest: ObjectWriteManifest,
    ) -> Result<IcebergGroupedPending, io::Error> {
        let (schema_version, metadata) = self.namespace_schema_state(namespace).await?;
        let resolved_contract = ctx
            .source_contract
            .cloned()
            .or_else(|| namespace_source_contract(namespace));
        let cdc_contract = match ctx.cdc_ctx {
            Some(cdc) => Some(cdc.require_contract()?.clone()),
            None => None,
        };
        let policy = if cdc_contract.is_some() {
            WritePolicy::Append
        } else {
            resolved_contract
                .as_ref()
                .map(|contract| contract.write_policy)
                .unwrap_or(WritePolicy::Append)
        };
        if ctx.cdc_ctx.is_none() {
            if let Some(contract) = resolved_contract.as_ref() {
                validate_write_policy_for_sink(contract, S::NAME, self.config.policies)
                    .map_err(|err| io::Error::new(io::ErrorKind::Unsupported, err.to_string()))?;
            }
            ensure_source_contract_for_policy(namespace, policy, resolved_contract.as_ref())?;
        }
        let table = if policy == WritePolicy::ReplaceTable {
            self.recreate_table_for_grouped(namespace, schema_version, &metadata)
                .await?
        } else {
            self.table_for_write(namespace, schema_version, &metadata)
                .await?
        };
        let reader_schema = reader.schema();
        let (roll_max_rows, roll_max_bytes) = parquet_roll_limits(ctx.sync_phase);
        assert_batch_columns_are_in_dest(
            reader_schema.as_ref(),
            table.metadata().current_schema(),
        )?;
        let equality_ids = if let Some(contract) = cdc_contract.as_ref() {
            Some(equality_ids_for_columns(
                &table,
                namespace,
                &contract.business_key_columns,
            )?)
        } else {
            match policy {
                WritePolicy::MergeByKey => Some(plan_contract_equality_ids(
                    &table,
                    &resolved_contract
                        .as_ref()
                        .ok_or_else(|| {
                            io::Error::other(
                                "Iceberg MergeByKey requires a source namespace contract",
                            )
                        })?
                        .primary_key,
                )?),
                WritePolicy::ReplacePartition => Some(plan_contract_equality_ids(
                    &table,
                    &resolved_contract
                        .as_ref()
                        .ok_or_else(|| {
                            io::Error::other(
                                "Iceberg ReplacePartition requires a source namespace contract",
                            )
                        })?
                        .partition_key,
                )?),
                WritePolicy::Append | WritePolicy::ReplaceTable => None,
            }
        };
        let policy_delete_columns = match policy {
            WritePolicy::MergeByKey => resolved_contract
                .as_ref()
                .map(|contract| {
                    contract
                        .primary_key
                        .iter()
                        .map(FieldPath::dotted)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
            WritePolicy::ReplacePartition => resolved_contract
                .as_ref()
                .map(|contract| {
                    contract
                        .partition_key
                        .iter()
                        .map(FieldPath::dotted)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
            WritePolicy::Append | WritePolicy::ReplaceTable => Vec::new(),
        };

        let date_fields = Arc::new(iceberg_date_field_names(&metadata));
        let iceberg_schema = table.metadata().current_schema().clone();
        let partition_spec = Arc::clone(table.metadata().default_partition_spec());
        let require_homogeneous = self.require_homogeneous_partitions(namespace);
        let mut uploads = FuturesUnordered::new();
        let mut files = Vec::new();
        let mut transport_chunk_count = 0u32;
        let mut data_roll_index = 0u64;
        let mut delete_roll_index = 0u64;
        let mut data_rows = 0u64;
        let mut cdc_state = CdcStateSession::default();
        let mut cdc_envelope = Vec::new();
        let mut cdc_flushed = cdc_contract.is_none();
        let mut merge_keys = HashSet::new();

        loop {
            let (data_batches, delete_batches) = match reader.next_chunk().await? {
                None => {
                    let Some(contract) = cdc_contract.as_ref().filter(|_| !cdc_flushed) else {
                        break;
                    };
                    cdc_flushed = true;
                    let final_state = final_state_cdc_batches(contract, &cdc_envelope, |key| {
                        cdc_state
                            .loaded_shards
                            .get(&cdc_state_shard(key))
                            .and_then(|shard| shard.values.get(key))
                            .cloned()
                    })?;
                    cdc_envelope.clear();
                    cdc_state.delta = final_state.tokens;
                    (final_state.upserts, final_state.deletes)
                }
                Some(chunk) => {
                    transport_chunk_count = transport_chunk_count.saturating_add(1);
                    let chunk_cdc = ctx.chunk_cdc_context(&chunk)?;
                    let stream = chunk.into_stream(reader_schema.clone());
                    let stream = match chunk_cdc.as_ref() {
                        Some(cdc) => crate::cdc_encode::augment_cdc_stream(stream, cdc),
                        None => stream,
                    };
                    let batches = collect_record_batches(stream).await?;
                    if let Some(contract) = cdc_contract.as_ref() {
                        // Final state needs every version of a key, so the envelope stays in
                        // memory until the reader ends (bounded by compaction group bytes).
                        self.load_cdc_shards_for(namespace, contract, &batches, &mut cdc_state)
                            .await?;
                        cdc_envelope.extend(batches);
                        continue;
                    }
                    if matches!(
                        policy,
                        WritePolicy::MergeByKey | WritePolicy::ReplacePartition
                    ) {
                        prepare_grouped_policy_batches(
                            batches,
                            policy,
                            &policy_delete_columns,
                            &mut merge_keys,
                        )?
                    } else {
                        (batches, Vec::new())
                    }
                }
            };

            for part_batches in split_batches_by_partition(
                data_batches,
                iceberg_schema.as_ref(),
                partition_spec.as_ref(),
                require_homogeneous,
            )? {
                for roll in
                    roll_record_batches_with_limits(part_batches, roll_max_rows, roll_max_bytes)
                {
                    let identity = grouped_file_identity(
                        &manifest.idempotency_key,
                        PendingFileContent::Data,
                        data_roll_index,
                    );
                    data_roll_index = data_roll_index.saturating_add(1);
                    uploads.push(self.upload_grouped_file(
                        namespace.to_string(),
                        PendingFileContent::Data,
                        identity,
                        roll,
                        date_fields.clone(),
                        iceberg_schema.clone(),
                        Arc::clone(&partition_spec),
                        require_homogeneous,
                        Vec::new(),
                    ));
                    while uploads.len() >= ICEBERG_MAX_FILE_WRITES_IN_FLIGHT {
                        let file = uploads.next().await.ok_or_else(|| {
                            io::Error::other("grouped upload queue closed early")
                        })??;
                        if file.content == PendingFileContent::Data {
                            data_rows = data_rows.saturating_add(file.rows);
                        }
                        files.push(file);
                    }
                }
            }
            for part_batches in split_batches_by_partition(
                delete_batches,
                iceberg_schema.as_ref(),
                partition_spec.as_ref(),
                require_homogeneous,
            )? {
                for roll in
                    roll_record_batches_with_limits(part_batches, roll_max_rows, roll_max_bytes)
                {
                    let identity = grouped_file_identity(
                        &manifest.idempotency_key,
                        PendingFileContent::EqualityDeletes,
                        delete_roll_index,
                    );
                    delete_roll_index = delete_roll_index.saturating_add(1);
                    uploads.push(self.upload_grouped_file(
                        namespace.to_string(),
                        PendingFileContent::EqualityDeletes,
                        identity,
                        roll,
                        date_fields.clone(),
                        iceberg_schema.clone(),
                        Arc::clone(&partition_spec),
                        require_homogeneous,
                        equality_ids.clone().unwrap_or_default(),
                    ));
                    while uploads.len() >= ICEBERG_MAX_FILE_WRITES_IN_FLIGHT {
                        let file = uploads.next().await.ok_or_else(|| {
                            io::Error::other("grouped upload queue closed early")
                        })??;
                        if file.content == PendingFileContent::Data {
                            data_rows = data_rows.saturating_add(file.rows);
                        }
                        files.push(file);
                    }
                }
            }
        }
        while let Some(file) = uploads.next().await {
            let file = file?;
            if file.content == PendingFileContent::Data {
                data_rows = data_rows.saturating_add(file.rows);
            }
            files.push(file);
        }
        files.sort_by(|left, right| left.file_uri.cmp(&right.file_uri));
        align_equality_delete_partitions(&mut files);

        Ok(IcebergGroupedPending {
            version: ICEBERG_GROUPED_PENDING_VERSION,
            manifest,
            namespace: namespace.to_string(),
            schema_version,
            transport_chunk_count,
            rows: data_rows,
            files,
            state_delta: cdc_state.delta,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn upload_grouped_file(
        &self,
        namespace: String,
        content: PendingFileContent,
        identity: String,
        batches: Vec<RecordBatch>,
        date_fields: Arc<HashSet<String>>,
        iceberg_schema: Arc<Schema>,
        partition_spec: Arc<iceberg::spec::PartitionSpec>,
        require_homogeneous: bool,
        equality_ids: Vec<i32>,
    ) -> Result<PendingIcebergFile, io::Error> {
        let mut prepared = Vec::with_capacity(batches.len());
        for batch in batches {
            let batch = crate::parquet_util::coerce_timestamp_dates_to_date32(batch, &date_fields)?;
            let batch = crate::parquet_util::coerce_timestamps_to_microseconds(batch)?;
            let stamp = content == PendingFileContent::Data
                || time_partition_source_present(&batch, iceberg_schema.as_ref(), &partition_spec);
            let batch = if stamp {
                self.stamp_time_partition_for(&namespace, batch, iceberg_schema.as_ref())?
            } else {
                batch
            };
            prepared.push(apply_iceberg_field_ids(batch, &iceberg_schema)?);
        }
        if prepared.is_empty() {
            return Err(io::Error::other("refusing to upload an empty Iceberg file"));
        }
        let partition = if content == PendingFileContent::Data
            || time_partition_source_present_in_batches(
                &prepared,
                iceberg_schema.as_ref(),
                &partition_spec,
            ) {
            stored_partition_from_spec_fields(
                iceberg_schema.as_ref(),
                partition_spec.fields(),
                &prepared,
                require_homogeneous,
            )?
        } else {
            Vec::new()
        };
        if content == PendingFileContent::EqualityDeletes && !equality_ids.is_empty() {
            let names = equality_column_names(iceberg_schema.as_ref(), &equality_ids)?;
            prepared = prepared
                .into_iter()
                .map(|batch| project_batch_columns(&batch, &names))
                .collect::<Result<Vec<_>, _>>()?;
        }
        let schema = prepared
            .first()
            .map(RecordBatch::schema)
            .ok_or_else(|| io::Error::other("refusing to upload an empty Iceberg file"))?;
        let order_fields =
            skippr_runtime_sdk::converters::parquet_ordering::resolve_effective_order_from_fields(
                &schema,
                &self.context.output_layout.order_fields,
            );
        let writer_properties =
            skippr_runtime_sdk::converters::parquet_ordering::build_writer_properties(
                &schema,
                &order_fields,
                skippr_runtime_sdk::converters::parquet_ordering::default_streaming_row_group_size(
                ),
            );
        let prepared = prepared
            .into_iter()
            .map(|batch| {
                skippr_runtime_sdk::converters::parquet_ordering::sort_batch(&batch, &order_fields)
                    .map_err(ObjectWriteError::input)
            })
            .collect::<Vec<_>>();
        let (bucket, object_key, file_uri) =
            self.grouped_file_location(&namespace, content, &identity)?;
        let request = ObjectWriteRequest::new(object_key);
        let writer_config = ObjectWriterConfig::default();
        let receipt = if bucket.is_empty() {
            ObjectWriteSession::new(
                Arc::new(skippr_object_writer::backends::AtomicFileBackend::new()),
                request,
                writer_config,
            )
            .map_err(|err| io::Error::other(err.to_string()))?
            .write_parquet(schema, writer_properties, futures::stream::iter(prepared))
            .await
            .map_err(|err| io::Error::other(err.to_string()))?
        } else {
            ObjectWriteSession::new(
                Arc::new(S3ObjectWriteBackend {
                    client: self.s3_client.clone(),
                    bucket,
                }),
                request,
                writer_config,
            )
            .map_err(|err| io::Error::other(err.to_string()))?
            .write_parquet(schema, writer_properties, futures::stream::iter(prepared))
            .await
            .map_err(|err| io::Error::other(err.to_string()))?
        };
        Ok(PendingIcebergFile {
            content,
            file_uri,
            rows: receipt.rows,
            bytes: receipt.bytes,
            equality_ids,
            partition,
        })
    }

    fn grouped_file_location(
        &self,
        namespace: &str,
        content: PendingFileContent,
        identity: &str,
    ) -> Result<(String, String, String), io::Error> {
        let table_location = self.table_location(namespace);
        let root = parse_object_location(&table_location)?;
        let content_dir = match content {
            PendingFileContent::Data => "data",
            PendingFileContent::EqualityDeletes => "delete",
        };
        let object_name =
            skippr_object_writer::deterministic_object_key(content_dir, identity, "parquet")
                .map_err(|err| io::Error::other(err.to_string()))?;
        let file = root.join(&object_name);
        let (bucket, object_key) = file.parts();
        Ok((bucket, object_key, file.iceberg_uri()))
    }

    async fn load_cdc_shards_for(
        &self,
        namespace: &str,
        contract: &skippr_runtime_sdk::plugins::cdc::NamespaceContract,
        batches: &[RecordBatch],
        state: &mut CdcStateSession,
    ) -> Result<(), io::Error> {
        if contract.business_key_columns.is_empty() {
            return Err(io::Error::other(format!(
                "Iceberg CDC namespace '{}' requires business_key_columns",
                namespace
            )));
        }
        let mut touched_shards = Vec::new();
        for batch in batches {
            for row in 0..batch.num_rows() {
                let key = business_key_for_row(batch, &contract.business_key_columns, row)?;
                touched_shards.push(cdc_state_shard(&key));
            }
        }
        touched_shards.sort_unstable();
        touched_shards.dedup();
        self.ensure_cdc_shards_loaded(namespace, state, &touched_shards)
            .await
    }

    async fn ensure_cdc_shards_loaded(
        &self,
        namespace: &str,
        state: &mut CdcStateSession,
        shards: &[u8],
    ) -> Result<(), io::Error> {
        self.reject_leftover_monolithic_cdc_state(namespace).await?;
        for shard in shards {
            if state.loaded_shards.contains_key(shard) {
                continue;
            }
            let values = match self.load_cdc_state_shard(namespace, *shard).await? {
                Some(state) => state,
                None => LoadedCdcStateShard {
                    values: BTreeMap::new(),
                    etag: None,
                },
            };
            state.loaded_shards.insert(*shard, values);
        }
        Ok(())
    }

    async fn load_cdc_state_shard(
        &self,
        namespace: &str,
        shard: u8,
    ) -> Result<Option<LoadedCdcStateShard>, io::Error> {
        let state_uri = self.cdc_state_shard_uri(namespace, shard)?;
        let (bucket, key) = parse_object_location(&state_uri)?.parts();
        if bucket.is_empty() {
            let Some(bytes) = self.get_object_bytes(&bucket, &key).await? else {
                return Ok(None);
            };
            let values =
                serde_json::from_slice(&bytes).map_err(|err| io::Error::other(err.to_string()))?;
            return Ok(Some(LoadedCdcStateShard {
                values,
                etag: Some(content_etag(&bytes)),
            }));
        }
        let response = match self
            .s3_client
            .get_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) if is_s3_get_object_not_found_error(&err) => return Ok(None),
            Err(err) => {
                return Err(io::Error::other(format!(
                    "failed to load Iceberg CDC state shard {} from {}: {}",
                    shard, state_uri, err
                )))
            }
        };
        let etag = response.e_tag().map(str::to_string);
        let bytes = response
            .body
            .collect()
            .await
            .map_err(|err| io::Error::other(err.to_string()))?
            .into_bytes();
        let values =
            serde_json::from_slice(&bytes).map_err(|err| io::Error::other(err.to_string()))?;
        Ok(Some(LoadedCdcStateShard { values, etag }))
    }

    async fn persist_cdc_state_delta(
        &self,
        namespace: &str,
        delta: &BTreeMap<String, StoredWinnerFile>,
    ) -> Result<BTreeMap<u8, Vec<u8>>, io::Error> {
        let mut by_shard = BTreeMap::<u8, Vec<(&String, &StoredWinnerFile)>>::new();
        for (key, winner) in delta {
            by_shard
                .entry(cdc_state_shard(key))
                .or_default()
                .push((key, winner));
        }
        let shards = by_shard.keys().copied().collect::<Vec<_>>();
        let mut state = CdcStateSession::default();
        self.ensure_cdc_shards_loaded(namespace, &mut state, &shards)
            .await?;
        let unique = format!(
            "{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let mut promoted = BTreeMap::new();
        for (shard, updates) in by_shard {
            let mut loaded = state.loaded_shards.remove(&shard).ok_or_else(|| {
                io::Error::other(format!(
                    "Iceberg CDC state shard {} was not loaded before persistence",
                    shard
                ))
            })?;
            let state_uri = self.cdc_state_shard_uri(namespace, shard)?;
            let (bucket, key) = parse_object_location(&state_uri)?.parts();
            let mut persisted = false;
            for attempt in 1..=3 {
                if attempt > 1 {
                    loaded = match self.load_cdc_state_shard(namespace, shard).await? {
                        Some(loaded) => loaded,
                        None => LoadedCdcStateShard {
                            values: BTreeMap::new(),
                            etag: None,
                        },
                    };
                }
                apply_cdc_state_delta(&mut loaded.values, &updates)
                    .map_err(|err| io::Error::other(err))?;
                let live = self.load_cdc_state_shard(namespace, shard).await?;
                let live_etag = live.as_ref().and_then(|shard| shard.etag.clone());
                if live_etag != loaded.etag {
                    continue;
                }
                let bytes = serde_json::to_vec(&loaded.values)
                    .map_err(|err| io::Error::other(err.to_string()))?;
                let staged_key = if let Some(stem) = key.strip_suffix(".json") {
                    format!("{stem}.{unique}.json")
                } else {
                    format!("{key}.{unique}")
                };
                self.put_object_bytes(&bucket, &staged_key, bytes.clone().into())
                    .await?;
                let live_after = self.load_cdc_state_shard(namespace, shard).await?;
                if live_after.as_ref().and_then(|shard| shard.etag.clone()) != loaded.etag {
                    continue;
                }
                promoted.insert(shard, bytes);
                persisted = true;
                break;
            }
            if !persisted {
                return Err(io::Error::other(format!(
                    "failed to persist Iceberg CDC state shard {} after conditional retries",
                    shard
                )));
            }
        }
        Ok(promoted)
    }

    async fn promote_cdc_state(
        &self,
        namespace: &str,
        payloads: &BTreeMap<u8, Vec<u8>>,
    ) -> Result<(), io::Error> {
        for (shard, bytes) in payloads {
            let state_uri = self.cdc_state_shard_uri(namespace, *shard)?;
            let (bucket, key) = parse_object_location(&state_uri)?.parts();
            self.put_object_bytes(&bucket, &key, bytes.clone().into())
                .await?;
        }
        Ok(())
    }

    fn cdc_state_shard_uri(&self, namespace: &str, shard: u8) -> Result<String, io::Error> {
        let table_location = self.table_location(namespace);
        Ok(format!(
            "{}/metadata/skippr-cdc-state-v2/{shard:02}.json",
            table_location.trim_end_matches('/')
        ))
    }

    async fn reject_leftover_monolithic_cdc_state(&self, namespace: &str) -> Result<(), io::Error> {
        let table_location = self.table_location(namespace);
        let state_uri = format!(
            "{}/metadata/skippr-cdc-state.json",
            table_location.trim_end_matches('/')
        );
        let (bucket, key) = parse_object_location(&state_uri)?.parts();
        if self.object_exists(&bucket, &key).await? {
            return Err(io::Error::other(
                "legacy skippr-cdc-state.json is not replayed; CDC winners live in skippr-cdc-state-v2 shards",
            ));
        }
        Ok(())
    }

    async fn native_append(
        &self,
        stream: SendableRecordBatchStream,
        filename: String,
        cdc_ctx: Option<&skippr_runtime_sdk::plugins::cdc::SyncContext>,
        object_stem: Option<&str>,
    ) -> Result<(), io::Error> {
        let namespace = BufferChunker::decode_file_namespace(&filename);
        let catalog = Arc::clone(&self.catalog);
        let (version, metadata) = self.namespace_schema_state(&namespace).await?;
        let table = self.table_for_write(&namespace, version, &metadata).await?;
        assert_batch_columns_are_in_dest(
            stream.schema().as_ref(),
            table.metadata().current_schema(),
        )?;

        let (data_stream, delete_stream, state_updates, upsert_rows) = if let Some(ctx) = cdc_ctx {
            let _contract = ctx.require_contract()?;
            let prepared = self.prepare_cdc_stream(stream, &namespace, ctx).await?;
            (
                prepared.upsert_stream,
                prepared.delete_stream,
                prepared.state_updates,
                Some(prepared.upsert_rows),
            )
        } else {
            (stream, None, HashMap::new(), None)
        };

        let date_fields = iceberg_date_field_names(&metadata);
        let mut commit_files = Vec::new();
        let mut row_count = 0;
        if upsert_rows != Some(0) {
            let iceberg_schema = table.metadata().current_schema();
            let data_batches = collect_record_batches(data_stream)
                .await?
                .into_iter()
                .map(|batch| {
                    crate::parquet_util::coerce_timestamps_to_microseconds(batch).and_then(
                        |batch| self.stamp_time_partition_for(&namespace, batch, iceberg_schema),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            let data_batches = apply_iceberg_field_ids_to_batches(data_batches, iceberg_schema)?;
            let partition = partition_struct_from_table_and_batches(
                &table,
                &data_batches,
                self.require_homogeneous_partitions(&namespace),
            )?;
            let parquet_bytes = crate::parquet_util::serialize_to_parquet_for_iceberg(
                batch_stream(data_batches),
                &date_fields,
                &self.context.output_layout.order_fields,
            )
            .await?;
            row_count = parquet_bytes.num_rows as u64;
            if row_count > 0 {
                let data_file_uri = self
                    .write_parquet_file(
                        &namespace,
                        "data",
                        object_stem,
                        parquet_bytes.bytes.clone(),
                    )
                    .await?;
                commit_files.push(self.build_data_file(
                    &table,
                    DataContentType::Data,
                    data_file_uri,
                    row_count,
                    parquet_bytes.size_bytes as u64,
                    None,
                    partition,
                )?);
            }
        }

        if let Some(delete_stream) = delete_stream {
            let ctx = cdc_ctx
                .ok_or_else(|| io::Error::other("Iceberg CDC delete stream requires context"))?;
            let equality_ids = self
                .plan_cdc_commit(&table, &namespace, Some(ctx))
                .await?
                .ok_or_else(|| {
                    io::Error::other(format!(
                        "Iceberg CDC namespace '{}' could not plan equality-delete keys",
                        namespace
                    ))
                })?;
            let delete_batches = apply_iceberg_field_ids_to_batches(
                collect_record_batches(delete_stream).await?,
                table.metadata().current_schema(),
            )?;
            let delete_bytes = crate::parquet_util::serialize_to_parquet_for_iceberg(
                batch_stream(delete_batches),
                &date_fields,
                &self.context.output_layout.order_fields,
            )
            .await?;
            let delete_row_count = delete_bytes.num_rows as u64;
            if delete_row_count > 0 {
                let delete_file_uri = self
                    .write_parquet_file(&namespace, "delete", object_stem, delete_bytes.bytes)
                    .await?;
                commit_files.push(self.build_data_file(
                    &table,
                    DataContentType::EqualityDeletes,
                    delete_file_uri,
                    delete_row_count,
                    delete_bytes.size_bytes as u64,
                    Some(equality_ids),
                    Struct::empty(),
                )?);
            }
        }

        if commit_files.is_empty() {
            info!(
                "Iceberg commit skipped empty or stale batch for namespace '{}'",
                namespace
            );
            return Ok(());
        }

        let staged = if state_updates.is_empty() {
            BTreeMap::new()
        } else {
            self.persist_cdc_state_delta(&namespace, &state_updates.into_iter().collect())
                .await?
        };
        let committed = self
            .commit_append_with_retries(catalog.as_ref(), table.identifier().clone(), commit_files)
            .await?;
        if !staged.is_empty() {
            self.promote_cdc_state(&namespace, &staged).await?;
        }
        info!(
            "Committed Iceberg append namespace={} table={} rows={}",
            namespace,
            committed.identifier(),
            row_count
        );
        Ok(())
    }

    async fn native_policy_write(
        &self,
        stream: SendableRecordBatchStream,
        filename: String,
        contract: &SourceNamespaceContract,
        policy: WritePolicy,
        object_stem: Option<&str>,
    ) -> Result<(), io::Error> {
        let namespace = BufferChunker::decode_file_namespace(&filename);
        let catalog = Arc::clone(&self.catalog);

        if policy == WritePolicy::ReplaceTable {
            let table_ident = self.table_ident(&namespace)?;
            if catalog
                .table_exists(&table_ident)
                .await
                .map_err(|err| io::Error::other(err.to_string()))?
            {
                catalog
                    .drop_table(&table_ident)
                    .await
                    .map_err(|err| io::Error::other(err.to_string()))?;
                info!(
                    "Iceberg ReplaceTable dropped existing table '{}' before recreate",
                    table_ident
                );
            }
            self.table_cache.write().await.remove(&namespace);
            return self
                .native_append(stream, filename, None, object_stem)
                .await;
        }

        let (version, metadata) = self.namespace_schema_state(&namespace).await?;
        let table = self.table_for_write(&namespace, version, &metadata).await?;
        let batches = collect_record_batches(stream).await?;
        if batches.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Iceberg {:?} for namespace '{}' requires at least one row to derive delete scope",
                    policy, namespace
                ),
            ));
        }
        assert_batch_columns_are_in_dest(
            batches[0].schema().as_ref(),
            table.metadata().current_schema(),
        )?;

        let schema = batches[0].schema();
        let data_batch = arrow::compute::concat_batches(&schema, &batches)
            .map_err(|err| io::Error::other(err.to_string()))?;

        let delete_paths = match policy {
            WritePolicy::MergeByKey => &contract.primary_key,
            WritePolicy::ReplacePartition => &contract.partition_key,
            WritePolicy::Append | WritePolicy::ReplaceTable => {
                return Err(io::Error::other("unexpected write policy branch"));
            }
        };
        if delete_paths.is_empty() {
            return Err(io::Error::other(format!(
                "Iceberg {:?} for namespace '{}' requires non-empty key columns in source contract",
                policy, namespace
            )));
        }
        validate_flat_field_paths(delete_paths)?;

        let delete_columns: Vec<String> = delete_paths.iter().map(FieldPath::dotted).collect();
        if matches!(policy, WritePolicy::MergeByKey) {
            validate_no_duplicate_batch_keys(&data_batch, &delete_columns)?;
        }
        let delete_batch = project_batch_columns(
            &dedupe_batch_by_columns(&data_batch, &delete_columns)?,
            &delete_columns,
        )?;
        let equality_ids = plan_contract_equality_ids(&table, delete_paths)?;

        let date_fields = iceberg_date_field_names(&metadata);
        let mut commit_files = Vec::new();
        let mut row_count = 0u64;

        if delete_batch.num_rows() > 0 {
            let delete_batch =
                apply_iceberg_field_ids(delete_batch, table.metadata().current_schema())?;
            let delete_stream = batch_stream(vec![delete_batch]);
            let delete_bytes = crate::parquet_util::serialize_to_parquet_for_iceberg(
                delete_stream,
                &date_fields,
                &self.context.output_layout.order_fields,
            )
            .await?;
            let delete_row_count = delete_bytes.num_rows as u64;
            if delete_row_count > 0 {
                let delete_file_uri = self
                    .write_parquet_file(&namespace, "delete", object_stem, delete_bytes.bytes)
                    .await?;
                commit_files.push(self.build_data_file(
                    &table,
                    DataContentType::EqualityDeletes,
                    delete_file_uri,
                    delete_row_count,
                    delete_bytes.size_bytes as u64,
                    Some(equality_ids.clone()),
                    Struct::empty(),
                )?);
            }
        }

        if data_batch.num_rows() > 0 {
            let iceberg_schema = table.metadata().current_schema();
            let data_batch = crate::parquet_util::coerce_timestamps_to_microseconds(data_batch)?;
            let data_batch =
                self.stamp_time_partition_for(&namespace, data_batch, iceberg_schema)?;
            let data_batch = apply_iceberg_field_ids(data_batch, iceberg_schema)?;
            let partition = partition_struct_from_table_and_batches(
                &table,
                &[data_batch.clone()],
                self.require_homogeneous_partitions(&namespace),
            )?;
            let data_stream = batch_stream(vec![data_batch]);
            let parquet_bytes = crate::parquet_util::serialize_to_parquet_for_iceberg(
                data_stream,
                &date_fields,
                &self.context.output_layout.order_fields,
            )
            .await?;
            row_count = parquet_bytes.num_rows as u64;
            if row_count > 0 {
                let data_file_uri = self
                    .write_parquet_file(
                        &namespace,
                        "data",
                        object_stem,
                        parquet_bytes.bytes.clone(),
                    )
                    .await?;
                commit_files.push(self.build_data_file(
                    &table,
                    DataContentType::Data,
                    data_file_uri,
                    row_count,
                    parquet_bytes.size_bytes as u64,
                    None,
                    partition,
                )?);
            }
        }

        if commit_files.is_empty() {
            return Ok(());
        }

        let committed = self
            .commit_append_with_retries(catalog.as_ref(), table.identifier().clone(), commit_files)
            .await?;
        info!(
            "Committed Iceberg {:?} namespace={} table={} rows={}",
            policy,
            namespace,
            committed.identifier(),
            row_count
        );
        Ok(())
    }

    fn build_data_file(
        &self,
        table: &iceberg::table::Table,
        content_type: DataContentType,
        file_uri: String,
        row_count: u64,
        size_bytes: u64,
        equality_ids: Option<Vec<i32>>,
        partition: Struct,
    ) -> Result<iceberg::spec::DataFile, io::Error> {
        let mut builder = DataFileBuilder::default();
        builder
            .content(content_type)
            .file_path(file_uri)
            .file_format(DataFileFormat::Parquet)
            .partition(partition)
            .record_count(row_count)
            .file_size_in_bytes(size_bytes)
            .partition_spec_id(table.metadata().default_partition_spec().spec_id());
        if equality_ids.is_some() {
            builder.equality_ids(equality_ids);
        }
        builder
            .build()
            .map_err(|err| io::Error::other(err.to_string()))
    }

    async fn commit_append_with_retries(
        &self,
        catalog: &dyn Catalog,
        table_ident: TableIdent,
        commit_files: Vec<iceberg::spec::DataFile>,
    ) -> Result<iceberg::table::Table, io::Error> {
        let (data_files, delete_files) = partition_commit_files(commit_files);

        if delete_files.is_empty() {
            return self
                .commit_data_append_with_retries(catalog, table_ident, data_files)
                .await;
        }

        self.commit_equality_delta_with_retries(catalog, table_ident, data_files, delete_files)
            .await
    }

    /// The snapshot-property gate is the sole idempotency check, so a commit
    /// is never rebased onto a table the gate has not seen: a stale base fails
    /// its `RefSnapshotIdMatch` requirement and the next attempt reloads and
    /// re-gates. The first attempt reuses the caller's (cached) table.
    async fn commit_grouped_append_with_retries(
        &self,
        catalog: &dyn Catalog,
        table_ident: TableIdent,
        base: Option<iceberg::table::Table>,
        commit_files: Vec<iceberg::spec::DataFile>,
        manifest: &ObjectWriteManifest,
    ) -> Result<GroupedCommitResult, io::Error> {
        let (data_files, delete_files) = partition_commit_files(commit_files);
        let kind = if delete_files.is_empty() {
            "append"
        } else {
            "equality-delta"
        };
        let mut base = base;
        let mut last_err = None;
        for attempt in 1..=GROUPED_COMMIT_ATTEMPTS {
            if attempt > 2 {
                tokio::time::sleep(grouped_commit_backoff(attempt)).await;
            }
            let table = match base.take() {
                Some(table) => table,
                None => catalog
                    .load_table(&table_ident)
                    .await
                    .map_err(|err| io::Error::other(err.to_string()))?,
            };
            if table_has_grouped_snapshot(&table, manifest) {
                return Ok(GroupedCommitResult {
                    table,
                    already_committed: true,
                });
            }
            let tx = Transaction::new(&table);
            let tx = if delete_files.is_empty() {
                tx.fast_append()
                    .with_check_duplicate(false)
                    .set_snapshot_properties(self.grouped_commit_properties(manifest))
                    .add_data_files(data_files.clone())
                    .apply(tx)
            } else {
                let mut action = tx
                    .equality_delta_append()
                    .with_check_duplicate(false)
                    .set_snapshot_properties(self.grouped_commit_properties(manifest))
                    .add_delete_files(delete_files.clone());
                if !data_files.is_empty() {
                    action = action.add_data_files(data_files.clone());
                }
                action.apply(tx)
            }
            .map_err(|err| io::Error::other(err.to_string()))?;
            match tx.commit_without_rebase(catalog).await {
                Ok(table) => {
                    return Ok(GroupedCommitResult {
                        table,
                        already_committed: false,
                    })
                }
                Err(err) => {
                    warn!(
                        "Iceberg grouped {} commit attempt {} failed for {}: {}",
                        kind, attempt, table_ident, err
                    );
                    last_err = Some(err.to_string());
                }
            }
        }
        Err(io::Error::other(format!(
            "Iceberg grouped {} commit failed after retries for {}: {}",
            kind,
            table_ident,
            last_err.unwrap_or_else(|| "unknown error".to_string())
        )))
    }

    async fn commit_grouped_batch_with_retries(
        &self,
        catalog: &dyn Catalog,
        table_ident: TableIdent,
        base: Option<iceberg::table::Table>,
        commit_files: Vec<iceberg::spec::DataFile>,
        manifests: &[&ObjectWriteManifest],
    ) -> Result<GroupedCommitResult, io::Error> {
        let (data_files, delete_files) = partition_commit_files(commit_files);
        if !delete_files.is_empty() {
            return Err(io::Error::other(
                "snapshot batched Iceberg commit cannot include delete files",
            ));
        }
        if data_files.is_empty() {
            let table = match base {
                Some(table) => table,
                None => catalog
                    .load_table(&table_ident)
                    .await
                    .map_err(|err| io::Error::other(err.to_string()))?,
            };
            return Ok(GroupedCommitResult {
                table,
                already_committed: true,
            });
        }
        let properties = self.grouped_batch_commit_properties(manifests);
        let ids: Vec<&str> = manifests
            .iter()
            .map(|manifest| manifest.compaction_id.as_str())
            .collect();
        let mut base = base;
        let mut last_err = None;
        for attempt in 1..=GROUPED_COMMIT_ATTEMPTS {
            if attempt > 2 {
                tokio::time::sleep(grouped_commit_backoff(attempt)).await;
            }
            let table = match base.take() {
                Some(table) => table,
                None => catalog
                    .load_table(&table_ident)
                    .await
                    .map_err(|err| io::Error::other(err.to_string()))?,
            };
            if ids.iter().all(|id| table_has_compaction_id(&table, id)) {
                return Ok(GroupedCommitResult {
                    table,
                    already_committed: true,
                });
            }
            let tx = Transaction::new(&table);
            let tx = tx
                .fast_append()
                .with_check_duplicate(false)
                .set_snapshot_properties(properties.clone())
                .add_data_files(data_files.clone())
                .apply(tx)
                .map_err(|err| io::Error::other(err.to_string()))?;
            match tx.commit_without_rebase(catalog).await {
                Ok(table) => {
                    return Ok(GroupedCommitResult {
                        table,
                        already_committed: false,
                    })
                }
                Err(err) => {
                    warn!(
                        "Iceberg grouped snapshot-batch commit attempt {} failed for {}: {}",
                        attempt, table_ident, err
                    );
                    last_err = Some(err.to_string());
                }
            }
        }
        Err(io::Error::other(format!(
            "Iceberg grouped snapshot-batch commit failed after retries for {}: {}",
            table_ident,
            last_err.unwrap_or_else(|| "unknown error".to_string())
        )))
    }

    async fn commit_data_append_with_retries(
        &self,
        catalog: &dyn Catalog,
        table_ident: TableIdent,
        data_files: Vec<iceberg::spec::DataFile>,
    ) -> Result<iceberg::table::Table, io::Error> {
        let mut last_err: Option<String> = None;
        for attempt in 1..=3 {
            let table = catalog
                .load_table(&table_ident)
                .await
                .map_err(|err| io::Error::other(err.to_string()))?;
            let tx = Transaction::new(&table);
            let tx = tx
                .fast_append()
                .add_data_files(data_files.clone())
                .apply(tx)
                .map_err(|err| io::Error::other(err.to_string()))?;
            match tx.commit(catalog).await {
                Ok(table) => return Ok(table),
                Err(err) => {
                    let err = err.to_string();
                    if is_duplicate_iceberg_file_error(&err) {
                        info!(
                            "Iceberg append commit for {} already applied (idempotent WAL replay)",
                            table_ident
                        );
                        return catalog
                            .load_table(&table_ident)
                            .await
                            .map_err(|err| io::Error::other(err.to_string()));
                    }
                    warn!(
                        "Iceberg append commit attempt {} failed for {}: {}",
                        attempt, table_ident, err
                    );
                    last_err = Some(err);
                }
            }
        }
        Err(io::Error::other(format!(
            "Iceberg append commit failed after retries for {}: {}",
            table_ident,
            last_err.unwrap_or_else(|| "unknown error".to_string())
        )))
    }

    async fn commit_equality_delta_with_retries(
        &self,
        catalog: &dyn Catalog,
        table_ident: TableIdent,
        data_files: Vec<iceberg::spec::DataFile>,
        delete_files: Vec<iceberg::spec::DataFile>,
    ) -> Result<iceberg::table::Table, io::Error> {
        let mut last_err: Option<String> = None;
        for attempt in 1..=3 {
            let table = catalog
                .load_table(&table_ident)
                .await
                .map_err(|err| io::Error::other(err.to_string()))?;
            let tx = Transaction::new(&table);
            let mut action = tx
                .equality_delta_append()
                .add_delete_files(delete_files.clone());
            if !data_files.is_empty() {
                action = action.add_data_files(data_files.clone());
            }
            let tx = action
                .apply(tx)
                .map_err(|err| io::Error::other(err.to_string()))?;
            match tx.commit(catalog).await {
                Ok(table) => return Ok(table),
                Err(err) => {
                    let err = err.to_string();
                    if is_duplicate_iceberg_file_error(&err) {
                        info!(
                            "Iceberg equality-delta commit for {} already applied (idempotent WAL replay)",
                            table_ident
                        );
                        return catalog
                            .load_table(&table_ident)
                            .await
                            .map_err(|err| io::Error::other(err.to_string()));
                    }
                    warn!(
                        "Iceberg equality-delta commit attempt {} failed for {}: {}",
                        attempt, table_ident, err
                    );
                    last_err = Some(err);
                }
            }
        }
        Err(io::Error::other(format!(
            "Iceberg equality-delta commit failed after retries for {}: {}",
            table_ident,
            last_err.unwrap_or_else(|| "unknown error".to_string())
        )))
    }

    async fn prepare_cdc_stream(
        &self,
        stream: SendableRecordBatchStream,
        namespace: &str,
        ctx: &skippr_runtime_sdk::plugins::cdc::SyncContext,
    ) -> Result<PreparedCdcStreams, io::Error> {
        let contract = ctx.require_contract()?;
        let batches = collect_record_batches(stream).await?;
        let mut session = CdcStateSession::default();
        self.load_cdc_shards_for(namespace, contract, &batches, &mut session)
            .await?;
        let final_state = final_state_cdc_batches(contract, &batches, |key| {
            session
                .loaded_shards
                .get(&cdc_state_shard(key))
                .and_then(|shard| shard.values.get(key))
                .cloned()
        })?;
        let upsert_rows = final_state
            .upserts
            .iter()
            .map(|batch| batch.num_rows() as u64)
            .sum();
        let delete_stream = if final_state.deletes.is_empty() {
            None
        } else {
            Some(batch_stream(final_state.deletes))
        };
        Ok(PreparedCdcStreams {
            upsert_stream: batch_stream(final_state.upserts),
            delete_stream,
            state_updates: final_state.tokens.into_iter().collect(),
            upsert_rows,
        })
    }

    async fn write_parquet_file(
        &self,
        namespace: &str,
        content_dir: &str,
        object_stem: Option<&str>,
        bytes: bytes::Bytes,
    ) -> Result<String, io::Error> {
        let identity = native_parquet_identity(object_stem, &bytes);
        let content = match content_dir {
            "delete" => PendingFileContent::EqualityDeletes,
            _ => PendingFileContent::Data,
        };
        let (bucket, key, uri) = self.grouped_file_location(namespace, content, &identity)?;
        self.put_object_bytes(&bucket, &key, bytes).await?;
        Ok(uri)
    }

    fn idempotency_manifest_location(
        &self,
        namespace: &str,
        idempotency_key: &str,
    ) -> Result<ObjectLocation, io::Error> {
        let table_location = self.table_location(namespace);
        let object_name = manifest_object_name(&format!("{idempotency_key}.json"));
        Ok(parse_object_location(&table_location)?
            .join(&format!("metadata/skippr-idempotency/{object_name}")))
    }

    async fn read_manifest(
        &self,
        bucket: &str,
        key: &str,
    ) -> io::Result<Option<ObjectWriteManifest>> {
        let Some(bytes) = self.get_object_bytes(bucket, key).await? else {
            return Ok(None);
        };
        ObjectWriteManifest::from_json_bytes(&bytes).map(Some)
    }

    async fn manifest_matches(
        &self,
        bucket: &str,
        key: &str,
        expected: &ObjectWriteManifest,
    ) -> io::Result<bool> {
        match self.read_manifest(bucket, key).await? {
            Some(manifest) => Ok(manifest.matches_manifest(expected)),
            None => Ok(false),
        }
    }

    async fn write_manifest(
        &self,
        bucket: &str,
        key: &str,
        manifest: &ObjectWriteManifest,
    ) -> io::Result<()> {
        self.put_object_bytes(bucket, key, manifest.to_json_bytes()?.into())
            .await
    }

    async fn plan_cdc_commit(
        &self,
        table: &iceberg::table::Table,
        namespace: &str,
        cdc_ctx: Option<&skippr_runtime_sdk::plugins::cdc::SyncContext>,
    ) -> Result<Option<Vec<i32>>, io::Error> {
        let Some(ctx) = cdc_ctx else {
            return Ok(None);
        };
        let contract = ctx.require_contract()?;
        equality_ids_for_columns(table, namespace, &contract.business_key_columns).map(Some)
    }

    async fn ensure_table(
        &self,
        catalog: &dyn Catalog,
        namespace: &str,
        metadata: &OutputMetadata,
    ) -> Result<iceberg::table::Table, io::Error> {
        let table_ident = self.table_ident(namespace)?;
        let desired_schema = self.desired_iceberg_schema(namespace, metadata)?;
        if catalog
            .table_exists(&table_ident)
            .await
            .map_err(|err| io::Error::other(err.to_string()))?
        {
            let table = catalog
                .load_table(&table_ident)
                .await
                .map_err(|err| io::Error::other(err.to_string()))?;
            return self
                .publish_loaded(catalog, table, namespace, desired_schema)
                .await;
        }
        self.create_table_with_iceberg_schema(catalog, namespace, desired_schema)
            .await
    }

    /// An existing table must match the layout spec, except that a table with
    /// no snapshot is recreated. Then missing published fields are added.
    async fn publish_loaded(
        &self,
        catalog: &dyn Catalog,
        table: iceberg::table::Table,
        namespace: &str,
        desired_schema: Schema,
    ) -> Result<iceberg::table::Table, io::Error> {
        if self.live_spec_matches(&table, namespace)? {
            return ensure_live_table_has_published_schema(
                catalog,
                table,
                namespace,
                &desired_schema,
            )
            .await;
        }
        if !empty_table_may_replace_spec(&table) {
            return Err(time_partition::spec_mismatch_error());
        }
        info!(
            "Replacing empty Iceberg table with mismatched partition spec namespace={}",
            namespace
        );
        self.drop_table_if_exists(catalog, namespace).await?;
        let (namespace_ident, creation) = self.table_creation(namespace, desired_schema.clone())?;
        match catalog.create_table(&namespace_ident, creation).await {
            Ok(table) => Ok(table),
            Err(err) if is_table_already_present(&err) => {
                let table = catalog
                    .load_table(&self.table_ident(namespace)?)
                    .await
                    .map_err(|err| io::Error::other(err.to_string()))?;
                if !self.live_spec_matches(&table, namespace)? {
                    return Err(time_partition::spec_mismatch_error());
                }
                ensure_live_table_has_published_schema(catalog, table, namespace, &desired_schema)
                    .await
            }
            Err(err) => Err(io::Error::other(err.to_string())),
        }
    }

    fn table_creation(
        &self,
        namespace: &str,
        iceberg_schema: Schema,
    ) -> Result<(NamespaceIdent, TableCreation), io::Error> {
        let table_ident = self.table_ident(namespace)?;
        let namespace_ident = NamespaceIdent::from_strs([self.catalog_namespace()?.as_str()])
            .map_err(|err| io::Error::other(err.to_string()))?;
        let properties = HashMap::from([
            (
                "skippr.pipeline".to_string(),
                self.context.pipeline_name.clone(),
            ),
            ("skippr.binding".to_string(), format!("{:?}", self.binding)),
            (history::DELETE_AFTER_COMMIT.to_string(), "true".to_string()),
        ]);
        let partition_spec = layout_partition_spec(
            &iceberg_schema,
            &self.context.output_layout,
            self.is_deadletter_target(namespace),
        )?;
        let creation = TableCreation::builder()
            .name(table_ident.name().to_string())
            .schema(iceberg_schema)
            .partition_spec_opt(partition_spec)
            .properties(properties)
            .build();
        Ok((
            namespace_ident,
            TableCreation {
                location: Some(self.table_location(namespace)),
                ..creation
            },
        ))
    }

    async fn create_table_with_iceberg_schema(
        &self,
        catalog: &dyn Catalog,
        namespace: &str,
        iceberg_schema: Schema,
    ) -> Result<iceberg::table::Table, io::Error> {
        let (namespace_ident, creation) = self.table_creation(namespace, iceberg_schema.clone())?;
        self.ensure_catalog_namespace(catalog, &namespace_ident)
            .await?;
        match catalog.create_table(&namespace_ident, creation).await {
            Ok(table) => Ok(table),
            Err(err) if is_table_already_present(&err) => {
                let table = catalog
                    .load_table(&self.table_ident(namespace)?)
                    .await
                    .map_err(|err| io::Error::other(err.to_string()))?;
                self.publish_loaded(catalog, table, namespace, iceberg_schema)
                    .await
            }
            Err(err) => Err(io::Error::other(err.to_string())),
        }
    }

    fn catalog_namespace(&self) -> Result<String, io::Error> {
        Ok(self.config.table_namespace.clone())
    }

    async fn ensure_catalog_namespace(
        &self,
        catalog: &dyn Catalog,
        namespace_ident: &NamespaceIdent,
    ) -> Result<(), io::Error> {
        for attempt in 1..=3 {
            if catalog
                .namespace_exists(namespace_ident)
                .await
                .map_err(|err| io::Error::other(err.to_string()))?
            {
                return Ok(());
            }

            match catalog
                .create_namespace(namespace_ident, HashMap::new())
                .await
            {
                Ok(_) => return Ok(()),
                Err(err) => {
                    if is_namespace_already_present(&err) {
                        return Ok(());
                    }
                    if err.to_string().contains("ConcurrentModificationException") && attempt < 3 {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                    return Err(io::Error::other(err.to_string()));
                }
            }
        }

        Err(io::Error::other(
            "Iceberg namespace creation did not converge after retries",
        ))
    }

    fn table_ident(&self, namespace: &str) -> Result<TableIdent, io::Error> {
        let catalog_namespace = self.catalog_namespace()?;
        let table_name = self.table_name(namespace);
        TableIdent::from_strs([catalog_namespace.as_str(), table_name.as_str()])
            .map_err(|err| io::Error::other(err.to_string()))
    }

    fn table_name(&self, namespace: &str) -> String {
        iceberg_table_suffix(namespace)
    }

    fn table_location(&self, namespace: &str) -> String {
        to_iceberg_s3_uri(&format!(
            "{}/{}",
            self.config.location_root.trim_end_matches('/'),
            self.table_name(namespace)
        ))
    }
}

fn grouped_pending_key(manifest_key: &str) -> String {
    format!("{manifest_key}.pending-v2.json")
}

/// `upload_duration` is `None` when a crash-recovered pending receipt skipped encode/upload.
/// Covers the stale-cache first attempt plus contended retries; the vendored
/// in-transaction retry is bypassed so this is the only loop.
const GROUPED_COMMIT_ATTEMPTS: u32 = 8;

fn grouped_commit_backoff(attempt: u32) -> Duration {
    Duration::from_millis(100 << attempt.saturating_sub(3).min(5))
}

fn grouped_write_stats(
    pending: &IcebergGroupedPending,
    upload_duration: Option<Duration>,
    commit_duration: Duration,
) -> SinkWriteStats {
    let millis = |duration: Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    SinkWriteStats {
        // The host reconciles accepted rows against source messages; final-state
        // collapse writes fewer, so the transport reports the payload row count.
        rows: None,
        bytes: Some(pending.files.iter().map(|file| file.bytes).sum()),
        objects: Some(pending.files.len() as u64),
        encode_duration_ms: None,
        upload_duration_ms: upload_duration.map(millis),
        commit_duration_ms: Some(millis(commit_duration)),
    }
}

fn schema_version_invalidates_table_cache(installed: u64, incoming: u64) -> bool {
    incoming > installed
}

fn grouped_preparation_requires_lane(
    ctx: &skippr_runtime_sdk::plugins::GroupedSinkWriteContext<'_>,
    namespace: &str,
) -> bool {
    if ctx.cdc_ctx.is_some() {
        return true;
    }
    ctx.source_contract
        .cloned()
        .or_else(|| namespace_source_contract(namespace))
        .is_some_and(|contract| contract.write_policy == WritePolicy::ReplaceTable)
}

fn validate_grouped_pending(
    pending: &IcebergGroupedPending,
    namespace: &str,
    manifest: &ObjectWriteManifest,
    compaction_id: &str,
) -> Result<(), io::Error> {
    if pending.version != ICEBERG_GROUPED_PENDING_VERSION || pending.namespace != namespace {
        return Err(io::Error::other(format!(
            "unsupported Iceberg grouped pending receipt v{} for namespace '{}'",
            pending.version, pending.namespace
        )));
    }
    if !pending.manifest.matches_manifest(manifest) {
        return Err(io::Error::other(format!(
            "Iceberg grouped pending receipt mismatch for compaction '{}'",
            compaction_id
        )));
    }
    Ok(())
}

fn legacy_grouped_object_keys(table_prefix: &str, idempotency_key: &str) -> Vec<String> {
    [
        idempotency_key.to_string(),
        format!("{idempotency_key}-chunk-00000000"),
    ]
    .into_iter()
    .flat_map(|identity| {
        ["data", "delete"].into_iter().map(move |content_dir| {
            format!(
                "{}/{}/{}.parquet",
                table_prefix.trim_matches('/'),
                content_dir,
                identity
            )
        })
    })
    .collect()
}

fn native_parquet_identity(object_stem: Option<&str>, bytes: &[u8]) -> String {
    match object_stem.map(str::trim).filter(|stem| !stem.is_empty()) {
        Some(stem) => stem.to_string(),
        None => hex::encode(md5::compute(bytes).0),
    }
}

fn grouped_file_identity(
    idempotency_key: &str,
    content: PendingFileContent,
    roll_index: u64,
) -> String {
    let content = match content {
        PendingFileContent::Data => "data",
        PendingFileContent::EqualityDeletes => "delete",
    };
    format!("{idempotency_key}-{content}-{roll_index:08}")
}

fn cdc_state_shard(business_key: &str) -> u8 {
    md5::compute(business_key.as_bytes()).0[0] % ICEBERG_CDC_STATE_SHARDS
}

fn record_batch_memory_size(batch: &RecordBatch) -> usize {
    batch
        .columns()
        .iter()
        .map(|column| column.get_array_memory_size())
        .sum()
}

fn row_partition_values(
    iceberg_schema: &Schema,
    fields: &[PartitionField],
    batch: &RecordBatch,
    row: usize,
) -> Result<Vec<Option<StoredPartitionValue>>, io::Error> {
    fields
        .iter()
        .map(|field| {
            let source = iceberg_schema.field_by_id(field.source_id).ok_or_else(|| {
                io::Error::other(format!(
                    "Iceberg partition field {} has no source column",
                    field.field_id
                ))
            })?;
            let Some(col) = batch.column_by_name(source.name.as_str()) else {
                return Ok(None);
            };
            if field.transform == Transform::Identity {
                return Ok(stored_partition_value_at(col.as_ref(), row));
            }
            let Some(datum) = partition_source_datum(col.as_ref(), row) else {
                return Ok(None);
            };
            let func = create_transform_function(&field.transform)
                .map_err(|err| io::Error::other(err.to_string()))?;
            let transformed = func
                .transform_literal_result(&datum)
                .map_err(|err| io::Error::other(err.to_string()))?;
            Ok(Some(stored_partition_from_datum(&transformed)?))
        })
        .collect()
}

fn take_batch_rows(batch: &RecordBatch, indices: &[u32]) -> Result<RecordBatch, io::Error> {
    let idx = UInt32Array::from(indices.to_vec());
    let columns = batch
        .columns()
        .iter()
        .map(|col| take(col, &idx, None).map_err(|err| io::Error::other(err.to_string())))
        .collect::<Result<Vec<_>, _>>()?;
    RecordBatch::try_new(batch.schema(), columns).map_err(|err| io::Error::other(err.to_string()))
}

fn split_batches_by_partition(
    batches: Vec<RecordBatch>,
    iceberg_schema: &Schema,
    partition_spec: &iceberg::spec::PartitionSpec,
    require_homogeneous: bool,
) -> Result<Vec<Vec<RecordBatch>>, io::Error> {
    if !require_homogeneous || partition_spec.fields().is_empty() || batches.is_empty() {
        return Ok(if batches.is_empty() {
            Vec::new()
        } else {
            vec![batches]
        });
    }
    let fields = partition_spec.fields();
    let mut groups: HashMap<Vec<Option<StoredPartitionValue>>, Vec<RecordBatch>> = HashMap::new();
    for batch in batches {
        let mut rows_by_key: HashMap<Vec<Option<StoredPartitionValue>>, Vec<u32>> = HashMap::new();
        for row in 0..batch.num_rows() {
            let key = row_partition_values(iceberg_schema, fields, &batch, row)?;
            rows_by_key.entry(key).or_default().push(row as u32);
        }
        for (key, indices) in rows_by_key {
            groups
                .entry(key)
                .or_default()
                .push(take_batch_rows(&batch, &indices)?);
        }
    }
    Ok(groups.into_values().collect())
}

fn parquet_roll_limits(phase: SyncPhase) -> (usize, usize) {
    match phase {
        SyncPhase::Snapshot => (SNAPSHOT_FILE_MAX_ROWS, SNAPSHOT_FILE_MAX_INPUT_BYTES),
        SyncPhase::LiveCdc => (ICEBERG_FILE_MAX_ROWS, ICEBERG_FILE_MAX_INPUT_BYTES),
    }
}

fn roll_record_batches(batches: Vec<RecordBatch>) -> Vec<Vec<RecordBatch>> {
    roll_record_batches_with_limits(batches, ICEBERG_FILE_MAX_ROWS, ICEBERG_FILE_MAX_INPUT_BYTES)
}

fn roll_record_batches_with_limits(
    batches: Vec<RecordBatch>,
    max_rows: usize,
    max_bytes: usize,
) -> Vec<Vec<RecordBatch>> {
    let mut rolls = Vec::new();
    let mut current = Vec::new();
    let mut current_rows = 0usize;
    let mut current_bytes = 0usize;
    for batch in batches {
        if batch.num_rows() == 0 {
            continue;
        }
        let batch_bytes = record_batch_memory_size(&batch);
        let bytes_per_row =
            batch_bytes.saturating_add(batch.num_rows().saturating_sub(1)) / batch.num_rows();
        let rows_by_bytes = if bytes_per_row == 0 {
            max_rows
        } else {
            (max_bytes / bytes_per_row).max(1)
        };
        let slice_rows = max_rows.min(rows_by_bytes).max(1);
        let mut offset = 0usize;
        while offset < batch.num_rows() {
            let length = slice_rows.min(batch.num_rows() - offset);
            let slice = batch.slice(offset, length);
            let slice_bytes = record_batch_memory_size(&slice);
            let would_exceed = !current.is_empty()
                && (current_rows.saturating_add(length) > max_rows
                    || current_bytes.saturating_add(slice_bytes) > max_bytes);
            if would_exceed {
                rolls.push(std::mem::take(&mut current));
                current_rows = 0;
                current_bytes = 0;
            }
            current_rows = current_rows.saturating_add(length);
            current_bytes = current_bytes.saturating_add(slice_bytes);
            current.push(slice);
            offset = offset.saturating_add(length);
        }
    }
    if !current.is_empty() {
        rolls.push(current);
    }
    rolls
}

fn prepare_grouped_policy_batches(
    batches: Vec<RecordBatch>,
    policy: WritePolicy,
    delete_columns: &[String],
    merge_keys: &mut HashSet<String>,
) -> Result<(Vec<RecordBatch>, Vec<RecordBatch>), io::Error> {
    let mut delete_batches = Vec::new();
    for batch in &batches {
        if policy == WritePolicy::MergeByKey {
            for row in 0..batch.num_rows() {
                let key = business_key_for_row(batch, delete_columns, row)?;
                if !merge_keys.contains(&key) && merge_keys.len() >= ICEBERG_MAX_ENVELOPE_KEYS {
                    return Err(io::Error::other(format!(
                        "Iceberg grouped MergeByKey envelope exceeds the {} unique-key session bound",
                        ICEBERG_MAX_ENVELOPE_KEYS
                    )));
                }
                if !merge_keys.insert(key) {
                    return Err(io::Error::other(format!(
                        "Iceberg MergeByKey grouped envelope contains a duplicate key at row {}; provide a deterministic source order or deduplicate upstream",
                        row
                    )));
                }
            }
        }
        let delete_batch = project_batch_columns(
            &dedupe_batch_by_columns(batch, delete_columns)?,
            delete_columns,
        )?;
        if delete_batch.num_rows() > 0 {
            delete_batches.push(delete_batch);
        }
    }
    Ok((batches, delete_batches))
}

/// Final state of one `ExactOnceFinalState` CDC envelope.
struct CdcFinalState {
    /// The latest version of every key whose winning event is not a delete.
    upserts: Vec<RecordBatch>,
    /// Rows whose winning event is a delete, still in the source schema so upload
    /// can stamp the day partition. Iceberg applies an equality delete only to
    /// data files with an older sequence number, so `upserts` in the same commit
    /// survive while the previously committed version is retired.
    deletes: Vec<RecordBatch>,
    /// Winning StoredWinner per key the envelope changed.
    tokens: BTreeMap<String, StoredWinnerFile>,
}

struct CdcWinner {
    batch: usize,
    row: usize,
    winner: StoredWinnerFile,
    delete: bool,
}

fn stored_winner_file(batch: &RecordBatch, row: usize, token: &str) -> StoredWinnerFile {
    let seq = batch
        .column_by_name("_skippr_tie_seq")
        .and_then(|col| col.as_any().downcast_ref::<Int64Array>())
        .map(|col| col.value(row) as u64)
        .unwrap_or(0);
    let ordinal = batch
        .column_by_name("_skippr_tie_ordinal")
        .and_then(|col| col.as_any().downcast_ref::<Int32Array>())
        .map(|col| col.value(row) as u32)
        .unwrap_or(0);
    let tie_row = batch
        .column_by_name("_skippr_tie_row")
        .and_then(|col| col.as_any().downcast_ref::<Int64Array>())
        .map(|col| col.value(row) as u64)
        .unwrap_or(row as u64);
    StoredWinnerFile {
        order: token.to_string(),
        seq,
        ordinal,
        row: tie_row,
    }
}

/// Collapse an envelope to one event per business key: the highest order token
/// above the committed token wins. Iceberg sees each key at most once per commit.
fn final_state_cdc_batches(
    contract: &skippr_runtime_sdk::plugins::cdc::NamespaceContract,
    batches: &[RecordBatch],
    committed: impl Fn(&str) -> Option<StoredWinnerFile>,
) -> Result<CdcFinalState, io::Error> {
    let mut winners: HashMap<String, CdcWinner> = HashMap::new();
    for (batch_idx, batch) in batches.iter().enumerate() {
        let mutations = utf8_column(batch, "_skippr_mutation")?;
        let orders = utf8_column(batch, "_skippr_order_token")?;
        for row in 0..batch.num_rows() {
            let key = business_key_for_row(batch, &contract.business_key_columns, row)?;
            let token = validate_cdc_order_token(orders.value(row))?;
            let incoming = stored_winner_file(batch, row, token);
            let delete = match mutations.value(row) {
                "delete" => true,
                "snapshot" | "insert" | "update" => false,
                other => {
                    return Err(io::Error::other(format!(
                        "unsupported CDC mutation '{}'",
                        other
                    )))
                }
            };
            let seen = match winners.get(&key) {
                Some(winner) => Some(winner.winner.clone()),
                None => committed(&key),
            };
            if let Some(seen) = seen {
                if !seen
                    .incoming_replaces(&incoming)
                    .map_err(|err| io::Error::other(err))?
                {
                    continue;
                }
            }
            if !winners.contains_key(&key) && winners.len() >= ICEBERG_MAX_ENVELOPE_KEYS {
                return Err(io::Error::other(format!(
                    "Iceberg CDC envelope exceeds the {} unique-key session bound",
                    ICEBERG_MAX_ENVELOPE_KEYS
                )));
            }
            winners.insert(
                key,
                CdcWinner {
                    batch: batch_idx,
                    row,
                    winner: incoming,
                    delete,
                },
            );
        }
    }

    let mut upsert_masks: Vec<Vec<bool>> =
        batches.iter().map(|b| vec![false; b.num_rows()]).collect();
    let mut delete_masks = upsert_masks.clone();
    let mut tokens = BTreeMap::new();
    for (key, winner) in winners {
        let retire = committed(&key).is_some();
        if winner.delete {
            if retire {
                delete_masks[winner.batch][winner.row] = true;
            }
        } else {
            upsert_masks[winner.batch][winner.row] = true;
            if retire {
                delete_masks[winner.batch][winner.row] = true;
            }
        }
        tokens.insert(key, winner.winner);
    }

    let mut upserts = Vec::new();
    let mut deletes = Vec::new();
    for ((batch, upsert_mask), delete_mask) in batches.iter().zip(upsert_masks).zip(delete_masks) {
        let upsert = filter_record_batch(batch, &BooleanArray::from(upsert_mask))
            .map_err(|err| io::Error::other(err.to_string()))?;
        if upsert.num_rows() > 0 {
            upserts.push(upsert);
        }
        let delete = filter_record_batch(batch, &BooleanArray::from(delete_mask))
            .map_err(|err| io::Error::other(err.to_string()))?;
        if delete.num_rows() > 0 {
            deletes.push(delete);
        }
    }
    Ok(CdcFinalState {
        upserts,
        deletes,
        tokens,
    })
}

fn utf8_column<'b>(batch: &'b RecordBatch, name: &str) -> Result<&'b StringArray, io::Error> {
    let idx = batch
        .schema()
        .index_of(name)
        .map_err(|err| io::Error::other(err.to_string()))?;
    batch
        .column(idx)
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| io::Error::other(format!("{name} must be Utf8")))
}

fn equality_column_names(schema: &Schema, equality_ids: &[i32]) -> Result<Vec<String>, io::Error> {
    equality_ids
        .iter()
        .map(|id| {
            schema
                .field_by_id(*id)
                .map(|field| field.name.clone())
                .ok_or_else(|| {
                    io::Error::other(format!(
                        "Iceberg equality-delete field id {id} is not in the table schema"
                    ))
                })
        })
        .collect()
}

fn time_partition_source_present(
    batch: &RecordBatch,
    iceberg_schema: &Schema,
    partition_spec: &iceberg::spec::PartitionSpec,
) -> bool {
    partition_spec.fields().iter().any(|field| {
        iceberg_schema
            .field_by_id(field.source_id)
            .is_some_and(|source| batch.column_by_name(source.name.as_str()).is_some())
    })
}

fn time_partition_source_present_in_batches(
    batches: &[RecordBatch],
    iceberg_schema: &Schema,
    partition_spec: &iceberg::spec::PartitionSpec,
) -> bool {
    batches
        .iter()
        .any(|batch| time_partition_source_present(batch, iceberg_schema, partition_spec))
}

fn equality_ids_for_columns(
    table: &iceberg::table::Table,
    namespace: &str,
    columns: &[String],
) -> Result<Vec<i32>, io::Error> {
    if columns.is_empty() {
        return Err(io::Error::other(format!(
            "Iceberg CDC namespace '{}' requires business_key_columns",
            namespace
        )));
    }
    let schema = table.metadata().current_schema();
    columns
        .iter()
        .map(|column| {
            validate_flat_column_name(column)?;
            schema
                .field_by_name(column)
                .map(|field| field.id)
                .ok_or_else(|| {
                    io::Error::other(format!(
                        "Iceberg CDC business key '{}' is not present in namespace '{}'",
                        column, namespace
                    ))
                })
        })
        .collect()
}

/// Before the epoch reads as 0, which expires nothing.
fn wall_clock_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

impl<S: SinkSpec> IcebergWriter<S> {
    /// The idempotency gate plus the owning pipeline, which history expiry uses.
    fn grouped_commit_properties(&self, manifest: &ObjectWriteManifest) -> HashMap<String, String> {
        let mut properties = grouped_snapshot_properties(manifest);
        properties.insert(
            history::SNAPSHOT_PIPELINE.to_string(),
            self.context.pipeline_name.clone(),
        );
        properties
    }

    fn grouped_batch_commit_properties(
        &self,
        manifests: &[&ObjectWriteManifest],
    ) -> HashMap<String, String> {
        let mut properties = manifests
            .first()
            .map(|manifest| self.grouped_commit_properties(manifest))
            .unwrap_or_default();
        let ids: Vec<&str> = manifests
            .iter()
            .map(|manifest| manifest.compaction_id.as_str())
            .collect();
        properties.insert(
            SNAPSHOT_COMPACTION_IDS.to_string(),
            serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_string()),
        );
        properties
    }
}

fn grouped_snapshot_properties(manifest: &ObjectWriteManifest) -> HashMap<String, String> {
    HashMap::from([
        (
            SNAPSHOT_COMPACTION_ID.to_string(),
            manifest.compaction_id.clone(),
        ),
        (
            SNAPSHOT_IDEMPOTENCY_KEY.to_string(),
            manifest.idempotency_key.clone(),
        ),
        (
            SNAPSHOT_SCHEMA_FINGERPRINT.to_string(),
            manifest.schema_fingerprint.clone(),
        ),
        (
            SNAPSHOT_WAL_FINGERPRINT.to_string(),
            manifest
                .wal_refs_fingerprint_v2
                .clone()
                .unwrap_or_else(|| manifest.wal_refs_fingerprint.clone()),
        ),
        (
            SNAPSHOT_WAL_REF_COUNT.to_string(),
            manifest.wal_ref_count.to_string(),
        ),
        (
            SNAPSHOT_WAL_SLICES.to_string(),
            encode_wal_slices(&manifest.wal_slices),
        ),
    ])
}

/// Sole idempotency gate for grouped commits (the O(manifests) duplicate-file
/// scan is disabled), so snapshots carrying these properties must not expire.
fn table_has_grouped_snapshot(
    table: &iceberg::table::Table,
    manifest: &ObjectWriteManifest,
) -> bool {
    table_has_compaction_id(table, &manifest.compaction_id) || {
        let expected = grouped_snapshot_properties(manifest);
        table.metadata().snapshots().any(|snapshot| {
            expected.iter().all(|(key, value)| {
                snapshot
                    .summary()
                    .additional_properties
                    .get(key)
                    .is_some_and(|actual| actual == value)
            })
        })
    }
}

fn table_has_compaction_id(table: &iceberg::table::Table, compaction_id: &str) -> bool {
    table.metadata().snapshots().any(|snapshot| {
        let properties = &snapshot.summary().additional_properties;
        properties
            .get(SNAPSHOT_COMPACTION_ID)
            .is_some_and(|actual| actual == compaction_id)
            || properties
                .get(SNAPSHOT_COMPACTION_IDS)
                .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
                .is_some_and(|ids| ids.iter().any(|id| id == compaction_id))
    })
}

fn iceberg_table_suffix(namespace: &str) -> String {
    let raw = namespace.rsplit('.').next().unwrap_or(namespace);
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "table".to_string()
    } else {
        trimmed
    }
}

struct PreparedCdcStreams {
    upsert_stream: SendableRecordBatchStream,
    delete_stream: Option<SendableRecordBatchStream>,
    state_updates: HashMap<String, StoredWinnerFile>,
    upsert_rows: u64,
}

struct VecRecordBatchStream {
    schema: SchemaRef,
    batches: std::vec::IntoIter<RecordBatch>,
}

impl Stream for VecRecordBatchStream {
    type Item = Result<RecordBatch, DataFusionError>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> TaskPoll<Option<Self::Item>> {
        let this = self.get_mut();
        TaskPoll::Ready(this.batches.next().map(Ok))
    }
}

impl RecordBatchStream for VecRecordBatchStream {
    fn schema(&self) -> SchemaRef {
        self.schema.clone()
    }
}

fn batch_stream(batches: Vec<RecordBatch>) -> SendableRecordBatchStream {
    let schema = batches
        .first()
        .map(|batch| batch.schema())
        .unwrap_or_else(|| Arc::new(arrow::datatypes::Schema::empty()));
    Box::pin(VecRecordBatchStream {
        schema,
        batches: batches.into_iter(),
    })
}

async fn collect_record_batches(
    mut stream: SendableRecordBatchStream,
) -> Result<Vec<RecordBatch>, io::Error> {
    let mut batches = Vec::new();
    while let Some(batch) = stream.next().await {
        batches.push(batch.map_err(|err| io::Error::other(err.to_string()))?);
    }
    Ok(batches)
}

fn plan_contract_equality_ids(
    table: &iceberg::table::Table,
    key_paths: &[FieldPath],
) -> Result<Vec<i32>, io::Error> {
    validate_flat_field_paths(key_paths)?;
    let schema = table.metadata().current_schema();
    let mut equality_ids = Vec::with_capacity(key_paths.len());
    for path in key_paths {
        let column = path.dotted();
        let field = schema.field_by_name(&column).ok_or_else(|| {
            io::Error::other(format!(
                "Iceberg equality key '{}' is not present in table schema",
                column
            ))
        })?;
        equality_ids.push(field.id);
    }
    Ok(equality_ids)
}

fn validate_flat_field_paths(key_paths: &[FieldPath]) -> Result<(), io::Error> {
    for path in key_paths {
        let column = path.dotted();
        validate_flat_column_name(&column)?;
    }
    Ok(())
}

fn validate_flat_column_name(column: &str) -> Result<(), io::Error> {
    if column.contains('.') {
        return Err(io::Error::other(format!(
            "Iceberg equality key '{}' is nested/dotted; nested equality keys need a real nested resolver before they are supported",
            column
        )));
    }
    Ok(())
}

fn validate_no_duplicate_batch_keys(
    batch: &RecordBatch,
    columns: &[String],
) -> Result<(), io::Error> {
    let mut seen = HashSet::new();
    for row in 0..batch.num_rows() {
        let key = business_key_for_row(batch, columns, row)?;
        if !seen.insert(key) {
            return Err(io::Error::other(format!(
                "Iceberg MergeByKey batch contains duplicate key at row {}; provide a deterministic source order or deduplicate upstream",
                row
            )));
        }
    }
    Ok(())
}

fn dedupe_batch_by_columns(
    batch: &RecordBatch,
    columns: &[String],
) -> Result<RecordBatch, io::Error> {
    let mut seen = HashSet::new();
    let mut keep = Vec::with_capacity(batch.num_rows());
    for row in 0..batch.num_rows() {
        let key = business_key_for_row(batch, columns, row)?;
        if seen.insert(key) {
            keep.push(row);
        }
    }
    let mut keep_mask = vec![false; batch.num_rows()];
    for row in keep {
        keep_mask[row] = true;
    }
    let mask = BooleanArray::from(keep_mask);
    filter_record_batch(batch, &mask).map_err(|err| io::Error::other(err.to_string()))
}

fn project_batch_columns(
    batch: &RecordBatch,
    columns: &[String],
) -> Result<RecordBatch, io::Error> {
    let schema = batch.schema();
    let mut fields = Vec::with_capacity(columns.len());
    let mut projected: Vec<ArrayRef> = Vec::with_capacity(columns.len());
    for column in columns {
        validate_flat_column_name(column)?;
        let idx = schema
            .index_of(column)
            .map_err(|err| io::Error::other(err.to_string()))?;
        fields.push(schema.field(idx).clone());
        projected.push(batch.column(idx).clone());
    }
    RecordBatch::try_new(Arc::new(arrow::datatypes::Schema::new(fields)), projected)
        .map_err(|err| io::Error::other(err.to_string()))
}

fn apply_iceberg_field_ids_to_batches(
    batches: Vec<RecordBatch>,
    iceberg_schema: &Schema,
) -> Result<Vec<RecordBatch>, io::Error> {
    batches
        .into_iter()
        .map(|batch| apply_iceberg_field_ids(batch, iceberg_schema))
        .collect()
}

fn next_iceberg_schema_id(metadata: &iceberg::spec::TableMetadata) -> i32 {
    metadata
        .schemas_iter()
        .map(|schema| schema.schema_id())
        .max()
        .unwrap_or(0)
        + 1
}

/// Only a table that has never committed a snapshot may be recreated for a
/// spec mismatch; any snapshot history, even with zero data files, fails closed.
fn empty_table_may_replace_spec(table: &iceberg::table::Table) -> bool {
    table.metadata().snapshots().next().is_none()
}

const ICEBERG_SCHEMA_EVOLVE_ATTEMPTS: u32 = 4;

async fn ensure_live_table_has_published_schema(
    catalog: &dyn Catalog,
    mut table: iceberg::table::Table,
    namespace: &str,
    desired_schema: &Schema,
) -> Result<iceberg::table::Table, io::Error> {
    for _ in 0..ICEBERG_SCHEMA_EVOLVE_ATTEMPTS {
        let Some(evolved_schema) = merge_iceberg_schema_missing_fields(
            namespace,
            table.metadata().current_schema(),
            desired_schema,
            next_iceberg_schema_id(table.metadata()),
        )?
        else {
            return Ok(table);
        };
        info!(
            "Evolving Iceberg schema namespace={} table={} current_fields={} desired_fields={}",
            namespace,
            table.identifier(),
            table.metadata().current_schema().as_struct().fields().len(),
            desired_schema.as_struct().fields().len()
        );
        let ident = table.identifier().clone();
        let tx = Transaction::new(&table);
        let tx = tx
            .replace_schema(evolved_schema)
            .apply(tx)
            .map_err(|err| io::Error::other(err.to_string()))?;
        match tx.commit(catalog).await {
            Ok(committed) => return Ok(committed),
            Err(err) if err.kind() == iceberg::ErrorKind::CatalogCommitConflicts => {
                table = catalog
                    .load_table(&ident)
                    .await
                    .map_err(|err| io::Error::other(err.to_string()))?;
            }
            Err(err) => return Err(io::Error::other(err.to_string())),
        }
    }
    let missing = merge_iceberg_schema_missing_fields(
        namespace,
        table.metadata().current_schema(),
        desired_schema,
        next_iceberg_schema_id(table.metadata()),
    )?;
    if missing.is_none() {
        return Ok(table);
    }
    Err(io::Error::other(format!(
        "Iceberg schema evolve conflicts left published columns missing for namespace {namespace}"
    )))
}

fn assert_batch_columns_are_in_dest(arrow: &ArrowSchema, dest: &Schema) -> Result<(), io::Error> {
    skippr_runtime_sdk::plugins::alter_ddl::reject_batch_columns_missing_from(arrow, |name| {
        dest.field_by_name(name).is_some()
    })
}

/// Live schema plus every published field it lacks. `None` when nothing is
/// missing. A live field whose type differs from published fails closed.
fn merge_iceberg_schema_missing_fields(
    namespace: &str,
    current: &Schema,
    desired: &Schema,
    next_schema_id: i32,
) -> Result<Option<Schema>, io::Error> {
    let mut seen_field_ids = HashMap::<i32, ()>::new();
    for field in current.as_struct().fields() {
        collect_iceberg_field_ids(field, &mut seen_field_ids);
    }
    let fields = merge_struct_fields(
        namespace,
        current.as_struct(),
        desired.as_struct(),
        Vec::new(),
        &mut seen_field_ids,
    )?;
    if fields.as_slice() == current.as_struct().fields() {
        return Ok(None);
    }
    Schema::builder()
        .with_schema_id(next_schema_id)
        .with_fields(fields)
        .build()
        .map(Some)
        .map_err(|err| io::Error::other(err.to_string()))
}

fn merge_struct_fields(
    namespace: &str,
    current: &StructType,
    desired: &StructType,
    path: Vec<String>,
    seen_field_ids: &mut HashMap<i32, ()>,
) -> Result<Vec<Arc<NestedField>>, io::Error> {
    let mut fields: Vec<Arc<NestedField>> = current.fields().iter().cloned().collect();
    for want in desired.fields() {
        match current.field_by_name(&want.name) {
            None => {
                fields.push(remap_iceberg_field_ids(
                    namespace,
                    want,
                    path.clone(),
                    seen_field_ids,
                ));
            }
            Some(have) => {
                let merged = merge_existing_iceberg_field(
                    namespace,
                    have,
                    want,
                    path.clone(),
                    seen_field_ids,
                )?;
                if let Some(slot) = fields.iter_mut().find(|field| field.name == want.name) {
                    *slot = merged;
                }
            }
        }
    }
    Ok(fields)
}

fn merge_existing_iceberg_field(
    namespace: &str,
    have: &NestedField,
    want: &NestedField,
    mut path: Vec<String>,
    seen_field_ids: &mut HashMap<i32, ()>,
) -> Result<Arc<NestedField>, io::Error> {
    path.push(have.name.clone());
    let field_type = merge_existing_iceberg_type(
        namespace,
        &have.field_type,
        &want.field_type,
        &have.name,
        path,
        seen_field_ids,
    )?;
    Ok(Arc::new(NestedField {
        id: have.id,
        name: have.name.clone(),
        required: have.required,
        field_type: Box::new(field_type),
        doc: have.doc.clone(),
        initial_default: have.initial_default.clone(),
        write_default: have.write_default.clone(),
    }))
}

fn merge_existing_iceberg_type(
    namespace: &str,
    have: &Type,
    want: &Type,
    field_name: &str,
    path: Vec<String>,
    seen_field_ids: &mut HashMap<i32, ()>,
) -> Result<Type, io::Error> {
    match (have, want) {
        (Type::Struct(have), Type::Struct(want)) => Ok(Type::Struct(StructType::new(
            merge_struct_fields(namespace, have, want, path, seen_field_ids)?,
        ))),
        (Type::List(have), Type::List(want)) => {
            let element = merge_existing_iceberg_field(
                namespace,
                &have.element_field,
                &want.element_field,
                path,
                seen_field_ids,
            )?;
            Ok(Type::List(ListType::new(element)))
        }
        (Type::Map(have), Type::Map(want)) => {
            let key = merge_existing_iceberg_field(
                namespace,
                &have.key_field,
                &want.key_field,
                path.clone(),
                seen_field_ids,
            )?;
            let value = merge_existing_iceberg_field(
                namespace,
                &have.value_field,
                &want.value_field,
                path,
                seen_field_ids,
            )?;
            Ok(Type::Map(MapType::new(key, value)))
        }
        (Type::Primitive(have_ty), Type::Primitive(want_ty)) if have_ty == want_ty => {
            Ok(Type::Primitive(have_ty.clone()))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Iceberg field '{field_name}' live type {have} does not match published {want}"
            ),
        )),
    }
}

fn collect_iceberg_field_ids(field: &NestedField, seen_field_ids: &mut HashMap<i32, ()>) {
    seen_field_ids.insert(field.id, ());
    collect_iceberg_type_field_ids(&field.field_type, seen_field_ids);
}

fn collect_iceberg_type_field_ids(field_type: &Type, seen_field_ids: &mut HashMap<i32, ()>) {
    match field_type {
        Type::Primitive(_) => {}
        Type::Struct(struct_type) => {
            for child in struct_type.fields() {
                collect_iceberg_field_ids(child, seen_field_ids);
            }
        }
        Type::List(list_type) => {
            collect_iceberg_field_ids(&list_type.element_field, seen_field_ids);
        }
        Type::Map(map_type) => {
            collect_iceberg_field_ids(&map_type.key_field, seen_field_ids);
            collect_iceberg_field_ids(&map_type.value_field, seen_field_ids);
        }
    }
}

fn remap_iceberg_field_ids(
    namespace: &str,
    field: &NestedField,
    mut path: Vec<String>,
    seen_field_ids: &mut HashMap<i32, ()>,
) -> Arc<NestedField> {
    path.push(field.name.clone());
    let field_id = if field.id != 0 && !seen_field_ids.contains_key(&field.id) {
        field.id
    } else {
        unique_iceberg_field_id(namespace, &path, seen_field_ids)
    };
    seen_field_ids.insert(field_id, ());
    Arc::new(NestedField {
        id: field_id,
        name: field.name.clone(),
        required: field.required,
        field_type: Box::new(remap_iceberg_type_field_ids(
            namespace,
            &field.field_type,
            path,
            seen_field_ids,
        )),
        doc: field.doc.clone(),
        initial_default: field.initial_default.clone(),
        write_default: field.write_default.clone(),
    })
}

fn remap_iceberg_type_field_ids(
    namespace: &str,
    field_type: &Type,
    path: Vec<String>,
    seen_field_ids: &mut HashMap<i32, ()>,
) -> Type {
    match field_type {
        Type::Primitive(primitive) => Type::Primitive(primitive.clone()),
        Type::Struct(struct_type) => Type::Struct(iceberg::spec::StructType::new(
            struct_type
                .fields()
                .iter()
                .map(|child| {
                    remap_iceberg_field_ids(namespace, child, path.clone(), seen_field_ids)
                })
                .collect(),
        )),
        Type::List(list_type) => Type::List(ListType::new(remap_iceberg_field_ids(
            namespace,
            &list_type.element_field,
            path,
            seen_field_ids,
        ))),
        Type::Map(map_type) => Type::Map(MapType::new(
            remap_iceberg_field_ids(namespace, &map_type.key_field, path.clone(), seen_field_ids),
            remap_iceberg_field_ids(namespace, &map_type.value_field, path, seen_field_ids),
        )),
    }
}

fn align_batch_to_iceberg_schema(
    batch: RecordBatch,
    iceberg_schema: &Schema,
) -> Result<RecordBatch, io::Error> {
    let schema = batch.schema();
    for field in schema.fields() {
        validate_flat_column_name(field.name())?;
        if iceberg_schema.field_by_name(field.name()).is_none() {
            if is_skippr_cdc_column(field.name()) {
                continue;
            }
            return Err(io::Error::other(format!(
                "Iceberg field '{}' is not present in table schema; schema must be evolved before writing",
                field.name()
            )));
        }
    }
    let mut fields = Vec::new();
    let mut columns = Vec::new();
    for iceberg_field in iceberg_schema.as_struct().fields() {
        let Ok(idx) = schema.index_of(&iceberg_field.name) else {
            continue;
        };
        fields.push(schema.field(idx).clone());
        columns.push(batch.column(idx).clone());
    }
    RecordBatch::try_new(Arc::new(ArrowSchema::new(fields)), columns)
        .map_err(|err| io::Error::other(err.to_string()))
}

fn apply_iceberg_field_ids(
    batch: RecordBatch,
    iceberg_schema: &Schema,
) -> Result<RecordBatch, io::Error> {
    let batch = align_batch_to_iceberg_schema(batch, iceberg_schema)?;
    let schema = batch.schema();
    let mut fields = Vec::with_capacity(schema.fields().len());
    for field in schema.fields().iter() {
        let mut annotated = field.as_ref().clone();
        validate_flat_column_name(field.name())?;
        let iceberg_field = iceberg_schema.field_by_name(field.name()).ok_or_else(|| {
            io::Error::other(format!(
                "Iceberg field '{}' is not present in table schema; schema must be evolved before writing",
                field.name()
            ))
        })?;
        let mut metadata = annotated.metadata().clone();
        metadata.insert(
            PARQUET_FIELD_ID_META_KEY.to_string(),
            iceberg_field.id.to_string(),
        );
        annotated = annotated.with_metadata(metadata);
        fields.push(Arc::new(annotated));
    }
    let annotated_schema = Arc::new(ArrowSchema::new_with_metadata(
        fields,
        schema.metadata().clone(),
    ));
    RecordBatch::try_new(annotated_schema, batch.columns().to_vec())
        .map_err(|err| io::Error::other(err.to_string()))
}

fn business_key_for_row(
    batch: &RecordBatch,
    business_key_columns: &[String],
    row: usize,
) -> Result<String, io::Error> {
    let mut owned = Vec::with_capacity(business_key_columns.len());
    for column in business_key_columns {
        validate_flat_column_name(column)?;
        let idx = batch
            .schema()
            .index_of(column)
            .map_err(|err| io::Error::other(err.to_string()))?;
        let array = batch.column(idx);
        if array.is_null(row) {
            return Err(io::Error::other(format!(
                "CDC business key '{}' is null at row {}",
                column, row
            )));
        }
        let value = array_value_to_string(array.as_ref(), row)
            .map_err(|err| io::Error::other(err.to_string()))?;
        owned.push((column.as_bytes().to_vec(), value.into_bytes()));
    }
    let parts: Vec<(&[u8], &[u8])> = owned
        .iter()
        .map(|(name, value)| (name.as_slice(), value.as_slice()))
        .collect();
    Ok(hex::encode(skippr_cdc::encode_business_key(&parts)))
}

fn validate_cdc_order_token(token: &str) -> Result<&str, io::Error> {
    if token.is_empty() || token.len() % 2 != 0 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::other(format!(
            "CDC order token '{}' is not fixed-width hex",
            token
        )));
    }
    Ok(token)
}

fn is_s3_get_object_not_found_error(err: &SdkError<GetObjectError>) -> bool {
    if err
        .raw_response()
        .is_some_and(|response| response.status().as_u16() == 404)
    {
        return true;
    }
    if let Some(service_error) = err.as_service_error() {
        if is_s3_not_found_code(service_error.code()) {
            return true;
        }
        if service_error
            .message()
            .is_some_and(is_s3_not_found_error_text)
        {
            return true;
        }
    }
    is_s3_not_found_error_text(&err.to_string())
}

fn is_s3_not_found_code(code: Option<&str>) -> bool {
    matches!(
        code,
        Some("NoSuchKey" | "NotFound" | "NotFoundException" | "404")
    )
}

fn is_s3_not_found_error_text(err: &str) -> bool {
    err.contains("NoSuchKey")
        || err.contains("NotFound")
        || err.contains("status code: 404")
        || err.contains("404 Not Found")
}

fn stored_partition_value_at(column: &dyn Array, row: usize) -> Option<StoredPartitionValue> {
    if column.is_null(row) {
        return None;
    }
    if let Some(arr) = column.as_any().downcast_ref::<StringArray>() {
        return Some(StoredPartitionValue::String(arr.value(row).to_string()));
    }
    if let Some(arr) = column.as_any().downcast_ref::<BooleanArray>() {
        return Some(StoredPartitionValue::Bool(arr.value(row)));
    }
    if let Some(arr) = column.as_any().downcast_ref::<Int32Array>() {
        return Some(StoredPartitionValue::Int(i64::from(arr.value(row))));
    }
    if let Some(arr) = column.as_any().downcast_ref::<UInt32Array>() {
        return Some(StoredPartitionValue::Int(i64::from(arr.value(row))));
    }
    if let Some(arr) = column.as_any().downcast_ref::<Int64Array>() {
        return Some(StoredPartitionValue::Int(arr.value(row)));
    }
    None
}

fn first_non_null_partition_value(
    batches: &[RecordBatch],
    name: &str,
) -> Option<StoredPartitionValue> {
    for batch in batches {
        let Some(col) = batch.column_by_name(name) else {
            continue;
        };
        for i in 0..col.len() {
            if let Some(value) = stored_partition_value_at(col.as_ref(), i) {
                return Some(value);
            }
        }
    }
    None
}

fn homogeneous_partition_value(
    batches: &[RecordBatch],
    name: &str,
) -> Result<Option<StoredPartitionValue>, io::Error> {
    let mut seen: Option<StoredPartitionValue> = None;
    let mut saw_null = false;
    let mut saw_value = false;
    let mut saw_column = false;
    for batch in batches {
        let Some(col) = batch.column_by_name(name) else {
            continue;
        };
        saw_column = true;
        for i in 0..col.len() {
            match stored_partition_value_at(col.as_ref(), i) {
                None => {
                    saw_null = true;
                    if saw_value {
                        return Err(mixed_identity_partition_error(name));
                    }
                }
                Some(value) => {
                    saw_value = true;
                    if saw_null {
                        return Err(mixed_identity_partition_error(name));
                    }
                    if let Some(prev) = &seen {
                        if prev != &value {
                            return Err(mixed_identity_partition_error(name));
                        }
                    } else {
                        seen = Some(value);
                    }
                }
            }
        }
    }
    if !saw_column {
        return Err(io::Error::other(format!(
            "Iceberg data file is missing identity partition column '{name}'"
        )));
    }
    Ok(seen)
}

fn mixed_identity_partition_error(name: &str) -> io::Error {
    io::Error::other(format!(
        "Iceberg data file mixes partition values for '{name}'"
    ))
}

fn stored_partition_from_spec_fields(
    iceberg_schema: &Schema,
    fields: &[PartitionField],
    batches: &[RecordBatch],
    require_homogeneous: bool,
) -> Result<Vec<Option<StoredPartitionValue>>, io::Error> {
    if fields.is_empty() {
        return Ok(Vec::new());
    }
    fields
        .iter()
        .map(|field| {
            let source = iceberg_schema.field_by_id(field.source_id).ok_or_else(|| {
                io::Error::other(format!(
                    "Iceberg partition field {} has no source column",
                    field.field_id
                ))
            })?;
            if field.transform == Transform::Identity {
                if require_homogeneous {
                    homogeneous_partition_value(batches, source.name.as_str())
                } else {
                    Ok(first_non_null_partition_value(
                        batches,
                        source.name.as_str(),
                    ))
                }
            } else {
                homogeneous_transformed_partition_value(
                    batches,
                    source.name.as_str(),
                    field.transform,
                )
            }
        })
        .collect()
}

fn homogeneous_transformed_partition_value(
    batches: &[RecordBatch],
    name: &str,
    transform: Transform,
) -> Result<Option<StoredPartitionValue>, io::Error> {
    let func =
        create_transform_function(&transform).map_err(|err| io::Error::other(err.to_string()))?;
    let mut seen: Option<StoredPartitionValue> = None;
    let mut saw_null = false;
    let mut saw_value = false;
    let mut saw_column = false;
    for batch in batches {
        let Some(col) = batch.column_by_name(name) else {
            continue;
        };
        saw_column = true;
        for i in 0..col.len() {
            let Some(datum) = partition_source_datum(col.as_ref(), i) else {
                saw_null = true;
                if saw_value {
                    return Err(mixed_identity_partition_error(name));
                }
                continue;
            };
            let transformed = func
                .transform_literal_result(&datum)
                .map_err(|err| io::Error::other(err.to_string()))?;
            let value = stored_partition_from_datum(&transformed)?;
            saw_value = true;
            if saw_null {
                return Err(mixed_identity_partition_error(name));
            }
            if let Some(prev) = &seen {
                if prev != &value {
                    return Err(mixed_identity_partition_error(name));
                }
            } else {
                seen = Some(value);
            }
        }
    }
    if !saw_column {
        return Err(io::Error::other(format!(
            "Iceberg data file is missing time partition column '{name}'"
        )));
    }
    Ok(seen)
}

fn partition_source_datum(column: &dyn Array, row: usize) -> Option<Datum> {
    if row >= column.len() || column.is_null(row) {
        return None;
    }
    if let Some(arr) = column.as_any().downcast_ref::<TimestampMicrosecondArray>() {
        return Some(Datum::timestamp_micros(arr.value(row)));
    }
    if let Some(arr) = column.as_any().downcast_ref::<TimestampMillisecondArray>() {
        return Some(Datum::timestamp_micros(
            arr.value(row).saturating_mul(1_000),
        ));
    }
    if let Some(arr) = column.as_any().downcast_ref::<TimestampSecondArray>() {
        return Some(Datum::timestamp_micros(
            arr.value(row).saturating_mul(1_000_000),
        ));
    }
    if let Some(arr) = column.as_any().downcast_ref::<TimestampNanosecondArray>() {
        return Some(Datum::timestamp_micros(arr.value(row) / 1_000));
    }
    if let Some(arr) = column.as_any().downcast_ref::<Date32Array>() {
        return Some(Datum::date(arr.value(row)));
    }
    if let Some(arr) = column.as_any().downcast_ref::<Int64Array>() {
        let secs = skippr_runtime_sdk::helpers::Helpers::posix_seconds_from_i64(arr.value(row));
        return Some(Datum::timestamp_micros(secs.saturating_mul(1_000_000)));
    }
    None
}

fn stored_partition_from_datum(datum: &Datum) -> Result<StoredPartitionValue, io::Error> {
    match datum.literal() {
        PrimitiveLiteral::Boolean(v) => Ok(StoredPartitionValue::Bool(*v)),
        PrimitiveLiteral::Int(v) => Ok(StoredPartitionValue::Int(i64::from(*v))),
        PrimitiveLiteral::Long(v) => Ok(StoredPartitionValue::Int(*v)),
        PrimitiveLiteral::String(v) => Ok(StoredPartitionValue::String(v.clone())),
        other => Err(io::Error::other(format!(
            "unsupported Iceberg partition literal {other:?}"
        ))),
    }
}

/// iceberg-rust requires every committed file's partition struct to match the
/// table spec field count. Grouped equality deletes are projected to keys only,
/// so they would otherwise land as `Struct::empty()` on a day-partitioned table.
fn align_equality_delete_partitions(files: &mut [PendingIcebergFile]) {
    let Some(part) = files
        .iter()
        .find(|file| file.content == PendingFileContent::Data && !file.partition.is_empty())
        .map(|file| file.partition.clone())
    else {
        return;
    };
    for file in files.iter_mut() {
        if file.content == PendingFileContent::EqualityDeletes && file.partition.is_empty() {
            file.partition = part.clone();
        }
    }
}

struct LiveAlterFiles {
    data: Vec<iceberg::spec::DataFile>,
    equality_deletes: Vec<iceberg::spec::DataFile>,
    has_position_deletes: bool,
}

async fn live_alter_files(table: &iceberg::table::Table) -> io::Result<LiveAlterFiles> {
    let Some(snapshot) = table.metadata().current_snapshot() else {
        return Ok(LiveAlterFiles {
            data: Vec::new(),
            equality_deletes: Vec::new(),
            has_position_deletes: false,
        });
    };
    let to_io = |err: iceberg::Error| io::Error::other(err.to_string());
    let list = snapshot
        .load_manifest_list(table.file_io(), table.metadata())
        .await
        .map_err(to_io)?;
    let mut files = LiveAlterFiles {
        data: Vec::new(),
        equality_deletes: Vec::new(),
        has_position_deletes: false,
    };
    for manifest in list.entries() {
        let loaded = manifest
            .load_manifest(table.file_io())
            .await
            .map_err(to_io)?;
        for entry in loaded.entries() {
            if !entry.is_alive() {
                continue;
            }
            match entry.content_type() {
                DataContentType::PositionDeletes => files.has_position_deletes = true,
                DataContentType::EqualityDeletes => {
                    files.equality_deletes.push(entry.data_file().clone());
                }
                DataContentType::Data => files.data.push(entry.data_file().clone()),
            }
        }
    }
    Ok(files)
}

fn stored_partition_to_struct(values: &[Option<StoredPartitionValue>]) -> Struct {
    Struct::from_iter(values.iter().map(|value| {
        value.as_ref().map(|stored| match stored {
            StoredPartitionValue::Bool(v) => Literal::Primitive(PrimitiveLiteral::Boolean(*v)),
            StoredPartitionValue::Int(v) => {
                if *v >= i64::from(i32::MIN) && *v <= i64::from(i32::MAX) {
                    Literal::Primitive(PrimitiveLiteral::Int(*v as i32))
                } else {
                    Literal::Primitive(PrimitiveLiteral::Long(*v))
                }
            }
            StoredPartitionValue::String(v) => {
                Literal::Primitive(PrimitiveLiteral::String(v.clone()))
            }
        })
    }))
}

fn partition_struct_from_table_and_batches(
    table: &iceberg::table::Table,
    batches: &[RecordBatch],
    require_homogeneous: bool,
) -> Result<Struct, io::Error> {
    let spec = table.metadata().default_partition_spec();
    if spec.is_unpartitioned() {
        return Ok(Struct::empty());
    }
    let values = stored_partition_from_spec_fields(
        table.metadata().current_schema(),
        spec.fields(),
        batches,
        require_homogeneous,
    )?;
    Ok(stored_partition_to_struct(&values))
}

fn append_identity_date_columns(
    namespace: &str,
    schema: Schema,
    layout: &skippr_runtime_sdk::protocol::RuntimeOutputLayout,
) -> Result<Schema, io::Error> {
    if !time_partition::layout_uses_identity_date_columns(layout) {
        return Ok(schema);
    }
    let unit = layout
        .time_partition_granularity
        .as_deref()
        .map(str::trim)
        .unwrap_or_default();
    let names = time_partition::identity_date_column_names(unit)?;
    let mut fields: Vec<Arc<NestedField>> = schema.as_struct().fields().to_vec();
    let mut seen_field_ids: HashMap<i32, ()> = fields.iter().map(|field| (field.id, ())).collect();
    for name in names {
        if fields.iter().any(|field| field.name == name) {
            continue;
        }
        let field_id = unique_iceberg_field_id(namespace, &[name.to_string()], &seen_field_ids);
        seen_field_ids.insert(field_id, ());
        fields.push(Arc::new(NestedField::new(
            field_id,
            name,
            Type::Primitive(PrimitiveType::Int),
            false,
        )));
    }
    Schema::builder()
        .with_schema_id(schema.schema_id())
        .with_fields(fields)
        .build()
        .map_err(|err| io::Error::other(err.to_string()))
}

fn iceberg_schema_from_output_metadata(
    namespace: &str,
    metadata: &OutputMetadata,
    include_cdc_columns: bool,
) -> Result<Schema, io::Error> {
    let mut fields = Vec::new();
    let mut seen_field_ids = HashMap::<i32, ()>::new();
    for (_, field) in metadata.child_fields() {
        fields.push(Arc::new(field_to_nested_field(
            namespace,
            field,
            Vec::new(),
            &mut seen_field_ids,
        )?));
    }
    if include_cdc_columns {
        append_cdc_encoded_fields(namespace, &mut fields, &mut seen_field_ids);
    }
    Schema::builder()
        .with_schema_id(0)
        .with_fields(fields)
        .build()
        .map_err(|err| io::Error::other(err.to_string()))
}

const SKIPPR_CDC_COLUMN_NAMES: &[&str] = &[
    "_skippr_mutation",
    "_skippr_order_token",
    "_skippr_tie_seq",
    "_skippr_tie_ordinal",
    "_skippr_tie_row",
];

fn is_skippr_cdc_column(name: &str) -> bool {
    SKIPPR_CDC_COLUMN_NAMES.contains(&name)
}

fn skippr_cdc_column_type(name: &str) -> Type {
    match name {
        "_skippr_mutation" | "_skippr_order_token" => Type::Primitive(PrimitiveType::String),
        "_skippr_tie_seq" | "_skippr_tie_row" => Type::Primitive(PrimitiveType::Long),
        "_skippr_tie_ordinal" => Type::Primitive(PrimitiveType::Int),
        other => unreachable!("skippr CDC column {other}"),
    }
}

fn append_cdc_encoded_fields(
    namespace: &str,
    fields: &mut Vec<Arc<NestedField>>,
    seen_field_ids: &mut HashMap<i32, ()>,
) {
    for name in SKIPPR_CDC_COLUMN_NAMES {
        let ty = skippr_cdc_column_type(name);
        if fields.iter().any(|field| field.name == *name) {
            continue;
        }
        let field_id = unique_iceberg_field_id(namespace, &[name.to_string()], seen_field_ids);
        seen_field_ids.insert(field_id, ());
        fields.push(Arc::new(NestedField::new(field_id, *name, ty, false)));
    }
}

fn unique_iceberg_field_id(
    namespace: &str,
    path: &[String],
    seen_field_ids: &HashMap<i32, ()>,
) -> i32 {
    let mut candidate = crate::lineage::deterministic_field_id(namespace, path);
    if candidate != 0 && !seen_field_ids.contains_key(&candidate) {
        return candidate;
    }

    let mut attempt = 1u32;
    loop {
        let mut salted_path = path.to_vec();
        salted_path.push(format!("__field_id_dedupe_{}", attempt));
        candidate = crate::lineage::deterministic_field_id(namespace, &salted_path);
        if candidate != 0 && !seen_field_ids.contains_key(&candidate) {
            return candidate;
        }
        attempt += 1;
    }
}

fn field_to_nested_field(
    namespace: &str,
    metadata: &OutputMetadata,
    mut path: Vec<String>,
    seen_field_ids: &mut HashMap<i32, ()>,
) -> Result<NestedField, io::Error> {
    path.push(metadata.out_field_name().to_string());
    let field_id = if metadata.field_id() != 0 && !seen_field_ids.contains_key(&metadata.field_id())
    {
        metadata.field_id()
    } else {
        unique_iceberg_field_id(namespace, &path, seen_field_ids)
    };
    seen_field_ids.insert(field_id, ());
    let field_type = match metadata.determined_type() {
        SkipprDataType::Record => {
            let mut children = Vec::new();
            for (_, child) in metadata.child_fields() {
                children.push(Arc::new(field_to_nested_field(
                    namespace,
                    child,
                    path.clone(),
                    seen_field_ids,
                )?));
            }
            Type::Struct(iceberg::spec::StructType::new(children))
        }
        SkipprDataType::Array => {
            let mut element_path = path.clone();
            element_path.push("element".to_string());
            let element_type = if metadata.determined_type_values() == Some(&SkipprDataType::Record)
            {
                let (_, child) = metadata
                    .child_fields()
                    .find(|(name, _)| name.as_str() == "0")
                    .ok_or_else(|| {
                        io::Error::other(
                            "published dest schema is missing array element record metadata",
                        )
                    })?;
                *field_to_nested_field(namespace, child, path.clone(), seen_field_ids)?.field_type
            } else {
                primitive_type_for_skippr(metadata.determined_type_values().ok_or_else(|| {
                    io::Error::other("published dest schema is missing array element type")
                })?)?
            };
            let element_field_id =
                unique_iceberg_field_id(namespace, &element_path, seen_field_ids);
            seen_field_ids.insert(element_field_id, ());
            Type::List(ListType::new(Arc::new(NestedField::list_element(
                element_field_id,
                element_type,
                true,
            ))))
        }
        SkipprDataType::Map => {
            let mut key_path = path.clone();
            key_path.push("key".to_string());
            let mut value_path = path.clone();
            value_path.push("value".to_string());
            let key_field_id = unique_iceberg_field_id(namespace, &key_path, seen_field_ids);
            seen_field_ids.insert(key_field_id, ());
            let value_field_id = unique_iceberg_field_id(namespace, &value_path, seen_field_ids);
            seen_field_ids.insert(value_field_id, ());
            Type::Map(MapType::new(
                Arc::new(NestedField::map_key_element(
                    key_field_id,
                    Type::Primitive(PrimitiveType::String),
                )),
                Arc::new(NestedField::map_value_element(
                    value_field_id,
                    primitive_type_for_skippr(metadata.determined_type_values().ok_or_else(
                        || io::Error::other("published dest schema is missing map value type"),
                    )?)?,
                    true,
                )),
            ))
        }
        typ => primitive_type_for_skippr(typ)?,
    };
    Ok(NestedField::new(
        field_id,
        metadata.out_field_name(),
        field_type,
        !metadata.nullable(),
    ))
}

fn iceberg_date_field_names(metadata: &OutputMetadata) -> HashSet<String> {
    let mut names = HashSet::new();
    collect_iceberg_date_field_names(metadata, &mut names);
    names
}

fn collect_iceberg_date_field_names(metadata: &OutputMetadata, names: &mut HashSet<String>) {
    for (_, child) in metadata.child_fields() {
        if *child.determined_type() == SkipprDataType::Date {
            names.insert(child.out_field_name().to_string());
        }
        collect_iceberg_date_field_names(child, names);
    }
}

fn primitive_type_for_skippr(value: &SkipprDataType) -> io::Result<Type> {
    skippr_runtime_sdk::discover::iceberg_schema::iceberg_primitive(value)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ObjectLocation {
    S3 { bucket: String, key: String },
    File { path: PathBuf },
}

impl ObjectLocation {
    fn parts(&self) -> (String, String) {
        match self {
            Self::S3 { bucket, key } => (bucket.clone(), key.clone()),
            Self::File { path } => (String::new(), path.to_string_lossy().into_owned()),
        }
    }

    fn iceberg_uri(&self) -> String {
        match self {
            Self::S3 { bucket, key } => to_iceberg_s3_uri(&format!("s3://{}/{key}", bucket)),
            Self::File { path } => format!("file://{}", path.display()),
        }
    }

    fn join(&self, relative: &str) -> Self {
        let relative = relative.trim_start_matches('/');
        match self {
            Self::S3 { bucket, key } => Self::S3 {
                bucket: bucket.clone(),
                key: format!("{}/{relative}", key.trim_end_matches('/')),
            },
            Self::File { path } => Self::File {
                path: path.join(relative),
            },
        }
    }
}

fn parse_object_location(uri: &str) -> Result<ObjectLocation, io::Error> {
    let uri = uri.trim();
    if let Some(rest) = uri.strip_prefix("file://") {
        let path = PathBuf::from(rest);
        if !path.is_absolute() {
            return Err(io::Error::other(format!(
                "file:// Iceberg location must be absolute, got '{uri}'"
            )));
        }
        return Ok(ObjectLocation::File { path });
    }
    if uri.starts_with('/') {
        return Ok(ObjectLocation::File {
            path: PathBuf::from(uri),
        });
    }
    let (bucket, key) = parse_s3_uri(uri)?;
    Ok(ObjectLocation::S3 { bucket, key })
}

fn parse_s3_uri(uri: &str) -> Result<(String, String), io::Error> {
    let without_scheme = uri
        .strip_prefix("s3://")
        .or_else(|| uri.strip_prefix("s3a://"))
        .ok_or_else(|| io::Error::other(format!("expected s3:// or s3a:// URI, got '{}'", uri)))?;
    let (bucket, key) = without_scheme
        .split_once('/')
        .ok_or_else(|| io::Error::other(format!("expected s3://bucket/key URI, got '{}'", uri)))?;
    Ok((bucket.to_string(), key.to_string()))
}

fn is_table_already_present(err: &iceberg::Error) -> bool {
    matches!(
        err.kind(),
        iceberg::ErrorKind::TableAlreadyExists | iceberg::ErrorKind::CatalogCommitConflicts
    ) || glue_already_exists(err)
}

fn is_namespace_already_present(err: &iceberg::Error) -> bool {
    err.kind() == iceberg::ErrorKind::NamespaceAlreadyExists || glue_already_exists(err)
}

fn glue_already_exists(err: &iceberg::Error) -> bool {
    err.kind() == iceberg::ErrorKind::Unexpected
        && err.to_string().contains("AlreadyExistsException")
}

#[cfg(test)]
mod grouped_tests;
#[cfg(test)]
mod maintenance_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use iceberg::memory::{MemoryCatalogBuilder, MEMORY_CATALOG_WAREHOUSE};
    use iceberg::spec::{DataFileBuilder, DataFileFormat, Struct};
    use iceberg::CatalogBuilder;
    use serde_json::json;
    use skippr_runtime_sdk::plugins::cdc::EffectiveGuarantee;
    use skippr_runtime_sdk::protocol::RuntimeOutputLayout;
    use skippr_runtime_sdk::wal_slice_ref::WalSliceRef;

    fn output_metadata(value: serde_json::Value) -> OutputMetadata {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn native_parquet_identity_keeps_a_present_stem() {
        assert_eq!(
            native_parquet_identity(Some("apply-1"), b"payload"),
            "apply-1"
        );
        assert_eq!(
            native_parquet_identity(Some("  apply-1  "), b"other"),
            "apply-1"
        );
    }

    #[test]
    fn native_parquet_identity_hashes_bytes_when_the_stem_is_missing() {
        let hashed = hex::encode(md5::compute(b"payload").0);
        assert_eq!(native_parquet_identity(None, b"payload"), hashed);
        assert_eq!(native_parquet_identity(Some(""), b"payload"), hashed);
        assert_eq!(native_parquet_identity(Some("   "), b"payload"), hashed);
        assert_ne!(
            native_parquet_identity(None, b"payload"),
            native_parquet_identity(None, b"other")
        );
        assert_eq!(
            native_parquet_identity(None, b"payload"),
            native_parquet_identity(None, b"payload")
        );
    }

    #[test]
    fn object_location_parses_file_and_s3_and_joins() {
        let file = parse_object_location("file:///tmp/warehouse/events").unwrap();
        assert_eq!(file.iceberg_uri(), "file:///tmp/warehouse/events");
        let nested = file.join("data/roll.parquet");
        let (bucket, key) = nested.parts();
        assert!(bucket.is_empty());
        assert_eq!(key, "/tmp/warehouse/events/data/roll.parquet");
        assert_eq!(
            nested.iceberg_uri(),
            "file:///tmp/warehouse/events/data/roll.parquet"
        );

        let s3 = parse_object_location("s3://lake/prefix/events").unwrap();
        let (bucket, key) = s3.parts();
        assert_eq!(bucket, "lake");
        assert_eq!(key, "prefix/events");
        let joined = s3.join("metadata/skippr-idempotency/key.json");
        let (bucket, key) = joined.parts();
        assert_eq!(bucket, "lake");
        assert_eq!(key, "prefix/events/metadata/skippr-idempotency/key.json");
        assert_eq!(
            joined.iceberg_uri(),
            "s3a://lake/prefix/events/metadata/skippr-idempotency/key.json"
        );
    }

    #[test]
    fn equal_or_older_schema_state_install_is_a_noop() {
        let metadata = output_metadata(json!({
            "out_field_name": "",
            "determined_type": "record",
            "determined_type_values": "",
            "fields": {}
        }));
        let initial = BTreeMap::from([("events".to_string(), metadata.clone())]);
        let replacement = BTreeMap::from([("users".to_string(), metadata)]);
        let mut state = InstalledDestSchema::default();

        state.install_state(0, &initial);
        state.install_state(0, &replacement);
        assert_eq!(state.version(), 0);
        assert!(state.get("events").is_ok());
        assert!(state.get("users").is_err());

        state.install_state(2, &replacement);
        state.install_state(1, &initial);
        assert_eq!(state.version(), 2);
        assert!(state.get("users").is_ok());
        assert!(state.get("events").is_err());
    }

    #[test]
    fn merge_schema_remaps_appended_field_ids_against_nested_current_ids() {
        let current = Schema::builder()
            .with_schema_id(0)
            .with_fields(vec![Arc::new(NestedField::new(
                10,
                "detail",
                Type::Struct(iceberg::spec::StructType::new(vec![Arc::new(
                    NestedField::new(20, "inner", Type::Primitive(PrimitiveType::String), false),
                )])),
                false,
            ))])
            .build()
            .unwrap();
        let desired = Schema::builder()
            .with_schema_id(0)
            .with_fields(vec![Arc::new(NestedField::new(
                20,
                "new_top_level",
                Type::Primitive(PrimitiveType::Long),
                false,
            ))])
            .build()
            .unwrap();

        let merged = merge_iceberg_schema_missing_fields("cube_events", &current, &desired, 1)
            .expect("schema merge should remap colliding field ids")
            .expect("new_top_level is missing");
        let appended = merged.field_by_name("new_top_level").unwrap();

        assert_ne!(appended.id, 20);
        let mut seen = HashMap::new();
        for field in merged.as_struct().fields() {
            collect_iceberg_field_ids(field, &mut seen);
        }
        assert_eq!(seen.len(), 3);
        assert_eq!(
            merged.schema_id(),
            1,
            "evolved Iceberg schemas must not reuse schema id 0"
        );
    }

    #[test]
    fn merge_schema_adds_nested_struct_child() {
        let current = Schema::builder()
            .with_schema_id(0)
            .with_fields(vec![Arc::new(NestedField::new(
                10,
                "detail",
                Type::Struct(StructType::new(vec![Arc::new(NestedField::new(
                    11,
                    "inner",
                    Type::Primitive(PrimitiveType::String),
                    false,
                ))])),
                false,
            ))])
            .build()
            .unwrap();
        let desired = Schema::builder()
            .with_schema_id(0)
            .with_fields(vec![Arc::new(NestedField::new(
                10,
                "detail",
                Type::Struct(StructType::new(vec![
                    Arc::new(NestedField::new(
                        11,
                        "inner",
                        Type::Primitive(PrimitiveType::String),
                        false,
                    )),
                    Arc::new(NestedField::new(
                        12,
                        "region",
                        Type::Primitive(PrimitiveType::String),
                        false,
                    )),
                ])),
                false,
            ))])
            .build()
            .unwrap();
        let merged = merge_iceberg_schema_missing_fields("orders", &current, &desired, 1)
            .unwrap()
            .expect("region is missing");
        assert_eq!(
            merge_iceberg_schema_missing_fields("orders", &merged, &desired, 2).unwrap(),
            None
        );
        let detail = merged.field_by_name("detail").unwrap();
        match detail.field_type.as_ref() {
            Type::Struct(st) => {
                assert!(st.field_by_name("inner").is_some());
                assert!(st.field_by_name("region").is_some());
            }
            other => panic!("expected struct, got {other}"),
        }
    }

    #[test]
    fn schema_merge_rejects_primitive_type_mismatch() {
        let current = Schema::builder()
            .with_schema_id(0)
            .with_fields(vec![Arc::new(NestedField::new(
                1,
                "event_day",
                Type::Primitive(PrimitiveType::String),
                false,
            ))])
            .build()
            .unwrap();
        let desired = Schema::builder()
            .with_schema_id(0)
            .with_fields(vec![Arc::new(NestedField::new(
                1,
                "event_day",
                Type::Primitive(PrimitiveType::Date),
                false,
            ))])
            .build()
            .unwrap();
        let err = merge_iceberg_schema_missing_fields("orders", &current, &desired, 1).unwrap_err();
        assert!(
            err.to_string().contains("does not match published"),
            "{err}"
        );
    }

    #[test]
    fn batch_column_absent_from_dest_fails_closed() {
        let dest = Schema::builder()
            .with_schema_id(0)
            .with_fields(vec![Arc::new(NestedField::new(
                1,
                "id",
                Type::Primitive(PrimitiveType::Long),
                false,
            ))])
            .build()
            .unwrap();
        let arrow = ArrowSchema::new(vec![
            arrow::datatypes::Field::new("id", arrow::datatypes::DataType::Int64, true),
            arrow::datatypes::Field::new("extra", arrow::datatypes::DataType::Utf8, true),
        ]);
        let err = assert_batch_columns_are_in_dest(&arrow, &dest).unwrap_err();
        assert!(
            err.to_string().contains("extra"),
            "error should name the extra column: {err}"
        );
    }

    #[test]
    fn iceberg_publish_primitive_fails_closed_on_unknown() {
        let err = primitive_type_for_skippr(&SkipprDataType::Unknown).unwrap_err();
        assert!(err.to_string().contains("no primitive"), "{err}");
        let err = primitive_type_for_skippr(&SkipprDataType::Null).unwrap_err();
        assert!(err.to_string().contains("no primitive"), "{err}");
        assert!(primitive_type_for_skippr(&SkipprDataType::Uuid).is_ok());
        assert!(primitive_type_for_skippr(&SkipprDataType::Binary).is_ok());
    }

    #[test]
    fn batch_empty_struct_marker_is_not_required_on_dest() {
        let dest = Schema::builder()
            .with_schema_id(0)
            .with_fields(vec![Arc::new(NestedField::new(
                1,
                "id",
                Type::Primitive(PrimitiveType::Long),
                false,
            ))])
            .build()
            .unwrap();
        let arrow = ArrowSchema::new(vec![
            arrow::datatypes::Field::new("id", arrow::datatypes::DataType::Int64, true),
            arrow::datatypes::Field::new(
                skippr_runtime_sdk::converters::skippr_arrow::EMPTY_STRUCT_MARKER_FIELD,
                arrow::datatypes::DataType::Boolean,
                true,
            ),
        ]);
        assert_batch_columns_are_in_dest(&arrow, &dest).unwrap();
    }

    #[test]
    fn iceberg_schema_from_output_metadata_keeps_schema_id_zero_on_create() {
        let metadata = output_metadata(json!({
            "out_field_name": "",
            "determined_type": "record",
            "determined_type_values": "",
            "fields": {
                "id": {
                    "out_field_name": "id",
                    "determined_type": "long",
                    "determined_type_values": "",
                    "field_id": 10,
                    "schema_id": 1,
                    "lineage_id": "orders:id",
                    "nullable": false,
                    "default_value": null,
                    "fields": {}
                }
            }
        }));
        let schema = iceberg_schema_from_output_metadata("orders", &metadata, true).unwrap();
        assert_eq!(schema.schema_id(), 0);
        assert!(schema.field_by_name("_skippr_mutation").is_some());
    }

    #[test]
    fn append_identity_date_columns_adds_year_month_day_ints() {
        let metadata = output_metadata(json!({
            "out_field_name": "",
            "determined_type": "record",
            "determined_type_values": "",
            "fields": {
                "event_ts": {
                    "out_field_name": "event_ts",
                    "determined_type": "timestamp",
                    "determined_type_values": "",
                    "field_id": 11,
                    "schema_id": 1,
                    "lineage_id": "orders:event_ts",
                    "nullable": false,
                    "default_value": null,
                    "fields": {}
                }
            }
        }));
        let schema = iceberg_schema_from_output_metadata("orders", &metadata, true).unwrap();
        let layout = skippr_runtime_sdk::protocol::RuntimeOutputLayout {
            time_partition_granularity: Some("day".into()),
            batch_time_fields: vec!["event_ts".into()],
            identity_date_columns: true,
            ..skippr_runtime_sdk::protocol::RuntimeOutputLayout::default()
        };
        let with_cols = append_identity_date_columns("orders", schema.clone(), &layout).unwrap();
        assert!(with_cols.field_by_name("year").is_some());
        assert!(with_cols.field_by_name("month").is_some());
        assert!(with_cols.field_by_name("day").is_some());
        assert!(with_cols.field_by_name("hour").is_none());
        let hidden = skippr_runtime_sdk::protocol::RuntimeOutputLayout {
            time_partition_granularity: Some("day".into()),
            batch_time_fields: vec!["event_ts".into()],
            ..skippr_runtime_sdk::protocol::RuntimeOutputLayout::default()
        };
        let unchanged = append_identity_date_columns("orders", schema, &hidden).unwrap();
        assert!(unchanged.field_by_name("year").is_none());
    }

    #[test]
    fn iceberg_schema_from_output_metadata_keeps_timestamp_from_dest() {
        let metadata = output_metadata(json!({
            "out_field_name": "",
            "determined_type": "record",
            "determined_type_values": "",
            "fields": {
                "event_time": {
                    "out_field_name": "event_time",
                    "determined_type": "timestamp",
                    "determined_type_values": "",
                    "field_id": 11,
                    "schema_id": 1,
                    "lineage_id": "orders:event_time",
                    "nullable": true,
                    "default_value": null,
                    "fields": {}
                }
            }
        }));
        let schema = iceberg_schema_from_output_metadata("orders", &metadata, true).unwrap();
        assert!(matches!(
            schema
                .field_by_name("event_time")
                .unwrap()
                .field_type
                .as_ref(),
            Type::Primitive(PrimitiveType::Timestamp)
        ));
    }

    #[test]
    fn iceberg_schema_preserves_required_field_id_and_scalar_type() {
        let metadata = output_metadata(json!({
            "out_field_name": "id",
            "determined_type": "long",
            "determined_type_values": "",
            "field_id": 10,
            "schema_id": 1,
            "lineage_id": "orders:id",
            "nullable": false,
            "default_value": null,
            "fields": {}
        }));

        let mut seen_field_ids = HashMap::new();
        let field =
            field_to_nested_field("orders", &metadata, Vec::new(), &mut seen_field_ids).unwrap();
        assert_eq!(field.id, 10);
        assert!(field.required);
        assert!(matches!(
            field.field_type.as_ref(),
            Type::Primitive(PrimitiveType::Long)
        ));
    }

    #[test]
    fn iceberg_schema_omits_cdc_columns_when_capability_forbids_them() {
        let metadata = output_metadata(json!({
            "out_field_name": "",
            "determined_type": "record",
            "determined_type_values": "",
            "fields": {
                "id": {
                    "out_field_name": "id",
                    "determined_type": "long",
                    "determined_type_values": "",
                    "field_id": 10,
                    "schema_id": 1,
                    "lineage_id": "orders:id",
                    "nullable": false,
                    "default_value": null,
                    "fields": {}
                }
            }
        }));
        assert!(
            !skippr_runtime_sdk::plugins::cdc::sink_capabilities::DUCKDB.can_manage_skippr_columns
        );
        assert!(
            skippr_runtime_sdk::plugins::cdc::sink_capabilities::SKIPPRLAKE
                .can_manage_skippr_columns
        );
        let omit = iceberg_schema_from_output_metadata(
            "orders",
            &metadata,
            skippr_runtime_sdk::plugins::cdc::sink_capabilities::DUCKDB.can_manage_skippr_columns,
        )
        .unwrap();
        assert!(omit.field_by_name("id").is_some());
        assert!(omit.field_by_name("_skippr_mutation").is_none());
        assert!(omit.field_by_name("_skippr_order_token").is_none());
        let keep = iceberg_schema_from_output_metadata(
            "orders",
            &metadata,
            skippr_runtime_sdk::plugins::cdc::sink_capabilities::SKIPPRLAKE
                .can_manage_skippr_columns,
        )
        .unwrap();
        assert!(keep.field_by_name("_skippr_mutation").is_some());
    }

    #[test]
    fn table_with_a_snapshot_must_not_replace_mismatched_spec() {
        let table = make_v2_table_from_fixture("TableMetadataV2Valid.json");
        assert!(
            table.metadata().current_snapshot().is_some(),
            "fixture table must have a snapshot"
        );
        assert!(
            !empty_table_may_replace_spec(&table),
            "a snapshot is SPEC_MISMATCH_RECREATE, not drop"
        );
        let empty = make_v2_minimal_table_for_tests();
        assert!(empty.metadata().current_snapshot().is_none());
        assert!(empty_table_may_replace_spec(&empty));
    }

    #[test]
    fn cdc_control_columns_are_optional() {
        let mut fields = Vec::new();
        let mut seen = HashMap::new();
        append_cdc_encoded_fields("events", &mut fields, &mut seen);
        assert_eq!(fields.len(), 5);
        for field in &fields {
            assert!(
                !field.required,
                "{} must be optional so append-mode parquet can omit CDC values",
                field.name
            );
        }
    }

    #[test]
    fn iceberg_schema_preserves_array_and_map_shapes() {
        let array_metadata = output_metadata(json!({
            "out_field_name": "tags",
            "determined_type": "array",
            "determined_type_values": "string",
            "field_id": 11,
            "schema_id": 1,
            "lineage_id": "orders:tags",
            "nullable": true,
            "default_value": null,
            "fields": {}
        }));
        let map_metadata = output_metadata(json!({
            "out_field_name": "attrs",
            "determined_type": "map",
            "determined_type_values": "string",
            "field_id": 12,
            "schema_id": 1,
            "lineage_id": "orders:attrs",
            "nullable": true,
            "default_value": null,
            "fields": {}
        }));

        let mut seen_field_ids = HashMap::new();
        let array_field =
            field_to_nested_field("orders", &array_metadata, Vec::new(), &mut seen_field_ids)
                .unwrap();
        let map_field =
            field_to_nested_field("orders", &map_metadata, Vec::new(), &mut seen_field_ids)
                .unwrap();

        assert!(matches!(array_field.field_type.as_ref(), Type::List(_)));
        assert!(matches!(map_field.field_type.as_ref(), Type::Map(_)));
    }

    #[test]
    fn iceberg_table_suffix_uses_last_namespace_segment_and_sanitizes() {
        assert_eq!(
            iceberg_table_suffix("postgres.type_matrix_orders"),
            "type_matrix_orders"
        );
        assert_eq!(iceberg_table_suffix("S3.Raw-Orders"), "raw_orders");
        assert_eq!(
            iceberg_table_suffix("dynamodb:skippr_dynamo_cdc"),
            "dynamodb_skippr_dynamo_cdc"
        );
        assert_eq!(iceberg_table_suffix("dynamodb:orders"), "dynamodb_orders");
        assert_eq!(iceberg_table_suffix("dynamodb:lines"), "dynamodb_lines");
        assert_ne!(
            iceberg_table_suffix("dynamodb:orders"),
            iceberg_table_suffix("dynamodb:lines")
        );
    }

    #[test]
    fn is_duplicate_iceberg_file_error_detects_wal_replay_commit_clash() {
        assert!(is_duplicate_iceberg_file_error(
            "DataInvalid => Cannot add files that are already referenced by table, files: s3a://bucket/x.parquet"
        ));
        assert!(!is_duplicate_iceberg_file_error("AccessDenied"));
    }

    #[test]
    fn snapshot_commit_file_ceiling_is_sixty_four() {
        assert_eq!(snapshot_commit::MAX_SNAPSHOT_COMMIT_FILES, 64);
    }

    #[test]
    fn snapshot_must_park_data_only_and_rejects_equality_deletes() {
        assert!(snapshot_must_park(true, false).unwrap());
        assert!(!snapshot_must_park(false, true).unwrap());
        assert!(!snapshot_must_park(false, false).unwrap());
        let err = snapshot_must_park(true, true).unwrap_err();
        assert!(err.to_string().contains("equality deletes"));
    }

    #[test]
    fn commit_files_partition_routes_data_only_to_fast_append_path() {
        let table = make_v2_minimal_table_for_tests();
        let data_file = DataFileBuilder::default()
            .content(DataContentType::Data)
            .file_path("s3://bucket/data.parquet".to_string())
            .file_format(DataFileFormat::Parquet)
            .file_size_in_bytes(100)
            .record_count(1)
            .partition_spec_id(table.metadata().default_partition_spec_id())
            .partition(Struct::empty())
            .build()
            .unwrap();
        let (data_files, delete_files) = partition_commit_files(vec![data_file]);
        assert_eq!(data_files.len(), 1);
        assert!(delete_files.is_empty());
    }

    #[test]
    fn commit_files_partition_routes_mixed_files_to_equality_delta_path() {
        let table = make_v2_minimal_table_for_tests();
        let data_file = DataFileBuilder::default()
            .content(DataContentType::Data)
            .file_path("s3://bucket/data.parquet".to_string())
            .file_format(DataFileFormat::Parquet)
            .file_size_in_bytes(100)
            .record_count(1)
            .partition_spec_id(table.metadata().default_partition_spec_id())
            .partition(Struct::empty())
            .build()
            .unwrap();
        let delete_file = DataFileBuilder::default()
            .content(DataContentType::EqualityDeletes)
            .file_path("s3://bucket/delete.parquet".to_string())
            .file_format(DataFileFormat::Parquet)
            .file_size_in_bytes(50)
            .record_count(1)
            .partition_spec_id(table.metadata().default_partition_spec_id())
            .partition(Struct::empty())
            .equality_ids(Some(vec![1]))
            .build()
            .unwrap();
        let (data_files, delete_files) =
            partition_commit_files(vec![data_file.clone(), delete_file.clone()]);
        assert_eq!(data_files, vec![data_file]);
        assert_eq!(delete_files, vec![delete_file]);
    }

    #[test]
    fn project_batch_columns_keeps_only_equality_keys() {
        let batch = RecordBatch::try_from_iter(vec![
            (
                "id",
                Arc::new(arrow::array::Int32Array::from(vec![2])) as ArrayRef,
            ),
            (
                "_skippr_mutation",
                Arc::new(StringArray::from(vec!["delete"])) as ArrayRef,
            ),
            (
                "_skippr_order_token",
                Arc::new(StringArray::from(vec!["00000001"])) as ArrayRef,
            ),
        ])
        .unwrap();

        let projected = project_batch_columns(&batch, &[String::from("id")]).unwrap();

        assert_eq!(projected.num_columns(), 1);
        assert_eq!(projected.schema().field(0).name(), "id");
        assert_eq!(projected.num_rows(), 1);
    }

    #[test]
    fn apply_iceberg_field_ids_reorders_columns_to_schema() {
        let iceberg_schema = Schema::builder()
            .with_schema_id(1)
            .with_fields(vec![
                NestedField::required(3, "amount", Type::Primitive(PrimitiveType::Long)).into(),
                NestedField::required(1, "id", Type::Primitive(PrimitiveType::Long)).into(),
            ])
            .build()
            .unwrap();
        let batch = RecordBatch::try_from_iter(vec![
            ("id", Arc::new(Int64Array::from(vec![1i64])) as ArrayRef),
            (
                "amount",
                Arc::new(Int64Array::from(vec![10i64])) as ArrayRef,
            ),
        ])
        .unwrap();
        let aligned = apply_iceberg_field_ids(batch, &iceberg_schema).unwrap();
        assert_eq!(aligned.schema().field(0).name(), "amount");
        assert_eq!(aligned.schema().field(1).name(), "id");
        assert_eq!(
            aligned
                .schema()
                .field(0)
                .metadata()
                .get(PARQUET_FIELD_ID_META_KEY),
            Some(&"3".to_string())
        );
        let amount = aligned
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        let id = aligned
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(amount.value(0), 10);
        assert_eq!(id.value(0), 1);
    }

    #[test]
    fn apply_iceberg_field_ids_drops_unmanaged_skippr_cdc_columns() {
        let iceberg_schema = Schema::builder()
            .with_schema_id(1)
            .with_fields(vec![
                NestedField::required(1, "id", Type::Primitive(PrimitiveType::Long)).into(),
                NestedField::optional(2, "name", Type::Primitive(PrimitiveType::String)).into(),
            ])
            .build()
            .unwrap();
        let batch = RecordBatch::try_from_iter(vec![
            ("id", Arc::new(Int64Array::from(vec![1i64])) as ArrayRef),
            (
                "name",
                Arc::new(StringArray::from(vec!["alpha"])) as ArrayRef,
            ),
            (
                "_skippr_mutation",
                Arc::new(StringArray::from(vec!["insert"])) as ArrayRef,
            ),
            (
                "_skippr_order_token",
                Arc::new(StringArray::from(vec!["ab"])) as ArrayRef,
            ),
        ])
        .unwrap();
        let aligned = apply_iceberg_field_ids(batch, &iceberg_schema).unwrap();
        assert_eq!(aligned.num_columns(), 2);
        assert_eq!(aligned.schema().field(0).name(), "id");
        assert_eq!(aligned.schema().field(1).name(), "name");
        assert!(aligned
            .schema()
            .column_with_name("_skippr_mutation")
            .is_none());
        assert!(aligned
            .schema()
            .column_with_name("_skippr_order_token")
            .is_none());
    }

    #[test]
    fn apply_iceberg_field_ids_still_fail_closed_on_unknown_user_columns() {
        let iceberg_schema = Schema::builder()
            .with_schema_id(1)
            .with_fields(vec![NestedField::required(
                1,
                "id",
                Type::Primitive(PrimitiveType::Long),
            )
            .into()])
            .build()
            .unwrap();
        let batch = RecordBatch::try_from_iter(vec![
            ("id", Arc::new(Int64Array::from(vec![1i64])) as ArrayRef),
            (
                "extra_user_col",
                Arc::new(StringArray::from(vec!["x"])) as ArrayRef,
            ),
        ])
        .unwrap();
        let err = apply_iceberg_field_ids(batch, &iceberg_schema)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("extra_user_col") && err.contains("schema must be evolved"),
            "{err}"
        );
    }

    #[test]
    fn apply_iceberg_field_ids_annotates_delete_key_schema() {
        let iceberg_schema = Schema::builder()
            .with_schema_id(1)
            .with_fields(vec![
                NestedField::required(7, "id", Type::Primitive(PrimitiveType::Int)).into(),
                NestedField::optional(8, "name", Type::Primitive(PrimitiveType::String)).into(),
            ])
            .build()
            .unwrap();
        let batch = RecordBatch::try_from_iter(vec![
            (
                "id",
                Arc::new(arrow::array::Int32Array::from(vec![2])) as ArrayRef,
            ),
            (
                "_skippr_mutation",
                Arc::new(StringArray::from(vec!["delete"])) as ArrayRef,
            ),
        ])
        .unwrap();
        let projected = project_batch_columns(&batch, &[String::from("id")]).unwrap();

        let annotated = apply_iceberg_field_ids(projected, &iceberg_schema).unwrap();

        assert_eq!(
            annotated
                .schema()
                .field(0)
                .metadata()
                .get(PARQUET_FIELD_ID_META_KEY),
            Some(&"7".to_string())
        );
    }

    #[test]
    fn project_batch_columns_rejects_nested_equality_key() {
        let batch = RecordBatch::try_from_iter(vec![(
            "id",
            Arc::new(arrow::array::Int32Array::from(vec![2])) as ArrayRef,
        )])
        .unwrap();

        let err = project_batch_columns(&batch, &[String::from("customer.id")]).unwrap_err();
        assert!(err.to_string().contains("nested/dotted"));
    }

    #[test]
    fn merge_by_key_duplicate_batch_keys_fail_before_write() {
        let batch = RecordBatch::try_from_iter(vec![(
            "id",
            Arc::new(arrow::array::Int32Array::from(vec![2, 2])) as ArrayRef,
        )])
        .unwrap();

        let err = validate_no_duplicate_batch_keys(&batch, &[String::from("id")]).unwrap_err();
        assert!(err.to_string().contains("duplicate key"));
    }

    #[test]
    fn structured_business_key_encoding_avoids_delimiter_collision() {
        let a = skippr_cdc::encode_business_key(&[(b"a", b"1|b=2")]);
        let b = skippr_cdc::encode_business_key(&[(b"a=1|b", b"2")]);
        assert_ne!(a, b);
    }

    #[test]
    fn cdc_order_token_comparison_requires_fixed_width_hex() {
        assert!(!skippr_cdc::incoming_replaces_fixed_width("0002", "0001").unwrap());
        assert!(skippr_cdc::incoming_replaces_fixed_width("0001", "0002").unwrap());
        assert!(skippr_cdc::incoming_replaces_fixed_width("02", "0001").is_err());
        assert!(validate_cdc_order_token("not_hex").is_err());
    }

    #[test]
    fn cdc_order_token_empty_is_not_fixed_width_hex() {
        let err = validate_cdc_order_token("").unwrap_err();
        assert!(
            err.to_string()
                .contains("CDC order token '' is not fixed-width hex"),
            "{err}"
        );
        let empty_state = final_state_cdc_batches(
            &exact_cdc_contract(),
            &[cdc_batch(vec![1], vec!["snapshot"], vec![""])],
            |_| None,
        )
        .err()
        .expect("empty CDC order token must fail-close");
        assert!(
            empty_state
                .to_string()
                .contains("CDC order token '' is not fixed-width hex"),
            "{empty_state}"
        );
    }

    #[test]
    fn cdc_order_token_width_mismatch_is_rejected() {
        let eight = "00000000";
        let thirty_two = "00000000000000000000000000000001";
        let err = skippr_cdc::incoming_replaces_fixed_width(eight, thirty_two).unwrap_err();
        assert!(
            err.to_string().contains("CDC order token width changed"),
            "{err}"
        );
        let mixed = final_state_cdc_batches(
            &exact_cdc_contract(),
            &[cdc_batch(
                vec![1, 1],
                vec!["snapshot", "update"],
                vec![eight, thirty_two],
            )],
            |_| None,
        )
        .err()
        .expect("CDC order token width mismatch must fail-close");
        assert!(
            mixed.to_string().contains("CDC order token width changed"),
            "{mixed}"
        );
    }

    #[test]
    fn vacuum_does_not_delete_a_live_shard_or_a_young_staged_object() {
        assert!(!cdc_staged_object_may_delete(
            "00.json",
            CDC_STATE_STAGE_GRACE_MS * 2,
            CDC_STATE_STAGE_GRACE_MS
        ));
        assert!(!cdc_staged_object_may_delete(
            "00.123.json",
            CDC_STATE_STAGE_GRACE_MS - 1,
            CDC_STATE_STAGE_GRACE_MS
        ));
        assert!(cdc_staged_object_may_delete(
            "00.123.json",
            CDC_STATE_STAGE_GRACE_MS,
            CDC_STATE_STAGE_GRACE_MS
        ));
    }

    #[test]
    fn stale_etag_reload_reruns_beats_tombstone_then_older_upsert() {
        let tomb = StoredWinnerFile {
            order: "0a".into(),
            seq: 1,
            ordinal: 0,
            row: 0,
        };
        let older = StoredWinnerFile {
            order: "02".into(),
            seq: 2,
            ordinal: 0,
            row: 0,
        };
        let key = "k".to_string();
        let mut first = BTreeMap::new();
        apply_cdc_state_delta(&mut first, &[(&key, &tomb)]).unwrap();
        apply_cdc_state_delta(&mut first, &[(&key, &older)]).unwrap();
        assert_eq!(first.get("k").unwrap().order, "0a");
        let mut second = BTreeMap::new();
        apply_cdc_state_delta(&mut second, &[(&key, &older)]).unwrap();
        apply_cdc_state_delta(&mut second, &[(&key, &tomb)]).unwrap();
        assert_eq!(second.get("k").unwrap().order, "0a");
    }

    #[test]
    fn persist_cdc_state_delta_reloads_when_etag_is_stale() {
        let prod = include_str!("lib.rs");
        let persist = prod
            .split("async fn persist_cdc_state_delta")
            .nth(1)
            .expect("persist_cdc_state_delta");
        let persist = persist.split("async fn promote_cdc_state").next().unwrap();
        assert!(persist.contains("apply_cdc_state_delta"));
        assert!(persist.contains("live_etag != loaded.etag"));
        assert!(persist.contains("for attempt in 1..=3"));
    }

    #[test]
    fn crash_after_stage_before_catalog_leaves_staged_objects_unreadable() {
        let prod = include_str!("lib.rs");
        let stage = prod
            .find("persist_cdc_state_delta(&namespace")
            .expect("stage CDC state");
        let commit = prod
            .find("commit_append_with_retries(catalog.as_ref()")
            .expect("catalog append");
        let promote = prod
            .find("promote_cdc_state(&namespace")
            .expect("promote after catalog");
        assert!(
            stage < commit && commit < promote,
            "stage, then catalog, then promote"
        );
    }

    #[test]
    fn cdc_snapshot_zeros_then_stream_token_keeps_the_stream_row() {
        let snapshot = "00000000000000000000000000000000";
        let stream = "00000000000000000000000000000001";
        let state = final_state_cdc_batches(
            &exact_cdc_contract(),
            &[cdc_batch(
                vec![1, 1],
                vec!["snapshot", "update"],
                vec![snapshot, stream],
            )],
            |_| None,
        )
        .unwrap();
        assert_eq!(ids(&state.upserts), vec![1]);
        assert_eq!(rows(&state.upserts), 1);
        let token = state.upserts[0]
            .column_by_name("_skippr_order_token")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap()
            .value(0);
        assert_eq!(token, stream);
    }

    #[test]
    fn cdc_state_load_only_treats_not_found_as_empty() {
        assert!(is_s3_not_found_code(Some("NoSuchKey")));
        assert!(is_s3_not_found_code(Some("NotFound")));
        assert!(is_s3_not_found_error_text("service error NoSuchKey"));
        assert!(is_s3_not_found_error_text("status code: 404"));
        assert!(!is_s3_not_found_code(Some("AccessDenied")));
        assert!(!is_s3_not_found_error_text("AccessDenied"));
    }

    fn grouped_manifest(id: &str) -> ObjectWriteManifest {
        ObjectWriteManifest {
            compaction_id: format!("compaction-{id}"),
            idempotency_key: format!("apply-{id}"),
            schema_fingerprint: "schema-v7".to_string(),
            wal_refs_fingerprint: "legacy-wal-fingerprint".to_string(),
            wal_ref_count: 2,
            identity_version: Some(2),
            wal_refs_fingerprint_v2: Some("canonical-wal-fingerprint".to_string()),
            has_cdc_metadata: true,
            wal_slices: [
                WalSliceRef::try_from_parts("seg-a", 0).unwrap(),
                WalSliceRef::try_from_parts("seg-b", 0).unwrap(),
            ]
            .into_iter()
            .collect(),
        }
    }

    fn cdc_key(id: i32) -> String {
        hex::encode(skippr_cdc::encode_business_key(&[(
            b"id",
            id.to_string().as_bytes(),
        )]))
    }

    fn winner_file(order: &str) -> StoredWinnerFile {
        StoredWinnerFile {
            order: order.to_string(),
            seq: 0,
            ordinal: 0,
            row: 0,
        }
    }

    fn exact_cdc_contract() -> skippr_runtime_sdk::plugins::cdc::NamespaceContract {
        skippr_runtime_sdk::plugins::cdc::NamespaceContract {
            namespace: "orders".to_string(),
            business_key_columns: vec!["id".to_string()],
            effective_guarantee: EffectiveGuarantee::ExactOnceFinalState,
            order_token_semantics: Default::default(),
            null_key_policy: Default::default(),
            requires_skippr_system_columns: true,
        }
    }

    fn cdc_batch(ids: Vec<i32>, mutations: Vec<&str>, tokens: Vec<&str>) -> RecordBatch {
        RecordBatch::try_from_iter(vec![
            (
                "id",
                Arc::new(arrow::array::Int32Array::from(ids)) as ArrayRef,
            ),
            (
                "value",
                Arc::new(StringArray::from_iter_values(
                    ["a", "b", "c"].into_iter().take(mutations.len()),
                )) as ArrayRef,
            ),
            (
                "_skippr_mutation",
                Arc::new(StringArray::from(mutations)) as ArrayRef,
            ),
            (
                "_skippr_order_token",
                Arc::new(StringArray::from(tokens)) as ArrayRef,
            ),
        ])
        .unwrap()
    }

    fn rows(batches: &[RecordBatch]) -> usize {
        batches.iter().map(RecordBatch::num_rows).sum()
    }

    fn ids(batches: &[RecordBatch]) -> Vec<i32> {
        let mut ids: Vec<i32> = batches
            .iter()
            .flat_map(|batch| {
                batch
                    .column_by_name("id")
                    .unwrap()
                    .as_any()
                    .downcast_ref::<arrow::array::Int32Array>()
                    .unwrap()
                    .values()
                    .to_vec()
            })
            .collect();
        ids.sort_unstable();
        ids
    }

    #[test]
    fn cdc_final_state_drops_stale_rows_and_splits_upserts_from_deletes() {
        let committed = HashMap::from([
            (cdc_key(2), winner_file("00000001")),
            (cdc_key(3), winner_file("00000005")),
        ]);
        let state = final_state_cdc_batches(
            &exact_cdc_contract(),
            &[cdc_batch(
                vec![1, 2, 3],
                vec!["insert", "delete", "update"],
                vec!["00000002", "00000003", "00000004"],
            )],
            |key| committed.get(key).cloned(),
        )
        .unwrap();

        assert_eq!(ids(&state.upserts), vec![1]);
        assert_eq!(ids(&state.deletes), vec![2]);
        assert_eq!(state.tokens.len(), 2);
        assert!(!state.tokens.contains_key(&cdc_key(3)));
        assert!(
            state.deletes[0].column_by_name("value").is_some(),
            "delete rows keep source columns so Iceberg can stamp the day partition without a sibling data file"
        );
    }

    #[test]
    fn cdc_update_of_a_committed_key_retires_the_committed_version() {
        let committed = HashMap::from([(cdc_key(1), winner_file("00000001"))]);
        let state = final_state_cdc_batches(
            &exact_cdc_contract(),
            &[cdc_batch(
                vec![1, 2],
                vec!["update", "insert"],
                vec!["00000002", "00000002"],
            )],
            |key| committed.get(key).cloned(),
        )
        .unwrap();

        assert_eq!(ids(&state.upserts), vec![1, 2]);
        assert_eq!(ids(&state.deletes), vec![1], "new key 2 needs no delete");
        assert_eq!(
            state.tokens.get(&cdc_key(1)).map(|w| w.order.as_str()),
            Some("00000002")
        );
    }

    #[test]
    fn cdc_envelope_keeps_only_the_latest_version_across_transport_chunks() {
        let state = final_state_cdc_batches(
            &exact_cdc_contract(),
            &[
                cdc_batch(vec![1], vec!["insert"], vec!["00000002"]),
                cdc_batch(vec![1], vec!["update"], vec!["00000004"]),
                cdc_batch(vec![1], vec!["delete"], vec!["00000003"]),
            ],
            |_| None,
        )
        .unwrap();

        assert_eq!(rows(&state.upserts), 1);
        let token = state.upserts[0]
            .column_by_name("_skippr_order_token")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap()
            .value(0)
            .to_string();
        assert_eq!(token, "00000004");
        assert!(state.deletes.is_empty());
        assert_eq!(
            state.tokens.get(&cdc_key(1)).map(|w| w.order.as_str()),
            Some("00000004")
        );
    }

    #[test]
    fn cdc_insert_then_delete_in_one_envelope_writes_no_data() {
        let state = final_state_cdc_batches(
            &exact_cdc_contract(),
            &[cdc_batch(
                vec![1, 1],
                vec!["insert", "delete"],
                vec!["00000002", "00000003"],
            )],
            |_| None,
        )
        .unwrap();

        assert!(state.upserts.is_empty());
        assert!(
            state.deletes.is_empty(),
            "a key that never reached Iceberg does not need an equality delete"
        );
    }

    #[test]
    fn grouped_file_rolling_is_deterministic_and_row_bounded() {
        let rows = ICEBERG_FILE_MAX_ROWS * 2 + 1;
        let batch = RecordBatch::try_from_iter(vec![(
            "id",
            Arc::new(arrow::array::Int32Array::from_iter_values(
                0..i32::try_from(rows).unwrap(),
            )) as ArrayRef,
        )])
        .unwrap();

        let rolls = roll_record_batches(vec![batch]);

        assert_eq!(rolls.len(), 3);
        assert_eq!(
            rolls
                .iter()
                .flat_map(|roll| roll.iter())
                .map(RecordBatch::num_rows)
                .sum::<usize>(),
            rows
        );
        assert!(rolls.iter().all(|roll| {
            roll.iter().map(RecordBatch::num_rows).sum::<usize>() <= ICEBERG_FILE_MAX_ROWS
        }));
    }

    #[test]
    fn grouped_file_names_are_stable_and_content_scoped() {
        assert_eq!(
            grouped_file_identity("apply-1", PendingFileContent::Data, 3),
            "apply-1-data-00000003"
        );
        assert_eq!(
            grouped_file_identity("apply-1", PendingFileContent::EqualityDeletes, 3),
            "apply-1-delete-00000003"
        );
        assert_eq!(
            grouped_pending_key("metadata/apply-1.skippr-manifest.json"),
            "metadata/apply-1.skippr-manifest.json.pending-v2.json"
        );
    }

    #[test]
    fn snapshot_abort_holds_table_lane() {
        let src = include_str!("lib.rs");
        let prod = src.split("mod tests").next().unwrap_or(src);
        assert!(prod.contains("let _abort_guard = lane.lock().await"));
        assert!(prod.contains("snapshot_abort(&namespace)"));
    }

    #[test]
    fn legacy_grouped_manifest_is_not_replayed() {
        let src = include_str!("lib.rs");
        let prod = src.split("mod tests").next().unwrap_or(src);
        assert!(prod.contains("legacy grouped compaction objects are not replayed"));
        assert!(!prod.contains("fn sync_grouped_legacy_chunks"));
    }

    #[test]
    fn leftover_monolithic_cdc_state_is_not_replayed() {
        let src = include_str!("lib.rs");
        let prod = src.split("mod tests").next().unwrap_or(src);
        assert!(prod.contains("legacy skippr-cdc-state.json is not replayed"));
        assert!(!prod.contains("fn load_cdc_state("));
        assert!(!prod.contains("fn persist_cdc_state("));
        assert!(!prod.contains("legacy_state"));
        assert!(
            !prod.contains("async fn sync_with_context_result"),
            "grouped Iceberg writes use DataSink::sync_grouped via the trait default"
        );
    }

    #[test]
    fn legacy_grouped_file_names_remain_the_fail_closed_probe() {
        assert_eq!(
            legacy_grouped_object_keys("/warehouse/orders/", "apply-1"),
            vec![
                "warehouse/orders/data/apply-1.parquet",
                "warehouse/orders/delete/apply-1.parquet",
                "warehouse/orders/data/apply-1-chunk-00000000.parquet",
                "warehouse/orders/delete/apply-1-chunk-00000000.parquet",
            ]
        );
    }

    #[test]
    fn sent_pending_schema_version_is_not_an_apply_gate() {
        let pending = IcebergGroupedPending {
            version: ICEBERG_GROUPED_PENDING_VERSION,
            manifest: grouped_manifest("7"),
            namespace: "orders".to_string(),
            schema_version: 99,
            transport_chunk_count: 1,
            rows: 1,
            files: Vec::new(),
            state_delta: BTreeMap::new(),
        };
        validate_grouped_pending(&pending, "orders", &grouped_manifest("7"), "7").unwrap();
    }

    #[test]
    fn grouped_pending_round_trip_preserves_crash_recovery_delta() {
        let pending = IcebergGroupedPending {
            version: ICEBERG_GROUPED_PENDING_VERSION,
            manifest: grouped_manifest("7"),
            namespace: "orders".to_string(),
            schema_version: 7,
            transport_chunk_count: 3,
            rows: 2,
            files: vec![
                PendingIcebergFile {
                    content: PendingFileContent::Data,
                    file_uri: "s3a://bucket/orders/data/apply-7-data-00000000.parquet".to_string(),
                    rows: 2,
                    bytes: 100,
                    equality_ids: Vec::new(),
                    partition: Vec::new(),
                },
                PendingIcebergFile {
                    content: PendingFileContent::EqualityDeletes,
                    file_uri: "s3a://bucket/orders/delete/apply-7-delete-00000000.parquet"
                        .to_string(),
                    rows: 1,
                    bytes: 50,
                    equality_ids: vec![1],
                    partition: Vec::new(),
                },
            ],
            state_delta: BTreeMap::from([
                (
                    "2:id1:1".to_string(),
                    StoredWinnerFile {
                        order: "00000002".to_string(),
                        seq: 1,
                        ordinal: 0,
                        row: 0,
                    },
                ),
                (
                    "2:id1:2".to_string(),
                    StoredWinnerFile {
                        order: "00000003".to_string(),
                        seq: 1,
                        ordinal: 0,
                        row: 1,
                    },
                ),
            ]),
        };

        let bytes = serde_json::to_vec(&pending).unwrap();
        let restored: IcebergGroupedPending = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(restored, pending);
        assert!(restored.manifest.matches_manifest(&grouped_manifest("7")));
    }

    #[test]
    fn grouped_merge_detects_duplicate_keys_across_transport_chunks() {
        let first = RecordBatch::try_from_iter(vec![(
            "id",
            Arc::new(arrow::array::Int32Array::from(vec![1])) as ArrayRef,
        )])
        .unwrap();
        let second = first.clone();
        let mut seen = HashSet::new();
        prepare_grouped_policy_batches(
            vec![first],
            WritePolicy::MergeByKey,
            &[String::from("id")],
            &mut seen,
        )
        .unwrap();

        let error = prepare_grouped_policy_batches(
            vec![second],
            WritePolicy::MergeByKey,
            &[String::from("id")],
            &mut seen,
        )
        .unwrap_err();

        assert!(error.to_string().contains("duplicate key"));
    }

    #[test]
    fn cdc_state_sharding_is_stable_and_bounded() {
        let shard = cdc_state_shard("2:id1:7");
        assert_eq!(shard, cdc_state_shard("2:id1:7"));
        assert!(shard < ICEBERG_CDC_STATE_SHARDS);
        assert_eq!(
            ObjectWriterConfig::default().transport_memory_bound_bytes()
                * ICEBERG_MAX_FILE_WRITES_IN_FLIGHT,
            160 * 1024 * 1024
        );
    }

    #[test]
    fn grouped_snapshot_identity_covers_parent_envelope() {
        let first = grouped_snapshot_properties(&grouped_manifest("1"));
        let replay = grouped_snapshot_properties(&grouped_manifest("1"));
        let other = grouped_snapshot_properties(&grouped_manifest("2"));

        assert_eq!(first, replay);
        assert_ne!(first, other);
        assert_eq!(
            first.get(SNAPSHOT_WAL_FINGERPRINT).map(String::as_str),
            Some("canonical-wal-fingerprint")
        );
        assert_eq!(
            first.get(SNAPSHOT_WAL_SLICES).map(String::as_str),
            Some("seg-a@0,seg-b@0")
        );
    }

    #[test]
    fn grouped_snapshot_wal_slices_keep_two_refs_from_one_segment() {
        let mut manifest = grouped_manifest("1");
        manifest.wal_slices = [
            WalSliceRef::try_from_parts("seg-a", 0).unwrap(),
            WalSliceRef::try_from_parts("seg-a", 100).unwrap(),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            grouped_snapshot_properties(&manifest)
                .get(SNAPSHOT_WAL_SLICES)
                .map(String::as_str),
            Some("seg-a@0,seg-a@100")
        );
    }

    #[test]
    fn installed_schema_version_invalidates_table_cache_only_when_advanced() {
        assert!(!schema_version_invalidates_table_cache(7, 6));
        assert!(!schema_version_invalidates_table_cache(7, 7));
        assert!(schema_version_invalidates_table_cache(7, 8));
    }

    #[test]
    fn installed_schema_delta_is_namespace_versioned_and_stale_safe() {
        let initial = OutputMetadata::new();
        let changed = output_metadata(json!({
            "out_field_name": "",
            "determined_type": "long",
            "determined_type_values": "",
            "fields": {}
        }));
        let mut state = InstalledDestSchema::default();
        assert!(state.install_snapshot(&RuntimeSchemaState {
            version: 8,
            namespaces: BTreeMap::from([("events".to_string(), initial.clone())]),
            namespace_versions: BTreeMap::from([("events".to_string(), 4)]),
        }));

        let changed_namespaces = state.install_delta(&SchemaDelta {
            version: 100,
            namespaces: BTreeMap::from([
                (
                    "events".to_string(),
                    skippr_runtime_sdk::protocol::SchemaNamespaceDelta {
                        version: 4,
                        metadata: changed.clone(),
                    },
                ),
                (
                    "users".to_string(),
                    skippr_runtime_sdk::protocol::SchemaNamespaceDelta {
                        version: 2,
                        metadata: changed,
                    },
                ),
            ]),
        });

        assert_eq!(changed_namespaces, vec!["users".to_string()]);
        assert_eq!(state.get("events").unwrap().1, initial);
        assert_eq!(state.namespace_versions()["events"], 4);
        assert_eq!(state.namespace_versions()["users"], 2);
    }

    #[test]
    fn table_already_present_uses_error_kind_not_glue_message() {
        let exists = iceberg::Error::new(iceberg::ErrorKind::TableAlreadyExists, "bronze.source");
        assert!(is_table_already_present(&exists), "{exists}");
        let occ = iceberg::Error::new(
            iceberg::ErrorKind::CatalogCommitConflicts,
            "Hadoop metadata v0 already exists",
        );
        assert!(is_table_already_present(&occ), "{occ}");
        let glue = iceberg::Error::new(
            iceberg::ErrorKind::Unexpected,
            "AlreadyExistsException: EntityAlreadyExistsException",
        );
        assert!(is_table_already_present(&glue), "{glue}");
        let denied = iceberg::Error::new(iceberg::ErrorKind::Unexpected, "AccessDenied");
        assert!(!is_table_already_present(&denied), "{denied}");
    }

    #[test]
    fn namespace_already_present_uses_error_kind() {
        let exists = iceberg::Error::new(iceberg::ErrorKind::NamespaceAlreadyExists, "bronze");
        assert!(is_namespace_already_present(&exists), "{exists}");
        let glue = iceberg::Error::new(iceberg::ErrorKind::Unexpected, "AlreadyExistsException");
        assert!(is_namespace_already_present(&glue), "{glue}");
        let denied = iceberg::Error::new(iceberg::ErrorKind::Unexpected, "AccessDenied");
        assert!(!is_namespace_already_present(&denied), "{denied}");
    }

    skippr_runtime_sdk::declare_sink_spec!(
        TestIcebergSpec,
        skippr_runtime_sdk::plugins::cdc::sink_capabilities::SKIPPRLAKE,
        skippr_runtime_sdk::plugins::TransactionalTableCommit,
        alter = skippr_runtime_sdk::plugins::AlterSupport::Iceberg
    );

    #[tokio::test]
    async fn publish_creates_missing_table() {
        let catalog: Arc<dyn Catalog> = Arc::new(
            MemoryCatalogBuilder::default()
                .load(
                    "test",
                    HashMap::from([(
                        MEMORY_CATALOG_WAREHOUSE.to_string(),
                        "memory://warehouse".to_string(),
                    )]),
                )
                .await
                .unwrap(),
        );
        // MemoryCatalog errors on `table_exists` for a missing namespace (Glue and the Skippr
        // catalogs return false), so the test creates the namespace up front.
        catalog
            .create_namespace(
                &NamespaceIdent::from_strs(["lake"]).unwrap(),
                HashMap::new(),
            )
            .await
            .unwrap();
        let writer = IcebergWriter::<TestIcebergSpec>::new(
            skippr_runtime_sdk::protocol::RuntimeExecutionContext {
                pipeline_name: "p".to_string(),
                workspace_name: "w".to_string(),
                data_dir: "/tmp".to_string(),
                execution_mode: Default::default(),
                output_layout: Default::default(),
                inject_fields: BTreeMap::new(),
                pipeline_type: Default::default(),
            },
            skippr_runtime_sdk::protocol::RuntimeBinding::Primary,
            "schema".to_string(),
            Arc::clone(&catalog),
            IcebergWriterConfig {
                policies: SinkWritePolicySupport {
                    supports_merge_by_key: true,
                    supports_replace_partition: true,
                    supports_replace_table: true,
                },
                table_namespace: "lake".to_string(),
                location_root: "memory://warehouse/lake".to_string(),
            },
        )
        .await
        .unwrap();
        let metadata = output_metadata(json!({
            "out_field_name": "",
            "determined_type": "record",
            "determined_type_values": "",
            "fields": {
                "id": {
                    "out_field_name": "id",
                    "determined_type": "long",
                    "determined_type_values": "",
                    "field_id": 10,
                    "schema_id": 1,
                    "lineage_id": "orders:id",
                    "nullable": false,
                    "default_value": null,
                    "fields": {}
                }
            }
        }));

        writer
            .table_for_write("orders", 1, &metadata)
            .await
            .unwrap();

        let ident = TableIdent::from_strs(["lake", "orders"]).unwrap();
        assert!(
            catalog.table_exists(&ident).await.unwrap(),
            "publish creates the table from dest metadata"
        );
        let first = catalog.load_table(&ident).await.unwrap();
        writer
            .table_for_write("orders", 1, &metadata)
            .await
            .unwrap();
        let second = catalog.load_table(&ident).await.unwrap();
        assert_eq!(
            first.metadata().current_schema().schema_id(),
            second.metadata().current_schema().schema_id()
        );
        assert_eq!(
            first.metadata().last_sequence_number(),
            second.metadata().last_sequence_number(),
            "same-version publish must not create or drop"
        );
    }

    #[tokio::test]
    async fn publish_creates_day_partition_from_metadata_time_column() {
        let catalog: Arc<dyn Catalog> = Arc::new(
            MemoryCatalogBuilder::default()
                .load(
                    "test",
                    HashMap::from([(
                        MEMORY_CATALOG_WAREHOUSE.to_string(),
                        "memory://warehouse-day".to_string(),
                    )]),
                )
                .await
                .unwrap(),
        );
        catalog
            .create_namespace(
                &NamespaceIdent::from_strs(["lake"]).unwrap(),
                HashMap::new(),
            )
            .await
            .unwrap();
        let writer = IcebergWriter::<TestIcebergSpec>::new(
            skippr_runtime_sdk::protocol::RuntimeExecutionContext {
                pipeline_name: "p".to_string(),
                workspace_name: "w".to_string(),
                data_dir: "/tmp".to_string(),
                execution_mode: Default::default(),
                output_layout: skippr_runtime_sdk::protocol::RuntimeOutputLayout {
                    time_partition_granularity: Some("day".into()),
                    batch_time_fields: vec!["event_ts".into()],
                    ..Default::default()
                },
                inject_fields: BTreeMap::new(),
                pipeline_type: Default::default(),
            },
            skippr_runtime_sdk::protocol::RuntimeBinding::Primary,
            "schema".to_string(),
            Arc::clone(&catalog),
            IcebergWriterConfig {
                policies: SinkWritePolicySupport {
                    supports_merge_by_key: true,
                    supports_replace_partition: true,
                    supports_replace_table: true,
                },
                table_namespace: "lake".to_string(),
                location_root: "memory://warehouse-day/lake".to_string(),
            },
        )
        .await
        .unwrap();
        let metadata = output_metadata(json!({
            "out_field_name": "",
            "determined_type": "record",
            "determined_type_values": "",
            "fields": {
                "id": {
                    "out_field_name": "id",
                    "determined_type": "long",
                    "determined_type_values": "",
                    "field_id": 10,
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
                    "field_id": 11,
                    "schema_id": 1,
                    "lineage_id": "orders:event_ts",
                    "nullable": true,
                    "default_value": null,
                    "fields": {}
                }
            }
        }));
        writer
            .table_for_write("orders", 1, &metadata)
            .await
            .unwrap();
        let ident = TableIdent::from_strs(["lake", "orders"]).unwrap();
        let table = catalog.load_table(&ident).await.unwrap();
        let fields = table.metadata().default_partition_spec().fields();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].transform, Transform::Day);
        assert_eq!(fields[0].name, "event_ts_day");
    }

    fn long_field(name: &str, field_id: i32) -> serde_json::Value {
        json!({
            "out_field_name": name,
            "determined_type": "long",
            "determined_type_values": "",
            "field_id": field_id,
            "schema_id": 1,
            "lineage_id": format!("orders:{name}"),
            "nullable": false,
            "default_value": null,
            "fields": {}
        })
    }

    #[tokio::test]
    async fn schema_evolution_keeps_schema_id_zero_for_snapshots() {
        let catalog: Arc<dyn Catalog> = Arc::new(
            MemoryCatalogBuilder::default()
                .load(
                    "test",
                    HashMap::from([(
                        MEMORY_CATALOG_WAREHOUSE.to_string(),
                        "memory://warehouse-schema-id".to_string(),
                    )]),
                )
                .await
                .unwrap(),
        );
        catalog
            .create_namespace(
                &NamespaceIdent::from_strs(["lake"]).unwrap(),
                HashMap::new(),
            )
            .await
            .unwrap();
        let writer = IcebergWriter::<TestIcebergSpec>::new(
            skippr_runtime_sdk::protocol::RuntimeExecutionContext {
                pipeline_name: "p".to_string(),
                workspace_name: "w".to_string(),
                data_dir: "/tmp".to_string(),
                execution_mode: Default::default(),
                output_layout: Default::default(),
                inject_fields: BTreeMap::new(),
                pipeline_type: Default::default(),
            },
            skippr_runtime_sdk::protocol::RuntimeBinding::Primary,
            "schema".to_string(),
            Arc::clone(&catalog),
            IcebergWriterConfig {
                policies: SinkWritePolicySupport {
                    supports_merge_by_key: true,
                    supports_replace_partition: true,
                    supports_replace_table: true,
                },
                table_namespace: "lake".to_string(),
                location_root: "memory://warehouse-schema-id/lake".to_string(),
            },
        )
        .await
        .unwrap();
        let ident = TableIdent::from_strs(["lake", "orders"]).unwrap();
        let create = output_metadata(json!({
            "out_field_name": "",
            "determined_type": "record",
            "determined_type_values": "",
            "fields": { "id": long_field("id", 10) }
        }));
        writer
            .ensure_table(catalog.as_ref(), "orders", &create)
            .await
            .unwrap();
        writer.table_for_write("orders", 1, &create).await.unwrap();
        let first = output_metadata(json!({
            "out_field_name": "",
            "determined_type": "record",
            "determined_type_values": "",
            "fields": {
                "id": long_field("id", 10),
                "amount": long_field("amount", 11)
            }
        }));
        writer.table_for_write("orders", 1, &first).await.unwrap();
        let second = output_metadata(json!({
            "out_field_name": "",
            "determined_type": "record",
            "determined_type_values": "",
            "fields": {
                "id": long_field("id", 10),
                "amount": long_field("amount", 11),
                "region": long_field("region", 12)
            }
        }));
        writer.table_for_write("orders", 2, &second).await.unwrap();

        let table = catalog.load_table(&ident).await.unwrap();
        assert!(
            table.metadata().schema_by_id(0).is_some(),
            "Athena/Glue look up snapshot schema id 0; remove_old_schemas must not drop it"
        );
        assert_ne!(
            table.metadata().current_schema_id(),
            0,
            "replacement schema must not reuse schema id 0"
        );
        assert!(table
            .metadata()
            .current_schema()
            .field_by_name("region")
            .is_some());
    }

    #[tokio::test]
    async fn apply_alter_rename_keeps_field_id_in_memory_catalog() {
        let catalog: Arc<dyn Catalog> = Arc::new(
            MemoryCatalogBuilder::default()
                .load(
                    "test",
                    HashMap::from([(
                        MEMORY_CATALOG_WAREHOUSE.to_string(),
                        "memory://warehouse-mig-alter".to_string(),
                    )]),
                )
                .await
                .unwrap(),
        );
        catalog
            .create_namespace(
                &NamespaceIdent::from_strs(["lake"]).unwrap(),
                HashMap::new(),
            )
            .await
            .unwrap();
        let writer = IcebergWriter::<TestIcebergSpec>::new(
            skippr_runtime_sdk::protocol::RuntimeExecutionContext {
                pipeline_name: "p".to_string(),
                workspace_name: "w".to_string(),
                data_dir: "/tmp".to_string(),
                execution_mode: Default::default(),
                output_layout: Default::default(),
                inject_fields: BTreeMap::new(),
                pipeline_type: Default::default(),
            },
            skippr_runtime_sdk::protocol::RuntimeBinding::Primary,
            "schema".to_string(),
            Arc::clone(&catalog),
            IcebergWriterConfig {
                policies: SinkWritePolicySupport {
                    supports_merge_by_key: true,
                    supports_replace_partition: true,
                    supports_replace_table: true,
                },
                table_namespace: "lake".to_string(),
                location_root: "memory://warehouse-mig-alter/lake".to_string(),
            },
        )
        .await
        .unwrap();
        let metadata = output_metadata(json!({
            "out_field_name": "",
            "determined_type": "record",
            "determined_type_values": "",
            "fields": {
                "region": {
                    "out_field_name": "region",
                    "determined_type": "string",
                    "determined_type_values": "",
                    "field_id": 7,
                    "schema_id": 1,
                    "lineage_id": "orders:region",
                    "nullable": true,
                    "default_value": null,
                    "fields": {}
                }
            }
        }));
        writer
            .table_for_write("orders", 1, &metadata)
            .await
            .unwrap();
        let ident = TableIdent::from_strs(["lake", "orders"]).unwrap();
        let created = catalog.load_table(&ident).await.unwrap();
        let field_id = created
            .metadata()
            .current_schema()
            .field_by_name("region")
            .unwrap()
            .id;
        assert_eq!(
            field_id, 7,
            "create_table must keep skipprd field identity, not reassign 1..N"
        );
        <IcebergWriter<TestIcebergSpec> as DataSink>::apply_alter(
            &writer,
            "orders",
            &metadata,
            &committed_rename("region", "region_code", field_id, 0, SkipprDataType::String),
        )
        .await
        .unwrap();
        let loaded = catalog.load_table(&ident).await.unwrap();
        let schema = loaded.metadata().current_schema();
        assert_eq!(schema.field_by_name("region_code").unwrap().id, field_id);
        assert!(schema.field_by_name("region").is_none());
        assert_eq!(
            loaded
                .metadata()
                .properties()
                .get(ALTER_SEQ)
                .map(String::as_str),
            Some("0")
        );
        <IcebergWriter<TestIcebergSpec> as DataSink>::apply_alter(
            &writer,
            "orders",
            &metadata,
            &committed_rename("region", "region_code", field_id, 0, SkipprDataType::String),
        )
        .await
        .unwrap();
        <IcebergWriter<TestIcebergSpec> as DataSink>::apply_alter(
            &writer,
            "orders",
            &metadata,
            &committed_rename("region_code", "zone", field_id, 1, SkipprDataType::String),
        )
        .await
        .unwrap();
        let loaded = catalog.load_table(&ident).await.unwrap();
        let schema = loaded.metadata().current_schema();
        assert_eq!(schema.field_by_name("zone").unwrap().id, field_id);
        assert!(schema.field_by_name("region_code").is_none());
        assert_eq!(
            loaded
                .metadata()
                .properties()
                .get(ALTER_SEQ)
                .map(String::as_str),
            Some("1")
        );
    }

    #[tokio::test]
    async fn grouped_append_commit_reads_only_the_current_manifest_list() {
        let catalog: Arc<dyn Catalog> = Arc::new(
            MemoryCatalogBuilder::default()
                .load(
                    "test",
                    HashMap::from([(
                        MEMORY_CATALOG_WAREHOUSE.to_string(),
                        "memory://warehouse".to_string(),
                    )]),
                )
                .await
                .unwrap(),
        );
        let namespace = NamespaceIdent::from_strs(["lake"]).unwrap();
        catalog
            .create_namespace(&namespace, HashMap::new())
            .await
            .unwrap();
        let table = catalog
            .create_table(
                &namespace,
                TableCreation::builder()
                    .name("orders".to_string())
                    .schema(
                        Schema::builder()
                            .with_schema_id(1)
                            .with_fields(vec![NestedField::required(
                                1,
                                "id",
                                Type::Primitive(PrimitiveType::Int),
                            )
                            .into()])
                            .build()
                            .unwrap(),
                    )
                    .build(),
            )
            .await
            .unwrap();
        let writer = IcebergWriter::<TestIcebergSpec>::new(
            skippr_runtime_sdk::protocol::RuntimeExecutionContext {
                pipeline_name: "p".to_string(),
                workspace_name: "w".to_string(),
                data_dir: "/tmp".to_string(),
                execution_mode: Default::default(),
                output_layout: Default::default(),
                inject_fields: BTreeMap::new(),
                pipeline_type: Default::default(),
            },
            skippr_runtime_sdk::protocol::RuntimeBinding::Primary,
            "lake".to_string(),
            Arc::clone(&catalog),
            IcebergWriterConfig {
                policies: SinkWritePolicySupport {
                    supports_merge_by_key: true,
                    supports_replace_partition: true,
                    supports_replace_table: true,
                },
                table_namespace: "lake".to_string(),
                location_root: "memory://warehouse/lake".to_string(),
            },
        )
        .await
        .unwrap();
        let ident = TableIdent::from_strs(["lake", "orders"]).unwrap();
        let data_file = |path: &str| {
            DataFileBuilder::default()
                .content(DataContentType::Data)
                .file_path(path.to_string())
                .file_format(DataFileFormat::Parquet)
                .file_size_in_bytes(100)
                .record_count(1)
                .partition_spec_id(table.metadata().default_partition_spec_id())
                .partition(Struct::empty())
                .build()
                .unwrap()
        };
        for id in ["1", "2"] {
            let committed = writer
                .commit_grouped_append_with_retries(
                    catalog.as_ref(),
                    ident.clone(),
                    None,
                    vec![data_file(&format!(
                        "memory://warehouse/lake/data-{id}.parquet"
                    ))],
                    &grouped_manifest(id),
                )
                .await
                .unwrap();
            assert!(!committed.already_committed);
        }
        let current = catalog.load_table(&ident).await.unwrap();
        let first = current
            .metadata()
            .snapshots()
            .min_by_key(|snapshot| snapshot.sequence_number())
            .unwrap();
        let first_manifests = first
            .load_manifest_list(current.file_io(), &current.metadata_ref())
            .await
            .unwrap();
        for manifest in first_manifests.entries() {
            current
                .file_io()
                .delete(&manifest.manifest_path)
                .await
                .unwrap();
        }

        let third = writer
            .commit_grouped_append_with_retries(
                catalog.as_ref(),
                ident.clone(),
                None,
                vec![data_file("memory://warehouse/lake/data-3.parquet")],
                &grouped_manifest("3"),
            )
            .await
            .unwrap();
        assert!(!third.already_committed);
        let replay = writer
            .commit_grouped_append_with_retries(
                catalog.as_ref(),
                ident.clone(),
                None,
                vec![data_file("memory://warehouse/lake/data-1.parquet")],
                &grouped_manifest("1"),
            )
            .await
            .unwrap();
        assert!(replay.already_committed);
        assert_eq!(replay.table.metadata().snapshots().count(), 3);
    }

    #[tokio::test]
    async fn multiple_files_build_one_equality_delta_snapshot() {
        let catalog = MemoryCatalogBuilder::default()
            .load(
                "test",
                HashMap::from([(
                    MEMORY_CATALOG_WAREHOUSE.to_string(),
                    "memory://warehouse".to_string(),
                )]),
            )
            .await
            .unwrap();
        let namespace = NamespaceIdent::from_strs(["test"]).unwrap();
        catalog
            .create_namespace(&namespace, HashMap::new())
            .await
            .unwrap();
        let table = catalog
            .create_table(
                &namespace,
                TableCreation::builder()
                    .name("orders".to_string())
                    .schema(
                        Schema::builder()
                            .with_schema_id(1)
                            .with_fields(vec![NestedField::required(
                                1,
                                "id",
                                Type::Primitive(PrimitiveType::Int),
                            )
                            .into()])
                            .build()
                            .unwrap(),
                    )
                    .build(),
            )
            .await
            .unwrap();
        let data_file = |path: &str| {
            DataFileBuilder::default()
                .content(DataContentType::Data)
                .file_path(path.to_string())
                .file_format(DataFileFormat::Parquet)
                .file_size_in_bytes(100)
                .record_count(1)
                .partition_spec_id(table.metadata().default_partition_spec_id())
                .partition(Struct::empty())
                .build()
                .unwrap()
        };
        let delete_file = DataFileBuilder::default()
            .content(DataContentType::EqualityDeletes)
            .file_path("s3://bucket/delete.parquet".to_string())
            .file_format(DataFileFormat::Parquet)
            .file_size_in_bytes(50)
            .record_count(1)
            .partition_spec_id(table.metadata().default_partition_spec_id())
            .partition(Struct::empty())
            .equality_ids(Some(vec![1]))
            .build()
            .unwrap();
        let action = Transaction::new(&table)
            .equality_delta_append()
            .set_snapshot_properties(grouped_snapshot_properties(&grouped_manifest("1")))
            .add_data_files([
                data_file("s3://bucket/data-0.parquet"),
                data_file("s3://bucket/data-1.parquet"),
            ])
            .add_delete_files([delete_file]);
        let tx = action.apply(Transaction::new(&table)).unwrap();

        let committed = tx.commit(&catalog).await.unwrap();

        assert_eq!(committed.metadata().snapshots().len(), 1);
        let summary = committed.metadata().current_snapshot().unwrap().summary();
        assert_eq!(
            summary
                .additional_properties
                .get("added-data-files")
                .map(String::as_str),
            Some("2")
        );
        assert_eq!(
            summary
                .additional_properties
                .get("added-delete-files")
                .map(String::as_str),
            Some("1")
        );
        assert!(table_has_grouped_snapshot(
            &committed,
            &grouped_manifest("1")
        ));
    }

    fn o11y_schema() -> Schema {
        Schema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                NestedField::required(1, "hour", Type::Primitive(PrimitiveType::Int)).into(),
                NestedField::required(2, "service_name", Type::Primitive(PrimitiveType::String))
                    .into(),
                NestedField::required(3, "tenant_id", Type::Primitive(PrimitiveType::String))
                    .into(),
            ])
            .build()
            .unwrap()
    }

    fn stored_for_layout(
        schema: &Schema,
        layout: &RuntimeOutputLayout,
        batches: &[RecordBatch],
        require_homogeneous: bool,
    ) -> Vec<Option<StoredPartitionValue>> {
        match layout_partition_spec(schema, layout, false).unwrap() {
            None => stored_partition_from_spec_fields(schema, &[], batches, require_homogeneous)
                .unwrap(),
            Some(unbound) => {
                let bound = unbound.bind(schema.clone()).unwrap();
                stored_partition_from_spec_fields(
                    schema,
                    bound.fields(),
                    batches,
                    require_homogeneous,
                )
                .unwrap()
            }
        }
    }

    #[test]
    fn identity_partition_spec_when_hour_service_tenant_exist() {
        let spec = layout_partition_spec(&o11y_schema(), &RuntimeOutputLayout::default(), false)
            .unwrap()
            .unwrap();
        assert_eq!(spec.fields().len(), 3);
        assert!(spec
            .fields()
            .iter()
            .all(|field| field.transform == Transform::Identity));
        assert_eq!(
            spec.fields()
                .iter()
                .map(|field| field.name.as_str())
                .collect::<Vec<_>>(),
            ["hour", "service_name", "tenant_id"]
        );
    }

    #[test]
    fn identity_partition_spec_absent_when_columns_missing() {
        let schema = Schema::builder()
            .with_schema_id(0)
            .with_fields(vec![NestedField::required(
                1,
                "id",
                Type::Primitive(PrimitiveType::Int),
            )
            .into()])
            .build()
            .unwrap();
        assert!(
            layout_partition_spec(&schema, &RuntimeOutputLayout::default(), false)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn time_unit_spec_is_not_otlp_identity() {
        let schema = Schema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                NestedField::required(1, "event_ts", Type::Primitive(PrimitiveType::Timestamp))
                    .into(),
                NestedField::required(4, "hour", Type::Primitive(PrimitiveType::Int)).into(),
                NestedField::required(5, "service_name", Type::Primitive(PrimitiveType::String))
                    .into(),
                NestedField::required(6, "tenant_id", Type::Primitive(PrimitiveType::String))
                    .into(),
            ])
            .build()
            .unwrap();
        let layout = RuntimeOutputLayout {
            time_partition_granularity: Some("day".into()),
            batch_time_fields: vec!["event_ts".into()],
            ..RuntimeOutputLayout::default()
        };
        let spec = layout_partition_spec(&schema, &layout, false)
            .unwrap()
            .unwrap();
        assert_eq!(spec.fields().len(), 1);
        assert_eq!(spec.fields()[0].transform, Transform::Day);
        assert_eq!(spec.fields()[0].source_id, 1);
    }

    #[test]
    fn mixed_identity_partition_values_fail_closed() {
        let batch = RecordBatch::try_from_iter(vec![
            (
                "year",
                Arc::new(Int32Array::from(vec![2026, 2025])) as ArrayRef,
            ),
            (
                "month",
                Arc::new(Int32Array::from(vec![11, 11])) as ArrayRef,
            ),
            ("day", Arc::new(Int32Array::from(vec![7, 7])) as ArrayRef),
        ])
        .unwrap();
        let err = homogeneous_partition_value(&[batch], "year").unwrap_err();
        assert!(err.to_string().contains("mixes partition values"));
    }

    #[test]
    fn table_creation_carries_identity_partition_spec() {
        let schema = o11y_schema();
        let spec = layout_partition_spec(&schema, &RuntimeOutputLayout::default(), false).unwrap();
        let creation = TableCreation::builder()
            .name("spans".to_string())
            .schema(schema)
            .partition_spec_opt(spec)
            .build();
        let spec = creation.partition_spec.expect("partition spec");
        assert_eq!(spec.fields().len(), 3);
    }

    #[test]
    fn partition_struct_from_batches_is_not_empty() {
        let schema = o11y_schema();
        let batch = RecordBatch::try_from_iter(vec![
            ("hour", Arc::new(Int32Array::from(vec![123])) as ArrayRef),
            (
                "service_name",
                Arc::new(StringArray::from(vec!["checkout"])) as ArrayRef,
            ),
            (
                "tenant_id",
                Arc::new(StringArray::from(vec!["acme"])) as ArrayRef,
            ),
        ])
        .unwrap();
        let stored = stored_for_layout(&schema, &RuntimeOutputLayout::default(), &[batch], false);
        let part = stored_partition_to_struct(&stored);
        assert_eq!(part.fields().len(), 3);
        assert_ne!(part, Struct::empty());
        assert_eq!(
            part.fields()[0],
            Some(Literal::Primitive(PrimitiveLiteral::Int(123)))
        );
        assert_eq!(
            part.fields()[1],
            Some(Literal::Primitive(PrimitiveLiteral::String(
                "checkout".to_string()
            )))
        );
        assert_eq!(
            part.fields()[2],
            Some(Literal::Primitive(PrimitiveLiteral::String(
                "acme".to_string()
            )))
        );
    }

    #[test]
    fn equality_deletes_inherit_data_file_time_partition() {
        let part = vec![
            Some(StoredPartitionValue::Int(2026)),
            Some(StoredPartitionValue::Int(11)),
            Some(StoredPartitionValue::Int(11)),
        ];
        let mut files = vec![
            PendingIcebergFile {
                content: PendingFileContent::EqualityDeletes,
                file_uri: "s3://t/delete.parquet".into(),
                rows: 1,
                bytes: 10,
                equality_ids: vec![1],
                partition: Vec::new(),
            },
            PendingIcebergFile {
                content: PendingFileContent::Data,
                file_uri: "s3://t/data.parquet".into(),
                rows: 1,
                bytes: 10,
                equality_ids: Vec::new(),
                partition: part.clone(),
            },
        ];
        align_equality_delete_partitions(&mut files);
        assert_eq!(files[0].partition, part);
        assert_eq!(files[1].partition, part);
    }

    #[test]
    fn unpartitioned_schema_yields_empty_partition_struct() {
        let schema = Schema::builder()
            .with_schema_id(0)
            .with_fields(vec![NestedField::required(
                1,
                "id",
                Type::Primitive(PrimitiveType::Int),
            )
            .into()])
            .build()
            .unwrap();
        let batch = RecordBatch::try_from_iter(vec![(
            "id",
            Arc::new(Int32Array::from(vec![1])) as ArrayRef,
        )])
        .unwrap();
        let stored = stored_for_layout(&schema, &RuntimeOutputLayout::default(), &[batch], false);
        assert!(stored.is_empty());
        assert_eq!(stored_partition_to_struct(&stored), Struct::empty());
    }
}

fn is_duplicate_iceberg_file_error(err: &str) -> bool {
    err.contains("Cannot add files that are already referenced by table")
}

fn partition_commit_files(
    commit_files: Vec<iceberg::spec::DataFile>,
) -> (Vec<iceberg::spec::DataFile>, Vec<iceberg::spec::DataFile>) {
    commit_files
        .into_iter()
        .partition(|file| file.content_type() == DataContentType::Data)
}

#[cfg(test)]
fn make_v2_minimal_table_for_tests() -> iceberg::table::Table {
    make_v2_table_from_fixture("TableMetadataV2ValidMinimal.json")
}

#[cfg(test)]
fn make_v2_table_from_fixture(file_name: &str) -> iceberg::table::Table {
    use std::fs::File;
    use std::io::BufReader;

    use std::sync::Arc;

    use iceberg::io::{FileIOBuilder, MemoryStorageFactory};
    use iceberg::spec::TableMetadata;
    use iceberg::TableIdent;

    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../third_party/iceberg/testdata/table_metadata");
    let file = File::open(manifest_dir.join(file_name)).unwrap();
    let reader = BufReader::new(file);
    let metadata = serde_json::from_reader::<_, TableMetadata>(reader).unwrap();
    iceberg::table::Table::builder()
        .metadata(metadata)
        .metadata_location("s3://bucket/test/location/metadata/v1.json".to_string())
        .identifier(TableIdent::from_strs(["ns1", "test1"]).unwrap())
        .file_io(FileIOBuilder::new(Arc::new(MemoryStorageFactory)).build())
        .build()
        .unwrap()
}
