use rand::Rng;
use std::collections::HashMap;
use std::io::{self, IsTerminal as _};
use std::process;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

#[cfg(unix)]
use nix::sys::signal::{kill, Signal};
#[cfg(unix)]
use nix::unistd::Pid;

use chrono::TimeZone;
use datafusion::physical_plan::SendableRecordBatchStream;
use datafusion::prelude::*;
use serde_json::{json, Value};
use tracing::{error, info, warn};

use crate::buffer::ingest_buffer::Buffers;
use crate::buffer::BufferChunker;
use crate::discover::{Metadata, OutputMetadata, PipelineMetadata};
use crate::helpers::configuration::Config;
use crate::helpers::logger::LogLevel;
use crate::helpers::offsets::{Offsets, SLED_NAME};
use crate::helpers::sync_reporter::{affected_assets_stub, RunTelemetry, SyncReporter};
use crate::ingest::deadletter;
use crate::ingest_work::Ingest;
use crate::metrics::{Metrics, MetricsStatus};
use crate::plugins::DataSink;
use crate::runtime_plugins::discovery::resolve_runtime_plugin;
#[cfg(unix)]
use crate::runtime_plugins::host::terminate_runtime_plugin_children;
use crate::runtime_plugins::host::{
    sync_runtime_input_plugin, ResolvedRuntimePlugin, RuntimeDataSinkPlugin,
    RuntimeSinkProcessBudget,
};
use crate::runtime_plugins::protocol::{
    RuntimeBinding, RuntimeExecutionMode, RuntimePluginKind, RuntimeSinkConfig,
};
use crate::runtime_plugins::schema_state::{
    clear_runtime_source_schema_state, current_runtime_schema_state,
};
use crate::{LOGGER, METADATA, METRICS, RUNNING};

fn current_run_id() -> String {
    METRICS.read().run_id.clone()
}

fn schema_fields_json(metadata: &Metadata) -> Value {
    let mut fields = metadata.field_details();
    fields.sort_by(|a, b| a.0.cmp(&b.0));
    json!(fields
        .into_iter()
        .map(|(name, field_type, nullable)| {
            json!({
                "name": name,
                "field_type": field_type,
                "nullable": nullable
            })
        })
        .collect::<Vec<_>>())
}

fn metadata_schema_json(namespace: &str, metadata: &Metadata) -> Value {
    json!({
        "namespace": namespace,
        "fields": schema_fields_json(metadata)
    })
}

fn schema_diff_json(before: Option<&Metadata>, after: &Metadata) -> Value {
    let before_fields: HashMap<String, (String, bool)> = before
        .map(|metadata| {
            metadata
                .field_details()
                .into_iter()
                .map(|(name, field_type, nullable)| (name, (field_type, nullable)))
                .collect()
        })
        .unwrap_or_default();
    let after_fields: HashMap<String, (String, bool)> = after
        .field_details()
        .into_iter()
        .map(|(name, field_type, nullable)| (name, (field_type, nullable)))
        .collect();

    let mut added: Vec<_> = after_fields
        .keys()
        .filter(|name| !before_fields.contains_key(*name))
        .cloned()
        .collect();
    added.sort();
    let mut removed: Vec<_> = before_fields
        .keys()
        .filter(|name| !after_fields.contains_key(*name))
        .cloned()
        .collect();
    removed.sort();
    let mut changed: Vec<_> = after_fields
        .iter()
        .filter_map(|(name, (field_type, nullable))| {
            before_fields
                .get(name)
                .and_then(|(before_type, before_nullable)| {
                    if before_type != field_type || before_nullable != nullable {
                        Some(json!({
                            "name": name,
                            "before": {
                                "field_type": before_type,
                                "nullable": before_nullable
                            },
                            "after": {
                                "field_type": field_type,
                                "nullable": nullable
                            }
                        }))
                    } else {
                        None
                    }
                })
        })
        .collect();
    changed.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .cmp(b.get("name").and_then(Value::as_str).unwrap_or_default())
    });

    json!({
        "added": added,
        "removed": removed,
        "changed": changed
    })
}

fn schema_diff_has_changes(diff: &Value) -> bool {
    ["added", "removed", "changed"].iter().any(|key| {
        diff.get(key)
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
    })
}

fn freshness_json(config: &Config) -> Option<Value> {
    let fields = config.get_transform_batch_time_fields();
    let configured_fields: Vec<String> = fields
        .split(',')
        .map(str::trim)
        .filter(|field| !field.is_empty())
        .map(ToString::to_string)
        .collect();
    if configured_fields.is_empty() {
        return None;
    }
    let latest_timestamp =
        crate::metrics::counters::LATEST_TIMESTAMP.load(std::sync::atomic::Ordering::Relaxed);
    let latest_iso = if latest_timestamp > 0 {
        chrono::Utc
            .timestamp_opt(latest_timestamp as i64, 0)
            .single()
            .map(|dt| dt.to_rfc3339())
    } else {
        None
    };
    let lag_seconds = latest_timestamp.gt(&0).then(|| {
        chrono::Utc::now()
            .timestamp()
            .saturating_sub(latest_timestamp as i64)
    });

    Some(json!({
        "field_names": configured_fields,
        "latest_timestamp": latest_timestamp,
        "latest_iso": latest_iso,
        "lag_seconds": lag_seconds
    }))
}

fn deadletters_json(config: &Config) -> Value {
    json!({
        "configured": config.get_pipeline_deadletters_ref().is_some(),
        "total": crate::metrics::counters::DEADLETTERS_TOTAL.load(std::sync::atomic::Ordering::Relaxed)
    })
}

fn sync_metrics_json(
    messages_total: u64,
    bytes_total: u64,
    rows_written: u64,
    uploads_in_flight: u64,
    elapsed_ms: u64,
) -> Value {
    json!({
        "messages_total": messages_total,
        "bytes_total": bytes_total,
        "rows_written": rows_written,
        "uploads_in_flight": uploads_in_flight,
        "elapsed_ms": elapsed_ms,
        "wal_write_rows_total": crate::metrics::counters::WAL_WRITE_ROWS_TOTAL.load(std::sync::atomic::Ordering::Relaxed),
        "wal_compacted_rows_total": crate::metrics::counters::WAL_COMPACTED_ROWS_TOTAL.load(std::sync::atomic::Ordering::Relaxed),
        "parquet_persisted_rows_total": crate::metrics::counters::PARQUET_PERSISTED_ROWS_TOTAL.load(std::sync::atomic::Ordering::Relaxed),
        "parquet_persisted_bytes_total": crate::metrics::counters::PARQUET_PERSISTED_BYTES_TOTAL.load(std::sync::atomic::Ordering::Relaxed)
    })
}

fn run_telemetry(config: &Config, pipeline: &str, phase: &str) -> RunTelemetry {
    RunTelemetry {
        run_id: Some(current_run_id()),
        phase: Some(phase.to_string()),
        freshness: freshness_json(config),
        deadletters: Some(deadletters_json(config)),
        affected_assets: Some(affected_assets_stub(pipeline)),
        ..RunTelemetry::default()
    }
}

fn sync_status_telemetry(
    config: &Config,
    pipeline: &str,
    messages_total: u64,
    bytes_total: u64,
    rows_written: u64,
    uploads_in_flight: u64,
    elapsed_ms: u64,
) -> RunTelemetry {
    let metrics = sync_metrics_json(
        messages_total,
        bytes_total,
        rows_written,
        uploads_in_flight,
        elapsed_ms,
    );
    RunTelemetry {
        metrics: Some(metrics.clone()),
        metric_points: Some(metrics),
        ..run_telemetry(config, pipeline, "syncing")
    }
}

async fn cleanup_discover_ingest_artifacts(
    config: &Config,
    offsets: &crate::helpers::offsets::Offsets,
) -> Result<(), String> {
    if let Ok(key) = crate::pipeline_backend::pipeline_key(config) {
        crate::buffer::wal_handle::remove_wal_handle(&key);
    }

    match crate::pipeline_backend::configured_kind(config) {
        Ok(_) => {
            crate::pipeline_backend::reset_pipeline_state(
                config,
                offsets,
                skippr_wal_catalog::CatalogFence::local(),
            )?;
        }
        Err(err) => return Err(err),
    }

    match config.get_wal_storage() {
        crate::helpers::wal_storage::WalStorage::S3 => {
            let prefix = config.get_wal_s3_prefix();
            let deleted =
                crate::helpers::s3::delete_prefix(&config.get_skippr_s3_bucket(), &prefix).await?;
            if deleted > 0 {
                info!(
                    "Discover cleanup: removed {} leaked S3 WAL objects under {}",
                    deleted, prefix
                );
            }
        }
        crate::helpers::wal_storage::WalStorage::Disk => {}
    }

    // Do not `remove_dir_all(DATA_DIR)` or the sled `db` directory: pipeline
    // metadata lives under DATA_DIR. Prefix-delete WAL catalog rows only;
    // published offsets/checkpoints stay. Strip transient ingest/WAL/runtime-child paths.
    cleanup_discover_local_pipeline_artifacts(&config.get_data_dir());
    Ok(())
}

fn cleanup_discover_local_pipeline_artifacts(data_dir: &str) {
    use std::path::Path;

    fn best_effort_remove_dir(path: &Path) {
        match std::fs::remove_dir_all(path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => warn!(
                "Discover cleanup: failed to remove dir {}: {}",
                path.display(),
                err
            ),
        }
    }

    fn best_effort_remove_file(path: &Path) {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => warn!(
                "Discover cleanup: failed to remove file {}: {}",
                path.display(),
                err
            ),
        }
    }

    let paths: [&str; 4] = [
        "source",
        "output",
        "segment_buffer",
        "runtime_source_children",
    ];
    for rel in paths {
        best_effort_remove_dir(Path::new(data_dir).join(rel).as_path());
    }
    best_effort_remove_file(
        Path::new(data_dir)
            .join(format!("{SLED_NAME}.tmp"))
            .as_path(),
    );
    best_effort_remove_file(Path::new(data_dir).join("wal-debug-trace.log").as_path());
    best_effort_remove_file(Path::new(data_dir).join("LASTRAN").as_path());
}

fn chaos_mode_delay() -> Duration {
    const DEFAULT_MIN_SECS: u64 = 60;
    const DEFAULT_MAX_SECS: u64 = 90;

    let min = std::env::var("SKIPPR_CHAOS_MIN_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(DEFAULT_MIN_SECS)
        .max(1);
    let max = std::env::var("SKIPPR_CHAOS_MAX_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(DEFAULT_MAX_SECS)
        .max(1);
    let (min, max) = if min <= max { (min, max) } else { (max, min) };
    let secs = if min == max {
        min
    } else {
        rand::thread_rng().gen_range(min..=max)
    };
    Duration::from_secs(secs)
}

/// Arrow IPC runtime schema is source shape (parquet columns), not a dest fold.
/// Dest Iceberg/Arrow is still `OutputMetadata::project` of persisted source.
fn metadata_from_runtime_output(output: &OutputMetadata) -> Metadata {
    let mut metadata = Metadata::new().expect("new metadata");
    metadata.enabled = true;
    metadata.out_field_name = output.out_field_name().to_string();
    metadata.source_field_name = output.source_field_name().to_string();
    metadata.determined_type = output.determined_type().clone();
    metadata.determined_type_values = output.determined_type_values().cloned();
    metadata.field_id = output.field_id();
    metadata.schema_id = output.schema_id();
    metadata.lineage_id = output.lineage_id().to_string();
    metadata.nullable = output.nullable();
    metadata.default_value = output.default_value().cloned();
    metadata.fields = Box::new(
        output
            .child_fields()
            .map(|(name, child)| (name.clone(), metadata_from_runtime_output(child)))
            .collect(),
    );
    metadata
}

/// Arrow IPC / runtime-plugin ingest keeps schema in `current_runtime_schema_state`
/// (and persists the shredded `schema` family before the first JSON analyse).
/// Discover and sync both persist those namespaces so `skipprd query` can
/// register `pipeline.namespace` after WAL reclaim.
fn pipeline_metadata_with_runtime_schema(
    pipeline_metadata: &PipelineMetadata,
    config: &Config,
) -> Result<PipelineMetadata, String> {
    let mut updated_metadata = pipeline_metadata.clone();
    for (namespace, output_metadata) in current_runtime_schema_state(config)?.namespaces {
        updated_metadata
            .metadata
            .entry(namespace)
            .or_insert_with(|| metadata_from_runtime_output(&output_metadata));
    }
    let flatten = config.get_transform_flatten_events();
    for (_namespace, metadata) in updated_metadata.metadata.iter_mut() {
        metadata.finalize_field_types(config, flatten);
    }
    Ok(updated_metadata)
}

struct OutputRouter {
    primary_sink_ref: String,
    sinks: HashMap<String, Arc<dyn DataSink + Send + Sync>>,
}

#[async_trait::async_trait]
impl DataSink for OutputRouter {
    async fn sync(
        &self,
        stream: SendableRecordBatchStream,
        filename: String,
        cdc_ctx: Option<&crate::plugins::cdc::SyncContext>,
    ) -> Result<(), std::io::Error> {
        let namespace = crate::buffer::BufferChunker::decode_file_namespace(&filename);
        let compaction_id = filename
            .rsplit_once("-c=")
            .map(|(_, suffix)| suffix.to_string())
            .unwrap_or_default();
        let source_contract =
            crate::plugins::source_contract::namespace_source_contract(&namespace);
        let ctx = crate::plugins::SinkWriteContext {
            filename,
            idempotency_key: compaction_id.clone(),
            compaction_id,
            wal_refs: Vec::new(),
            write_semantics: crate::buffer::compaction_transaction::SinkWriteSemantics::AtLeastOnce,
            schema_fingerprint: String::new(),
            cdc_ctx,
            source_contract: source_contract.as_ref(),
            sync_phase: crate::plugins::cdc::derive_sync_phase_from_ctx(
                cdc_ctx,
                crate::plugins::cdc::SourceIngestPhase::LiveStream,
            ),
        };
        self.sync_with_context(stream, ctx).await
    }

    async fn sync_with_context(
        &self,
        stream: SendableRecordBatchStream,
        ctx: crate::plugins::SinkWriteContext<'_>,
    ) -> Result<(), std::io::Error> {
        self.sync_with_context_result(stream, ctx).await.map(|_| ())
    }

    async fn sync_with_context_result(
        &self,
        stream: SendableRecordBatchStream,
        ctx: crate::plugins::SinkWriteContext<'_>,
    ) -> Result<crate::plugins::SinkWriteOutcome, std::io::Error> {
        let sink_ref = BufferChunker::decode_file_sink_ref(&ctx.filename);
        let target_sink_ref = if sink_ref.is_empty() {
            self.primary_sink_ref.clone()
        } else {
            sink_ref
        };
        let plugin = self.sinks.get(&target_sink_ref).ok_or_else(|| {
            std::io::Error::other(format!(
                "No output sink registered for persisted sink_ref '{}'",
                target_sink_ref
            ))
        })?;
        plugin.sync_with_context_result(stream, ctx).await
    }

    async fn sync_grouped(
        &self,
        reader: crate::plugins::GroupedBatchReader,
        ctx: crate::plugins::GroupedSinkWriteContext<'_>,
    ) -> Result<crate::plugins::SinkWriteOutcome, std::io::Error> {
        let sink_ref = if ctx.grouping_key.sink_ref.is_empty() {
            BufferChunker::decode_file_sink_ref(&ctx.filename)
        } else {
            ctx.grouping_key.sink_ref.clone()
        };
        let target_sink_ref = if sink_ref.is_empty() {
            self.primary_sink_ref.clone()
        } else {
            sink_ref
        };
        let plugin = self.sinks.get(&target_sink_ref).ok_or_else(|| {
            std::io::Error::other(format!(
                "No output sink registered for persisted sink_ref '{}'",
                target_sink_ref
            ))
        })?;
        plugin.sync_grouped(reader, ctx).await
    }

    async fn sync_bytes(
        &self,
        body: Vec<u8>,
        rows: u64,
        ctx: crate::plugins::SinkWriteContext<'_>,
    ) -> Result<crate::plugins::SinkWriteOutcome, std::io::Error> {
        let sink_ref = BufferChunker::decode_file_sink_ref(&ctx.filename);
        let target_sink_ref = if sink_ref.is_empty() {
            self.primary_sink_ref.clone()
        } else {
            sink_ref
        };
        let plugin = self.sinks.get(&target_sink_ref).ok_or_else(|| {
            std::io::Error::other(format!(
                "No output sink registered for persisted sink_ref '{}'",
                target_sink_ref
            ))
        })?;
        plugin.sync_bytes(body, rows, ctx).await
    }

    async fn install_schema_state(
        &self,
        schema_version: u64,
        namespaces: &std::collections::BTreeMap<String, crate::discover::OutputMetadata>,
    ) -> Result<(), std::io::Error> {
        for plugin in self.sinks.values() {
            plugin
                .install_schema_state(schema_version, namespaces)
                .await?;
        }
        Ok(())
    }

    async fn install_schema_snapshot(
        &self,
        schema_state: &crate::runtime_plugins::protocol::RuntimeSchemaState,
    ) -> Result<(), std::io::Error> {
        for plugin in self.sinks.values() {
            plugin.install_schema_snapshot(schema_state).await?;
        }
        Ok(())
    }

    async fn install_schema_delta(
        &self,
        delta: &crate::runtime_plugins::protocol::SchemaDelta,
    ) -> Result<(), std::io::Error> {
        for plugin in self.sinks.values() {
            plugin.install_schema_delta(delta).await?;
        }
        Ok(())
    }

    fn alter_support(&self) -> crate::plugins::AlterSupport {
        self.sinks
            .get(&self.primary_sink_ref)
            .map(|sink| sink.alter_support())
            .unwrap_or(crate::plugins::AlterSupport::Unsupported)
    }

    async fn apply_alter(
        &self,
        namespace: &str,
        metadata: &crate::discover::OutputMetadata,
        alter: &crate::discover::schema_alter::CommittedAlter,
    ) -> Result<(), std::io::Error> {
        let plugin = self.sinks.get(&self.primary_sink_ref).ok_or_else(|| {
            std::io::Error::other("No primary output sink registered for ApplyAlter")
        })?;
        plugin.apply_alter(namespace, metadata, alter).await
    }

    fn capability(&self) -> &'static crate::plugins::cdc::SinkCapability {
        self.sinks
            .get(&self.primary_sink_ref)
            .map(|sink| sink.capability())
            .unwrap_or(&crate::plugins::cdc::sink_capabilities::STDOUT)
    }

    fn capability_for_sink_ref(
        &self,
        sink_ref: &str,
    ) -> Option<&'static crate::plugins::cdc::SinkCapability> {
        let key = if sink_ref.is_empty() {
            self.primary_sink_ref.as_str()
        } else {
            sink_ref
        };
        self.sinks.get(key).map(|sink| sink.capability())
    }
}

pub async fn run_schema(config: &Config, pipeline: &str) {
    // register the table
    // let mut options = ConfigOptions::default();
    // options.catalog.information_schema = true;

    let ctx = crate::sqlrt::session::coordinating_query_context()
        .await
        .expect("QueryRuntime");

    let config = config.bind_pipeline(pipeline);
    config.init().await;
    let workspace = config.get_workspace_name();
    let _full_table_name = format!("{}.{}", workspace, pipeline);

    // @todo - check dir exists for provided table name, otherwise we end up creating erroneous dirs

    // iterate over local output files
    let data_dir = config.get_data_dir();
    let output_dir = format!("{}/output", data_dir);

    info!("Querying data dir: {}", output_dir);

    // Use ListingTable for local file-sink output to inspect schema
    {
        use datafusion::datasource::file_format::parquet::ParquetFormat;
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        let url = ListingTableUrl::parse(&output_dir).expect("invalid dir");
        let fmt = ParquetFormat::default();
        let opts = ListingOptions::new(Arc::new(fmt)).with_file_extension(".parquet");
        let cfg = ListingTableConfig::new(url).with_listing_options(opts);
        let table = ListingTable::try_new(cfg).expect("listing table");
        ctx.register_table(pipeline, Arc::new(table))
            .expect("register table");
    }
    let dfn = ctx.table(pipeline).await.unwrap();

    // print each field and type for schema:
    let schema = dfn.schema();
    let mut fields: Vec<String> = Vec::new();
    for i in 0..schema.fields().len() {
        fields.push(format!(
            "{}: {}",
            schema.field(i).name(),
            schema.field(i).data_type().to_string()
        ));
    }

    fields.sort();

    for field in fields {
        println!("{}", field);
    }
}

pub async fn run_discover(config: &Config, output_mode: &str) -> io::Result<()> {
    let pipeline_name = config.get_pipeline_name();
    config
        .validate_pipeline_for_run(&pipeline_name)
        .map_err(io::Error::other)?;
    if config.pipeline_type().map_err(io::Error::other)? == crate::pipeline_type::PipelineType::Copy
    {
        return Err(io::Error::other(
            "skipprd discover is not used with type: copy",
        ));
    }
    Ingest::reset_discovery_progress();
    let start_time = Instant::now();

    let stdout_is_tty = std::io::stdout().is_terminal();
    let logs_enabled = crate::helpers::logging::cli_logs_enabled();
    let reporter = SyncReporter::new(output_mode, stdout_is_tty, logs_enabled);
    if reporter.enabled() {
        reporter.add_tasks(&["Discovering"]);
    }
    reporter.discover_start(
        &pipeline_name,
        run_telemetry(config, &pipeline_name, "discovering"),
    );

    info!(
        pipeline = %pipeline_name,
        pipeline.type = config.pipeline_type_log_label(),
        "Analysing data and generating Skippr metadata"
    );

    let _data_dir = config.get_data_dir();

    let pipeline_metadata = match config.get_metadata().await {
        Ok(pipeline_metadata) => {
            info!("Found existing Skippr metadata, will update with schema discovered from sampled data");
            pipeline_metadata
        }
        Err(_e) => {
            info!("No existing Skippr metadata, will discover schemas");
            PipelineMetadata::new(config)
        }
    };

    METADATA.store(Arc::new(pipeline_metadata.clone()));

    let offsets = match Offsets::init(config) {
        Ok(offsets) => offsets,
        Err(e) => {
            return Err(io::Error::other(format!(
                "Failed to initialize offsets: {}",
                e
            )));
        }
    };

    let offsets_db = Arc::new(offsets);

    let noop_output: Box<dyn crate::plugins::DataSink + Send + Sync> =
        Box::new(crate::plugins::NoopOutputPlugin);
    let shared_output = Arc::new(noop_output);

    {
        for (namespace, _metadata) in pipeline_metadata.metadata.iter() {
            match Ingest::prepare_arrow_schema_with_metadata(config, &namespace, &pipeline_metadata)
            {
                Ok(_t) => {}
                Err(e) => {
                    return Err(io::Error::other(format!(
                        "Failed to prepare arrow schema: {}",
                        e
                    )));
                }
            }
        }
    }

    if reporter.enabled() {
        reporter.start("Discovering");
    }
    let previous_ingest_threads = std::env::var_os("INGEST_THREADS");
    std::env::set_var("INGEST_THREADS", "1");
    let discover_result = sync_input_plugin(
        config,
        offsets_db.clone(),
        shared_output,
        RuntimeExecutionMode::Discover,
        true,
    )
    .await;
    match previous_ingest_threads {
        Some(value) => std::env::set_var("INGEST_THREADS", value),
        None => std::env::remove_var("INGEST_THREADS"),
    }
    if let Err(err) = discover_result {
        if reporter.enabled() {
            reporter.finish();
        }
        crate::telemetry::maybe_post_from_config(
            config,
            crate::telemetry::Command::Discover,
            crate::telemetry::classify_io(&err),
        );
        return Err(err);
    }
    if reporter.enabled() {
        reporter.complete("Discovering");
    }

    info!("Reached end of source data, persisting discovered metadata");

    let mut updated_metadata =
        pipeline_metadata_with_runtime_schema(METADATA.load().as_ref(), config)
            .map_err(io::Error::other)?;
    updated_metadata.migrate_persisted_metadata();
    // Discover must not force-enable a DISABLED pipeline; DISABLE is freeze-only.
    METADATA.store(Arc::new(updated_metadata.clone()));

    config
        .set_metadata(&updated_metadata, true)
        .await
        .map_err(io::Error::other)?;
    cleanup_discover_ingest_artifacts(config, offsets_db.as_ref())
        .await
        .map_err(io::Error::other)?;

    let namespaces_discovered = updated_metadata.metadata.len();
    let total_fields = updated_metadata
        .metadata
        .values()
        .map(|ns_metadata| ns_metadata.field_details().len() as u64)
        .sum();

    for (namespace, metadata) in updated_metadata.metadata.iter() {
        reporter.namespace_discovered(
            namespace,
            metadata.field_details().len(),
            RunTelemetry {
                schema: Some(metadata_schema_json(namespace, metadata)),
                ..run_telemetry(config, &pipeline_name, "schema")
            },
        );
        let diff = schema_diff_json(pipeline_metadata.metadata.get(namespace), metadata);
        if schema_diff_has_changes(&diff) {
            let fields_added = diff
                .get("added")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            reporter.schema_evolved(
                namespace,
                fields_added,
                RunTelemetry {
                    schema: Some(metadata_schema_json(namespace, metadata)),
                    schema_diff: Some(diff),
                    ..run_telemetry(config, &pipeline_name, "schema")
                },
            );
        }
    }

    let elapsed_ms = start_time.elapsed().as_millis() as u64;
    reporter.discover_complete(
        &pipeline_name,
        namespaces_discovered,
        total_fields,
        elapsed_ms,
        RunTelemetry {
            metrics: Some(json!({
                "namespaces_discovered": namespaces_discovered,
                "total_fields": total_fields,
                "elapsed_ms": elapsed_ms
            })),
            ..run_telemetry(config, &pipeline_name, "complete")
        },
    );

    if reporter.enabled() {
        reporter.finish();
    }

    crate::telemetry::maybe_post_from_config(
        config,
        crate::telemetry::Command::Discover,
        crate::telemetry::ErrorClass::Ok,
    );

    Ok(())
}

fn otlp_signals_from_pipeline_config(config: &Config) -> Vec<String> {
    let Ok(entry) = config.get_pipeline_input_plugin_config() else {
        return Vec::new();
    };
    let signals = entry
        .config
        .get("signals")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let parsed: Vec<String> = signals
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    if parsed.is_empty() {
        vec![
            "traces".to_string(),
            "logs".to_string(),
            "metrics".to_string(),
        ]
    } else {
        parsed
    }
}

/// WAL is the dataset until a `data_sink` exists. Compaction and reclaim stay off.
pub fn wal_only(config: &Config) -> bool {
    config.get_pipeline_config().data_sink.is_none()
}

pub async fn run_sync_pipeline(
    config: &Config,
    pipeline: &str,
    output_mode: &str,
    source_once: bool,
) -> io::Result<()> {
    let config = config.bind_pipeline(pipeline);
    run_sync(&config, output_mode, source_once).await
}

pub async fn run_sync(config: &Config, output_mode: &str, source_once: bool) -> io::Result<()> {
    let pipeline_name = config.get_pipeline_name();
    config
        .validate_pipeline_for_run(&pipeline_name)
        .map_err(io::Error::other)?;
    let sync_started = Instant::now();

    let stdout_is_tty = std::io::stdout().is_terminal();
    let reporter = SyncReporter::new(
        output_mode,
        stdout_is_tty,
        crate::helpers::logging::cli_logs_enabled(),
    );
    if reporter.enabled() {
        reporter.add_tasks(&["Ingesting", "Finalising"]);
    }
    reporter.sync_start(
        &pipeline_name,
        run_telemetry(config, &pipeline_name, "starting"),
    );

    {
        let mut counter_lock = METRICS.write();
        counter_lock.status = MetricsStatus::Running;
    }

    {
        match Metrics::send_config(config).await {
            Ok(_res) => (),
            Err(e) => {
                LOGGER
                    .write()
                    .await
                    .log(
                        config,
                        LogLevel::Error,
                        format!("Failed to send config to Skippr API: {}", e),
                    )
                    .await;
            }
        }
    }

    let pipeline_metadata: PipelineMetadata;

    // @todo - we don't cache Pipeline metatdata, as currently SQL statements are not stored in metadata.
    //         Refactor to accept SQL directly via database connection
    pipeline_metadata = match config.get_metadata().await {
        Ok(pipeline_metadata) => {
            info!("Found existing Skippr metadata");

            if !pipeline_metadata.enabled {
                info!("Pipeline '{}' disabled, skipping.", pipeline_name);
                return Ok(());
            }

            pipeline_metadata
        }
        Err(false) => {
            let source_plugin =
                crate::pipeline_view::PipelineConfigView::for_name(&config.clone(), &pipeline_name)
                    .map(|view| view.source_plugin)
                    .unwrap_or_default();
            let signals = otlp_signals_from_pipeline_config(config);
            let signal_refs: Vec<&str> = signals.iter().map(String::as_str).collect();
            if let Some(seeded) = crate::sqlrt::schema_seed::seed_otel_pipeline_metadata(
                &PipelineMetadata::new(config),
                &source_plugin,
                &signal_refs,
            ) {
                info!(
                    "Seeded OTel OutputMetadata for pipeline '{}'",
                    pipeline_name
                );
                config
                    .set_metadata(&seeded, false)
                    .await
                    .map_err(io::Error::other)?;
                seeded
            } else if config.pipeline_type().map_err(io::Error::other)?
                == crate::pipeline_type::PipelineType::Copy
            {
                info!(
                    "type: copy: no schema metadata for pipeline '{}'; continuing without discover",
                    pipeline_name
                );
                PipelineMetadata::new(config)
            } else {
                info!(
                    "No existing Skippr metadata for pipeline '{}'; running discover first",
                    pipeline_name
                );
                run_discover(config, output_mode).await?;
                config.get_metadata().await.map_err(|_| {
                    io::Error::other(format!(
                        "discover completed but metadata is still missing for pipeline '{}'",
                        pipeline_name
                    ))
                })?
            }
        }
        Err(true) => PipelineMetadata::new(config),
    };

    info!(
        pipeline = %pipeline_name,
        pipeline.type = config.pipeline_type_log_label(),
        "Syncing pipeline"
    );
    // Stats tailer removed; catalogs built at end-of-run only

    crate::metrics::copy_profile::set_enabled(config.perf_profile_enabled());
    crate::metrics::ingest_profile::reset_profile_counters();
    crate::metrics::copy_profile::reset_profile_counters();
    clear_runtime_source_schema_state();
    METADATA.store(Arc::new(pipeline_metadata.clone()));
    {
        crate::ingest_work::warm_output_schemas_for_metadata(config, &pipeline_metadata)
            .await
            .map_err(io::Error::other)?;
    }
    if config.get_pipeline_deadletters_ref().is_some() {
        deadletter::ensure_namespace_registered(config).map_err(io::Error::other)?;
    }

    let offsets_db = match Offsets::init(config) {
        Ok(offsets) => offsets,
        Err(e) => {
            return Err(io::Error::other(format!(
                "Failed to initialize offsets: {}",
                e
            )));
        }
    };

    let offsets_db = Arc::new(offsets_db);

    match config.get_wal_storage() {
        crate::helpers::wal_storage::WalStorage::Disk
        | crate::helpers::wal_storage::WalStorage::S3 => {
            let handle =
                crate::buffer::wal_store::ensure_disk_wal_handle(config, offsets_db.clone())?;
            crate::buffer::wal_startup::wal_startup(&handle, config, true)
                .await
                .map_err(|err| io::Error::other(format!("Failed to start WAL catalog: {err}")))?;
        }
    }

    crate::migration::apply_pending_on(
        config,
        &offsets_db,
        crate::migration::MigrationDirection::Up,
    )
    .await
    .map_err(io::Error::other)?;

    if config.transform_compute_configured() {
        let store = offsets_db.open_stream_state().map_err(io::Error::other)?;
        let fence = offsets_db
            .writer_fence()
            .unwrap_or_else(skippr_wal_catalog::CatalogFence::local);
        crate::compute::admit_config(config, store.as_ref(), fence, &pipeline_metadata)
            .map_err(|err| io::Error::other(err.to_string()))?;
        crate::ingest_work::warm_output_schemas_for_metadata(config, &pipeline_metadata)
            .await
            .map_err(io::Error::other)?;
    }

    {
        METRICS.write().status = MetricsStatus::Running;
    }

    let pipeline_cfg = config.get_pipeline_config();
    let shared_output = if pipeline_cfg.data_sink.is_some() {
        let output_plugin_name = config.get_pipeline_output_plugin_name();
        let output = sync_output_plugin(config, &output_plugin_name, "output".to_string()).await?;
        Arc::new(output)
    } else {
        info!("No data_sink for pipeline; WAL is the dataset (compaction/reclaim skipped)");
        Arc::new(Box::new(crate::plugins::NoopOutputPlugin)
            as Box<dyn crate::plugins::DataSink + Send + Sync>)
    };
    let output_plugin_name = if pipeline_cfg.data_sink.is_some() {
        config.get_pipeline_output_plugin_name()
    } else {
        String::new()
    };

    let pipeline_key = crate::pipeline_backend::pipeline_key(config).map_err(io::Error::other)?;
    crate::plugins::cdc::install_pipeline_ingest_phase(
        pipeline_key.clone(),
        crate::plugins::cdc::SourceIngestPhase::SnapshotOrFiniteBatch,
    )
    .map_err(|err| io::Error::other(err.to_string()))?;
    if wal_only(config) {
        crate::plugins::cdc::remove_pipeline_cdc_contracts(&pipeline_key)
            .map_err(|err| io::Error::other(err.to_string()))?;
        crate::plugins::cdc::remove_pipeline_ingest_phase(&pipeline_key)
            .map_err(|err| io::Error::other(err.to_string()))?;
    } else {
        use crate::plugins::cdc::{derive_and_validate, CompatibilityResult};
        let pipeline = config.get_pipeline_config();
        if config.pipeline_type().map_err(io::Error::other)?
            == crate::pipeline_type::PipelineType::Cdc
        {
            let cdc_cfg = pipeline.cdc.clone().unwrap_or_default();
            let input_name = config.get_pipeline_input_plugin_name();
            let runtime_input_version =
                config
                    .get_pipeline_input_plugin_version()
                    .unwrap_or_else(|err| {
                        panic!("Runtime input plugin version lookup failed: {}", err)
                    });
            let runtime_input_manifest = resolve_runtime_plugin(
                RuntimePluginKind::DataSource,
                &input_name,
                runtime_input_version.as_deref(),
            )
            .await
            .unwrap_or_else(|err| panic!("Runtime input manifest resolution failed: {}", err));
            let runtime_output_version = config
                .get_pipeline_output_plugin_version()
                .unwrap_or_else(|err| {
                    panic!("Runtime output plugin version lookup failed: {}", err)
                });
            let runtime_output_manifest = resolve_runtime_plugin(
                RuntimePluginKind::DataSink,
                &output_plugin_name,
                runtime_output_version.as_deref(),
            )
            .await
            .unwrap_or_else(|err| panic!("Runtime output manifest resolution failed: {}", err));
            let src_cap =
                runtime_source_capability_for_manifest(&runtime_input_manifest).or_else(|| {
                    crate::plugins::cdc::source_capabilities::by_name(&input_name).cloned()
                });
            let sink_cap =
                runtime_sink_capability_for_manifest(&runtime_output_manifest).or_else(|| {
                    crate::plugins::cdc::sink_capabilities::by_name(&output_plugin_name).cloned()
                });
            if let (Some(src), Some(snk)) = (src_cap.as_ref(), sink_cap.as_ref()) {
                let source_keys = crate::plugins::source_contract::cdc_source_key_columns(
                    &pipeline_metadata.source_contracts,
                );
                let resolved = cdc_cfg.resolve_contracts(&source_keys);
                if resolved.is_empty() {
                    return Err(io::Error::other(format!(
                        "CDC pipeline '{pipeline_name}' has no business keys after resolve_contracts"
                    )));
                }
                let mut contracts = crate::plugins::cdc::CdcContracts::default();
                if let Some(mut default) = resolved.default {
                    match derive_and_validate(src, snk, "default", &default.business_key_columns) {
                        CompatibilityResult::Compatible(guarantee) => {
                            info!(
                                "CDC validation passed: namespace=default source={} sink={} enforced_guarantee={:?}",
                                src.name, snk.name, guarantee
                            );
                            default.effective_guarantee = guarantee;
                            contracts.default = Some(default);
                        }
                        CompatibilityResult::Incompatible(reasons) => {
                            for r in &reasons {
                                error!("CDC incompatibility: {}", r);
                            }
                            panic!(
                                "CDC validation failed: source={} sink={} — {} reason(s)",
                                src.name,
                                snk.name,
                                reasons.len()
                            );
                        }
                    }
                }
                for (namespace, mut contract) in resolved.namespaces {
                    match derive_and_validate(src, snk, &namespace, &contract.business_key_columns)
                    {
                        CompatibilityResult::Compatible(guarantee) => {
                            info!(
                                "CDC validation passed: namespace={} source={} sink={} enforced_guarantee={:?}",
                                namespace, src.name, snk.name, guarantee
                            );
                            contract.effective_guarantee = guarantee;
                            contracts.namespaces.insert(namespace, contract);
                        }
                        CompatibilityResult::Incompatible(reasons) => {
                            for r in &reasons {
                                error!("CDC incompatibility: {}", r);
                            }
                            panic!(
                                "CDC validation failed: source={} sink={} — {} reason(s)",
                                src.name,
                                snk.name,
                                reasons.len()
                            );
                        }
                    }
                }
                crate::plugins::cdc::install_pipeline_cdc_contracts(
                    pipeline_key.clone(),
                    contracts,
                )
                .map_err(|err| io::Error::other(err.to_string()))?;
            } else {
                return Err(io::Error::other(format!(
                    "CDC pipeline source '{input_name}' or sink '{output_plugin_name}' has not declared capabilities"
                )));
            }
        } else {
            crate::plugins::cdc::remove_pipeline_cdc_contracts(&pipeline_key)
                .map_err(|err| io::Error::other(err.to_string()))?;
        }

        validate_pipeline_source_contracts_at_startup(config, &output_plugin_name).await;
        Buffers::start_compactor_service(config, shared_output.clone(), offsets_db.clone());
    }
    crate::processor::start_processor_service(config, offsets_db.clone());

    let shared_output_clone = shared_output.clone();

    // Arm chaos interrupt for sync runs using the old planner (deterministic tick)
    let mut out_pnanner = periodic::Planner::new();
    if config.get_pipeline_chaos_mode() {
        out_pnanner.add(
            move || {
                if RUNNING.read().load(Ordering::SeqCst) {
                    warn!("Chaos mode throwing a random exit. You can disable this test mode buy removing CHAOS_MODE flag or setting to 'no'");
                    #[cfg(unix)]
                    {
                        terminate_runtime_plugin_children();
                        sleep(Duration::from_millis(250));
                        let pid = process::id() as i32;
                        let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
                    }
                    #[cfg(not(unix))]
                    {
                        process::exit(137);
                    }
                }
            },
            periodic::Every::new(chaos_mode_delay()),
        );
    }

    // Build Arrow schema cache for all known namespaces so that the ingest
    // hot-path does not treat first-seen records as schema changes. This is a
    // local cache warmup only; it must not enqueue Glue/schema publication for
    // every persisted namespace on process start.
    {
        for (namespace, _ns_metadata) in pipeline_metadata.metadata.iter() {
            match Ingest::prepare_arrow_schema_with_metadata(config, namespace, &pipeline_metadata)
            {
                Ok(schema) => {
                    reporter.namespace_discovered(
                        namespace,
                        schema.fields().len(),
                        RunTelemetry {
                            schema: Some(json!({
                                "namespace": namespace,
                                "fields": schema
                                    .fields()
                                    .iter()
                                    .map(|field| json!({
                                        "name": field.name(),
                                        "field_type": format!("{:?}", field.data_type()),
                                        "nullable": field.is_nullable()
                                    }))
                                    .collect::<Vec<_>>()
                            })),
                            ..run_telemetry(config, &pipeline_name, "schema")
                        },
                    );
                }
                Err(e) => {
                    return Err(io::Error::other(format!(
                        "Failed to prepare arrow schema: {}",
                        e
                    )));
                }
            }
        }
    }

    if reporter.enabled() {
        reporter.start("Ingesting");
    }

    let (heartbeat_tx, mut heartbeat_rx) = tokio::sync::watch::channel(false);
    let heartbeat_pipeline = pipeline_name.clone();
    let heartbeat_started = sync_started;
    let is_json_mode = matches!(&reporter, SyncReporter::Json);
    if is_json_mode {
        let heartbeat_config = config.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(10));
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        use std::sync::atomic::Ordering::Relaxed;
                        let msgs = crate::metrics::counters::MESSAGES_TOTAL.load(Relaxed);
                        let bytes = crate::metrics::counters::SOURCE_BYTES_TOTAL.load(Relaxed);
                        let rows = crate::metrics::counters::PARQUET_PERSISTED_ROWS_TOTAL.load(Relaxed);
                        let uploads = crate::metrics::counters::UPLOADS_IN_FLIGHT.load(Relaxed) as u64;
                        let elapsed = heartbeat_started.elapsed().as_millis() as u64;
                        let r = SyncReporter::Json;
                        r.sync_status(
                            &heartbeat_pipeline,
                            msgs,
                            bytes,
                            rows,
                            elapsed,
                            uploads,
                            sync_status_telemetry(
                                &heartbeat_config,
                                &heartbeat_pipeline,
                                msgs,
                                bytes,
                                rows,
                                uploads,
                                elapsed,
                            ),
                        );
                    }
                    _ = heartbeat_rx.changed() => break,
                }
            }
        });
    }

    let source_sync_result = sync_input_plugin(
        config,
        offsets_db.clone(),
        shared_output_clone,
        RuntimeExecutionMode::Sync,
        source_once,
    )
    .await;
    match &source_sync_result {
        Ok(()) => {
            if reporter.enabled() {
                reporter.complete("Ingesting");
            }
            info!("Reached end of source data");
            info!(
                "Ingest completed, flushing remaining buffers to output plugin {}",
                config
                    .get_pipeline_config()
                    .data_sink
                    .or(Some("".to_string()))
                    .unwrap()
            );
        }
        Err(err) => {
            reporter.sync_error(&pipeline_name, &err.to_string(), None);
            warn!("Source ingest failed, finalizing pipeline state before exiting");
        }
    }

    {
        METRICS.write().status = MetricsStatus::Finishing;
    }

    info!("All buffers flushed to output plugin");

    let mut finalization_error: Option<String> = None;
    {
        if reporter.enabled() {
            reporter.start("Finalising");
        }
        let finalising_started = std::time::Instant::now();
        info!("Finalising: draining stream processor");
        if !crate::processor::drain_and_stop_processor().await {
            warn!("Finalising: stream processor drain did not complete cleanly");
        }
        info!("Finalising: draining and stopping compactor");
        let compactor_ok = Buffers::drain_and_stop_compactor(config, offsets_db.clone()).await;
        if compactor_ok {
            info!("Finalising: compactor drained and stopped");
        } else {
            let message = match &source_sync_result {
                Ok(()) => "Finalising: compactor drain/stop did not complete cleanly".to_string(),
                Err(err) => format!(
                    "Finalising: compactor drain/stop did not complete cleanly after source/sink failure: {}",
                    err
                ),
            };
            error!("{}", message);
            finalization_error = Some(message);
        }
        info!("Finalising: catalog reclaim is driven by CompactionRow Acked rows");
        info!(
            "Finalising: compaction+cleanup finished in {:?}",
            finalising_started.elapsed()
        );
    }
    let catalog_drain_timeout = Duration::from_secs(
        Config::getenv("CATALOG_OUTBOX_DRAIN_TIMEOUT_SECONDS", "30")
            .parse::<u64>()
            .unwrap_or(30),
    );
    info!(
        "Finalising: draining durable catalog outbox for up to {:?}",
        catalog_drain_timeout
    );
    match crate::catalog_coordinator::drain_catalog_outboxes(catalog_drain_timeout).await {
        Ok(()) => info!("Finalising: durable catalog outbox drain finished"),
        Err(err) => {
            let message = format!("Finalising: durable catalog outbox drain failed: {err}");
            error!("{message}");
            finalization_error = Some(message);
        }
    }

    if reporter.enabled() {
        reporter.complete("Finalising");
    }

    let _ = heartbeat_tx.send(true);

    // Summary and integrity check: dest parquet rows vs WAL write rows (post
    // Stateless compute). Source decode (MESSAGES_TOTAL) is higher when a filter drops rows.
    {
        use std::sync::atomic::Ordering as AO;
        let uploaded_rows =
            crate::metrics::counters::PARQUET_PERSISTED_ROWS_TOTAL.load(AO::Relaxed);
        let wal_write_rows = crate::metrics::counters::WAL_WRITE_ROWS_TOTAL.load(AO::Relaxed);
        let expected_deadletters = crate::metrics::counters::DEADLETTERS_TOTAL.load(AO::Relaxed);
        let expected_uploaded_rows = wal_write_rows.saturating_add(expected_deadletters);
        let quarantined_parts =
            crate::metrics::counters::QUARANTINED_PARTITIONS_TOTAL.load(AO::Relaxed);
        info!(
            "Compactor: summary uploaded_rows={} wal_write_rows={} expected_deadletters={} expected_uploaded_rows={} quarantined_parts={}",
            uploaded_rows, wal_write_rows, expected_deadletters, expected_uploaded_rows, quarantined_parts
        );
        if compaction_dest_integrity_mismatch(
            uploaded_rows,
            wal_write_rows,
            expected_deadletters,
            quarantined_parts,
        ) {
            warn!("Compactor: integrity check mismatch (uploaded_rows != wal_write_rows + expected_deadletters or quarantined_parts > 0). Proceeding; this may occur when compacting pre-existing WAL.");
        }
    }

    crate::converters::parquet_ordering::log_unmatched_order_fields(config);

    {
        METRICS.write().status = if source_sync_result.is_ok() && finalization_error.is_none() {
            MetricsStatus::Completed
        } else {
            MetricsStatus::Error
        };
    }

    match Metrics::send_metrics(config, Some(0)).await {
        Ok(_res) => (),
        Err(e) => {
            LOGGER
                .write()
                .await
                .log(
                    config,
                    LogLevel::Error,
                    format!("Failed to send metrics to Skippr API: {}", e),
                )
                .await;
        }
    }

    let telemetry_class = match &source_sync_result {
        Err(err) => crate::telemetry::classify_io(err),
        Ok(()) if finalization_error.is_some() => crate::telemetry::ErrorClass::Compact,
        Ok(()) => crate::telemetry::ErrorClass::Ok,
    };
    crate::telemetry::maybe_post_from_config(
        config,
        crate::telemetry::Command::Sync,
        telemetry_class,
    );

    // Note: sync_license is not implemented in the Config struct
    // Commenting out the license sync call
    // if let Err(err) = Config::sync_license().await {
    //     LOGGER
    //         .write()
    //         .await
    //         .log(LogLevel::Error, format!("Failed to sync license: {}", err))
    //         .await;
    // }

    // Final concise metrics
    {
        use crate::metrics::counters;
        let m = METRICS.read();
        let messages_total =
            m.messages_total + counters::MESSAGES_TOTAL.load(std::sync::atomic::Ordering::Relaxed);
        let source_bytes_total = m.source_bytes_total
            + counters::SOURCE_BYTES_TOTAL.load(std::sync::atomic::Ordering::Relaxed);
        let parquet_objects = m.parquet_persisted_objects_total
            + counters::PARQUET_PERSISTED_OBJECTS_TOTAL.load(std::sync::atomic::Ordering::Relaxed);
        let parquet_rows = m.parquet_persisted_rows_total
            + counters::PARQUET_PERSISTED_ROWS_TOTAL.load(std::sync::atomic::Ordering::Relaxed);
        let parquet_bytes = m.parquet_persisted_bytes_total
            + counters::PARQUET_PERSISTED_BYTES_TOTAL.load(std::sync::atomic::Ordering::Relaxed);
        info!(
            "Final metrics: msgs_total={} src_bytes_total={} parquet_rows_total={} parquet_bytes_total={} parquet_objects_total={}",
            messages_total,
            source_bytes_total,
            parquet_rows,
            parquet_bytes,
            parquet_objects
        );
        let profile = crate::metrics::ingest_profile::snapshot();
        info!(
            "Ingest profile: decode_ms={:.2} exact_plan_ms={:.2} exact_append_ms={:.2} exact_finish_ms={:.2} partition_ms={:.2} metadata_load_ms={:.2} unwrap_ms={:.2} buffer_offset_ms={:.2} fast_ms={:.2} slow_ms={:.2} arrow_json_ms={:.2} wal_enqueue_ms={:.2} exact_rows={} exact_fallback_rows={} legacy_rows={}",
            profile.decode_ns as f64 / 1_000_000.0,
            profile.exact_plan_ns as f64 / 1_000_000.0,
            profile.exact_append_ns as f64 / 1_000_000.0,
            profile.exact_finish_ns as f64 / 1_000_000.0,
            profile.partition_ns as f64 / 1_000_000.0,
            profile.metadata_load_ns as f64 / 1_000_000.0,
            profile.unwrap_ns as f64 / 1_000_000.0,
            profile.buffer_offset_ns as f64 / 1_000_000.0,
            profile.fast_path_ns as f64 / 1_000_000.0,
            profile.slow_path_ns as f64 / 1_000_000.0,
            profile.arrow_json_ns as f64 / 1_000_000.0,
            profile.wal_enqueue_ns as f64 / 1_000_000.0,
            profile.exact_arrow_rows,
            profile.exact_arrow_fallback_rows,
            profile.legacy_normalized_rows
        );
        let ingest_rows = profile.exact_arrow_rows
            + profile.exact_arrow_fallback_rows
            + profile.legacy_normalized_rows;
        crate::helpers::perf::emit(
            "ingest_profile",
            json!({
                "elapsed_ms": (profile.decode_ns
                    + profile.fast_path_ns
                    + profile.slow_path_ns
                    + profile.wal_enqueue_ns)
                    / 1_000_000,
                "rows": ingest_rows,
                "bytes": source_bytes_total,
                "exact_arrow_rows": profile.exact_arrow_rows,
                "exact_fallback_rows": profile.exact_arrow_fallback_rows,
                "legacy_rows": profile.legacy_normalized_rows,
                "decode_ms": profile.decode_ns as f64 / 1_000_000.0,
                "fast_ms": profile.fast_path_ns as f64 / 1_000_000.0,
                "slow_ms": profile.slow_path_ns as f64 / 1_000_000.0,
                "wal_enqueue_ms": profile.wal_enqueue_ns as f64 / 1_000_000.0
            }),
        );
        let copy = crate::metrics::copy_profile::snapshot();
        if crate::metrics::copy_profile::enabled()
            && (copy.ingest_records > 0 || copy.compact_objects > 0)
        {
            let avg_rows = if copy.compact_objects > 0 {
                copy.compact_rows as f64 / copy.compact_objects as f64
            } else {
                0.0
            };
            let avg_parts = if copy.compact_objects > 0 {
                copy.compact_wal_parts as f64 / copy.compact_objects as f64
            } else {
                0.0
            };
            info!(
                "Copy profile: ingest_batch_ms={:.2} ingest_decode_ms={:.2} ingest_key_ms={:.2} ingest_ns_ms={:.2} ingest_partition_ms={:.2} ingest_time_ms={:.2} ingest_encode_ms={:.2} ingest_wal_submit_ms={:.2} ingest_batches={} ingest_records={} ingest_keys={} compact_decode_ms={:.2} compact_encode_ms={:.2} compact_put_ms={:.2} objects={} rows={} avg_rows_per_object={:.1} avg_wal_parts={:.2} compact_bytes={}",
                copy.ingest_batch_ns as f64 / 1_000_000.0,
                copy.ingest_decode_ns as f64 / 1_000_000.0,
                copy.ingest_key_ns as f64 / 1_000_000.0,
                copy.ingest_ns_parse_ns as f64 / 1_000_000.0,
                copy.ingest_partition_parse_ns as f64 / 1_000_000.0,
                copy.ingest_time_parse_ns as f64 / 1_000_000.0,
                copy.ingest_encode_ns as f64 / 1_000_000.0,
                copy.ingest_wal_submit_ns as f64 / 1_000_000.0,
                copy.ingest_batches,
                copy.ingest_records,
                copy.ingest_keys,
                copy.compact_decode_ns as f64 / 1_000_000.0,
                copy.compact_encode_ns as f64 / 1_000_000.0,
                copy.compact_put_ns as f64 / 1_000_000.0,
                copy.compact_objects,
                copy.compact_rows,
                avg_rows,
                avg_parts,
                copy.compact_bytes
            );
            crate::helpers::perf::emit(
                "copy_profile",
                json!({
                    "ingest_batch_ms": copy.ingest_batch_ns as f64 / 1_000_000.0,
                    "ingest_decode_ms": copy.ingest_decode_ns as f64 / 1_000_000.0,
                    "ingest_key_ms": copy.ingest_key_ns as f64 / 1_000_000.0,
                    "ingest_ns_ms": copy.ingest_ns_parse_ns as f64 / 1_000_000.0,
                    "ingest_partition_ms": copy.ingest_partition_parse_ns as f64 / 1_000_000.0,
                    "ingest_time_ms": copy.ingest_time_parse_ns as f64 / 1_000_000.0,
                    "ingest_encode_ms": copy.ingest_encode_ns as f64 / 1_000_000.0,
                    "ingest_wal_submit_ms": copy.ingest_wal_submit_ns as f64 / 1_000_000.0,
                    "ingest_batches": copy.ingest_batches,
                    "ingest_records": copy.ingest_records,
                    "ingest_keys": copy.ingest_keys,
                    "compact_decode_ms": copy.compact_decode_ns as f64 / 1_000_000.0,
                    "compact_encode_ms": copy.compact_encode_ns as f64 / 1_000_000.0,
                    "compact_put_ms": copy.compact_put_ns as f64 / 1_000_000.0,
                    "objects": copy.compact_objects,
                    "rows": copy.compact_rows,
                    "avg_rows_per_object": avg_rows,
                    "avg_wal_parts": avg_parts,
                    "compact_bytes": copy.compact_bytes,
                    "plugin_apply_ms": crate::metrics::counters::SINK_APPLY_DURATION_NS_TOTAL
                        .load(std::sync::atomic::Ordering::Relaxed) as f64
                        / 1_000_000.0,
                    "plugin_spawn_ms": crate::metrics::counters::RUNTIME_PLUGIN_SPAWN_NS_TOTAL
                        .load(std::sync::atomic::Ordering::Relaxed) as f64
                        / 1_000_000.0
                }),
            );
        }
        crate::helpers::perf::emit(
            "plugin_ipc",
            json!({
                "acquire_wait_ms": crate::metrics::counters::RUNTIME_SINK_POOL_ACQUIRE_WAIT_NS_TOTAL
                    .load(std::sync::atomic::Ordering::Relaxed)
                    / 1_000_000,
                "acquires": crate::metrics::counters::RUNTIME_SINK_POOL_ACQUIRES_TOTAL
                    .load(std::sync::atomic::Ordering::Relaxed),
                "bytes": crate::metrics::counters::RUNTIME_SINK_IPC_BYTES_TOTAL
                    .load(std::sync::atomic::Ordering::Relaxed),
                "spawn_ms": crate::metrics::counters::RUNTIME_PLUGIN_SPAWN_NS_TOTAL
                    .load(std::sync::atomic::Ordering::Relaxed)
                    / 1_000_000,
                "apply_ms": crate::metrics::counters::SINK_APPLY_DURATION_NS_TOTAL
                    .load(std::sync::atomic::Ordering::Relaxed)
                    / 1_000_000
            }),
        );
    }

    if let Err(err) = source_sync_result {
        if reporter.enabled() {
            reporter.finish();
        }
        return Err(err);
    }

    if let Some(err) = finalization_error {
        if reporter.enabled() {
            reporter.finish();
        }
        return Err(std::io::Error::other(err));
    }

    let updated_metadata = pipeline_metadata_with_runtime_schema(METADATA.load().as_ref(), config)
        .map_err(std::io::Error::other)?;
    METADATA.store(Arc::new(updated_metadata.clone()));
    config
        .set_metadata(&updated_metadata, false)
        .await
        .map_err(io::Error::other)?;

    info!("Pipeline sync complete");

    {
        use crate::metrics::counters;
        let namespaces_synced = updated_metadata.metadata.len();
        let total_rows =
            counters::PARQUET_PERSISTED_ROWS_TOTAL.load(std::sync::atomic::Ordering::Relaxed);
        let elapsed_ms = sync_started.elapsed().as_millis() as u64;
        reporter.sync_complete(
            &pipeline_name,
            namespaces_synced,
            total_rows,
            elapsed_ms,
            RunTelemetry {
                metrics: Some(sync_metrics_json(
                    crate::metrics::counters::MESSAGES_TOTAL
                        .load(std::sync::atomic::Ordering::Relaxed),
                    crate::metrics::counters::SOURCE_BYTES_TOTAL
                        .load(std::sync::atomic::Ordering::Relaxed),
                    total_rows,
                    crate::metrics::counters::UPLOADS_IN_FLIGHT
                        .load(std::sync::atomic::Ordering::Relaxed) as u64,
                    elapsed_ms,
                )),
                ..run_telemetry(config, &pipeline_name, "complete")
            },
        );
        crate::helpers::perf::emit(
            "sync",
            json!({
                "elapsed_ms": elapsed_ms,
                "rows": total_rows,
                "bytes": crate::metrics::counters::SOURCE_BYTES_TOTAL
                    .load(std::sync::atomic::Ordering::Relaxed),
                "wal_write_rows": crate::metrics::counters::WAL_WRITE_ROWS_TOTAL
                    .load(std::sync::atomic::Ordering::Relaxed),
                "wal_compacted_rows": crate::metrics::counters::WAL_COMPACTED_ROWS_TOTAL
                    .load(std::sync::atomic::Ordering::Relaxed)
            }),
        );
    }

    if reporter.enabled() {
        reporter.finish();
    }

    Ok(())
}

pub async fn sync_output_plugin(
    config: &Config,
    plugin_name: &str,
    _buffer_name: String,
) -> Result<Box<dyn DataSink + Send + Sync>, io::Error> {
    info!("Output plugin: {}", plugin_name);

    let pipeline_name = config.get_pipeline_name();
    let has_deadletter_binding = config.get_pipeline_deadletters_ref().is_some();
    let process_budget = RuntimeSinkProcessBudget::for_pipeline(
        &pipeline_name,
        1 + usize::from(has_deadletter_binding),
    );
    let primary_sink_ref = config.get_pipeline_output_sink_ref();
    let primary_plugin = config
        .ensure_primary_data_sink(Arc::clone(&process_budget))
        .await
        .map_err(io::Error::other)?;

    let mut sinks: HashMap<String, Arc<dyn DataSink + Send + Sync>> = HashMap::new();
    sinks.insert(primary_sink_ref.clone(), primary_plugin);

    if let Some((deadletter_sink_ref, deadletter_plugin)) =
        sync_deadletter_plugin_with_process_budget(
            config,
            "deadletters".to_string(),
            process_budget,
        )
        .await?
    {
        sinks.insert(deadletter_sink_ref, deadletter_plugin);
    }

    Ok(Box::new(OutputRouter {
        primary_sink_ref,
        sinks,
    }) as Box<dyn DataSink + Send + Sync>)
}

pub async fn sync_deadletter_plugin(
    config: &Config,
    buffer_name: String,
) -> Result<Option<(String, Arc<dyn DataSink + Send + Sync>)>, io::Error> {
    let pipeline_name = config.get_pipeline_name();
    let process_budget = RuntimeSinkProcessBudget::for_pipeline(&pipeline_name, 2);
    sync_deadletter_plugin_with_process_budget(config, buffer_name, process_budget).await
}

async fn sync_deadletter_plugin_with_process_budget(
    config: &Config,
    _buffer_name: String,
    process_budget: Arc<RuntimeSinkProcessBudget>,
) -> Result<Option<(String, Arc<dyn DataSink + Send + Sync>)>, io::Error> {
    let sink_ref = match config.get_pipeline_deadletters_ref() {
        Some(sink_ref) => sink_ref,
        None => return Ok(None),
    };
    let Some(plugin_name) = config
        .get_pipeline_deadletter_plugin_name()
        .map_err(io::Error::other)?
    else {
        return Ok(None);
    };
    let runtime_version = config
        .get_pipeline_deadletter_plugin_version()
        .map_err(io::Error::other)?;
    let resolved = resolve_runtime_plugin(
        RuntimePluginKind::DataSink,
        &plugin_name,
        runtime_version.as_deref(),
    )
    .await?;
    let runtime_config = resolve_runtime_sink_config(config, RuntimeBinding::Deadletter)?;
    let plugin: Arc<dyn DataSink + Send + Sync> = Arc::new(
        RuntimeDataSinkPlugin::new_with_process_budget(
            config,
            resolved,
            config.get_pipeline_name(),
            RuntimeBinding::Deadletter,
            runtime_config,
            process_budget,
        )
        .await?,
    );
    Ok(Some((sink_ref, plugin)))
}

async fn validate_pipeline_source_contracts_at_startup(config: &Config, output_plugin_name: &str) {
    use crate::plugins::source_contract::{validate_active_sink_supports_contracts, WritePolicy};
    use crate::METADATA;

    let contracts: Vec<_> = METADATA.load().source_contracts.values().cloned().collect();
    if contracts.is_empty() {
        return;
    }
    if let Err(err) = validate_active_sink_supports_contracts(config, &contracts).await {
        panic!("Invalid source namespace contracts for sink '{output_plugin_name}': {err}");
    }
    for contract in &contracts {
        if contract.write_policy == WritePolicy::ReplaceTable {
            warn!(
                "namespace '{}' uses ReplaceTable — ensure table size is bounded",
                contract.namespace
            );
        }
    }
}

fn runtime_source_capability_for_manifest(
    resolved: &ResolvedRuntimePlugin,
) -> Option<crate::plugins::cdc::SourceCapability> {
    resolved
        .manifest
        .source_capability
        .as_ref()
        .map(|capability| capability.to_cdc_capability())
}

fn runtime_sink_capability_for_manifest(
    resolved: &ResolvedRuntimePlugin,
) -> Option<crate::plugins::cdc::SinkCapability> {
    resolved
        .manifest
        .sink_capability
        .as_ref()
        .map(|capability| capability.to_cdc_capability())
}

fn resolve_runtime_sink_config(
    app_cfg: &Config,
    binding: RuntimeBinding,
) -> Result<RuntimeSinkConfig, io::Error> {
    let config = match binding {
        RuntimeBinding::Primary => app_cfg
            .get_pipeline_output_plugin_config()
            .map_err(io::Error::other)?,
        RuntimeBinding::Deadletter => app_cfg
            .get_pipeline_deadletter_plugin_config()
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("deadletter sink is not configured"))?,
    };
    RuntimeSinkConfig::try_from(config).map_err(io::Error::other)
}

pub async fn sync_input_plugin(
    config: &Config,
    offsets_clone: Arc<Offsets>,
    shared_output: Arc<Box<dyn DataSink + Send + Sync>>,
    execution_mode: RuntimeExecutionMode,
    source_once: bool,
) -> io::Result<()> {
    let plugin_name = config.get_pipeline_input_plugin_name();
    let runtime_version = config.get_pipeline_input_plugin_version().map_err(|err| {
        io::Error::other(format!(
            "Failed to resolve runtime input plugin version: {}",
            err
        ))
    })?;
    let resolved = resolve_runtime_plugin(
        RuntimePluginKind::DataSource,
        &plugin_name,
        runtime_version.as_deref(),
    )
    .await
    .map_err(|err| {
        io::Error::other(format!("Runtime input manifest resolution failed: {}", err))
    })?;
    sync_runtime_input_plugin(
        config,
        resolved,
        config.get_pipeline_name(),
        execution_mode,
        source_once,
        offsets_clone,
        shared_output,
    )
    .await
    .map_err(|err| io::Error::other(format!("Runtime data source sync failed: {}", err)))
}

fn compaction_dest_integrity_mismatch(
    uploaded_rows: u64,
    wal_write_rows: u64,
    deadletters: u64,
    quarantined_parts: u64,
) -> bool {
    quarantined_parts > 0 || uploaded_rows != wal_write_rows.saturating_add(deadletters)
}

#[cfg(test)]
mod wal_only_tests {
    use super::wal_only;
    use crate::helpers::configuration::Config;
    use serde_json::json;

    #[test]
    fn missing_data_sink_is_wal_only() {
        let config: Config = serde_json::from_value(json!({
            "skippr": { "workspace": "quickstart" },
            "pipelines": {
                "bikehire": { "data_source": "data_sources.sample" }
            },
            "data_sources": {
                "sample": { "S3": { "s3_bucket": "b", "s3_prefix": "p" } }
            }
        }))
        .unwrap();
        let bound = config.bind_pipeline("bikehire");
        assert!(wal_only(&bound));
    }

    #[test]
    fn present_data_sink_is_not_wal_only() {
        let config: Config = serde_json::from_value(json!({
            "skippr": { "workspace": "quickstart" },
            "pipelines": {
                "bikehire": {
                    "data_source": "data_sources.sample",
                    "data_sink": "data_sinks.warehouse"
                }
            },
            "data_sources": {
                "sample": { "S3": { "s3_bucket": "b", "s3_prefix": "p" } }
            },
            "data_sinks": {
                "warehouse": { "Stdout": {} }
            }
        }))
        .unwrap();
        let bound = config.bind_pipeline("bikehire");
        assert!(!wal_only(&bound));
    }
}

#[cfg(test)]
mod compaction_integrity_tests {
    use super::compaction_dest_integrity_mismatch;

    #[test]
    fn filter_dropped_source_rows_are_not_a_mismatch() {
        assert!(!compaction_dest_integrity_mismatch(49_995, 49_995, 0, 0));
    }

    #[test]
    fn source_decode_count_is_not_the_dest_expectation() {
        assert!(compaction_dest_integrity_mismatch(49_995, 50_000, 0, 0));
    }

    #[test]
    fn quarantined_parts_are_a_mismatch() {
        assert!(compaction_dest_integrity_mismatch(50_000, 50_000, 0, 1));
    }
}

#[cfg(test)]
mod discover_cleanup_tests {
    use super::{cleanup_discover_ingest_artifacts, cleanup_discover_local_pipeline_artifacts};
    use crate::helpers::configuration::Config;
    use crate::helpers::offsets::{Offsets, SLED_NAME};
    use serde_json::json;
    use serial_test::serial;

    #[test]
    fn discover_cleanup_does_not_reset_published_ingest() {
        let src = include_str!("engine.rs");
        let start = src
            .find("async fn cleanup_discover_ingest_artifacts")
            .expect("cleanup_discover_ingest_artifacts");
        let body = src[start..]
            .split("fn cleanup_discover_local_pipeline_artifacts")
            .next()
            .unwrap();
        assert!(
            !body.contains("reset_published_ingest"),
            "discover cleanup must not erase Closed/checkpoint rows"
        );
        assert!(body.contains("reset_pipeline_state"));
    }

    #[tokio::test]
    #[serial]
    async fn discover_cleanup_keeps_closed_and_checkpoints() {
        use crate::helpers::offsets::OffsetKey;
        use crate::plugins::cdc::{CheckpointAuthority, CheckpointEnvelope, CheckpointKind};

        let dir = tempfile::tempdir().unwrap();
        let data_root = dir.path().join("data");
        let old_wal = std::env::var("WAL_STORAGE").ok();
        Config::set_wal_storage("disk");
        let config: Config = serde_json::from_value(json!({
            "skippr": {
                "workspace": "ws",
                "tenant": "t",
                "store": { "type": "fjall" }
            },
            "pipelines": {
                "orders": {
                    "data_source": "data_sources.sample",
                    "data_dir": data_root.to_str().unwrap()
                }
            },
            "data_sources": {
                "sample": { "S3": { "s3_bucket": "b", "s3_prefix": "p/" } }
            }
        }))
        .unwrap();
        let bound = config.bind_pipeline("orders");
        let offsets = Offsets::from_memory_for_test();
        let key = OffsetKey::new("ns", "p");
        offsets.seed_published_offset(&key, 1, 2, 1, 1).unwrap();
        let envelope = CheckpointEnvelope::from_payload(
            CheckpointAuthority::AdvisoryHint,
            CheckpointKind::AdvisoryProgress,
            1,
            &b"checkpoint".to_vec(),
        )
        .unwrap();
        offsets
            .seed_published_checkpoint("ckpt", &envelope, 2)
            .unwrap();
        let result = cleanup_discover_ingest_artifacts(&bound, &offsets).await;
        if let Some(value) = old_wal {
            Config::set_wal_storage(&value);
        } else {
            std::env::remove_var("WAL_STORAGE");
            Config::set_evncache("WAL_STORAGE", "");
        }
        result.expect("discover cleanup");
        assert!(offsets.get(&key).unwrap().is_some());
        assert!(offsets.load_checkpoint_envelope("ckpt").unwrap().is_some());
    }

    #[test]
    fn discover_cleanup_keeps_sled_db_and_strips_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(SLED_NAME);
        std::fs::create_dir_all(&db).unwrap();
        std::fs::write(db.join("keep"), b"x").unwrap();
        std::fs::create_dir_all(dir.path().join("segment_buffer")).unwrap();
        cleanup_discover_local_pipeline_artifacts(dir.path().to_str().unwrap());
        assert!(db.join("keep").exists());
        assert!(!dir.path().join("segment_buffer").exists());
    }

    #[tokio::test]
    #[serial]
    async fn discover_cleanup_does_not_delete_payloads_when_reset_fails() {
        let dir = tempfile::tempdir().unwrap();
        let data_root = dir.path().join("data");
        let old_wal = std::env::var("WAL_STORAGE").ok();
        Config::set_wal_storage("disk");
        let config: Config = serde_json::from_value(json!({
            "skippr": {
                "workspace": "ws",
                "tenant": "t",
                "store": { "type": "fjall" }
            },
            "pipelines": {
                "orders": {
                    "data_source": "data_sources.sample",
                    "data_dir": data_root.to_str().unwrap()
                }
            },
            "data_sources": {
                "sample": { "S3": { "s3_bucket": "b", "s3_prefix": "p/" } }
            }
        }))
        .unwrap();
        let bound = config.bind_pipeline("orders");
        let data_dir = bound.try_data_dir().unwrap();
        let payload = std::path::Path::new(&data_dir)
            .join("segment_buffer")
            .join("keep.seg");
        std::fs::create_dir_all(payload.parent().unwrap()).unwrap();
        std::fs::write(&payload, b"owned").unwrap();
        let offsets =
            Offsets::from_store_for_test(crate::helpers::offset_store::memory_offset_store());
        let result = cleanup_discover_ingest_artifacts(&bound, &offsets).await;
        if let Some(value) = old_wal {
            Config::set_wal_storage(&value);
        } else {
            std::env::remove_var("WAL_STORAGE");
            Config::set_evncache("WAL_STORAGE", "");
        }
        let err = result.expect_err("reset failure must fail closed");
        assert!(
            err.contains("Skippr Store") || err.contains("WAL catalog"),
            "{err}"
        );
        assert!(
            payload.exists(),
            "payloads must outlive a failed catalog reset"
        );
    }
}

#[cfg(test)]
mod observability_tests {
    use super::*;
    use crate::discover::SkipprDataType;

    #[test]
    fn schema_diff_reports_added_and_changed_fields() {
        let mut before = Metadata::new().unwrap();
        before.set_field("id", Metadata::new_with_type(SkipprDataType::String, "id"));
        before.set_field(
            "amount",
            Metadata::new_with_type(SkipprDataType::Long, "amount"),
        );

        let mut after = Metadata::new().unwrap();
        after.set_field("id", Metadata::new_with_type(SkipprDataType::String, "id"));
        after.set_field(
            "amount",
            Metadata::new_with_type(SkipprDataType::Double, "amount"),
        );
        after.set_field(
            "created_at",
            Metadata::new_with_type(SkipprDataType::Date, "created_at"),
        );

        let diff = schema_diff_json(Some(&before), &after);

        assert!(schema_diff_has_changes(&diff));
        assert_eq!(
            diff.get("added")
                .and_then(Value::as_array)
                .and_then(|items| items.first())
                .and_then(Value::as_str),
            Some("created_at")
        );
        assert_eq!(
            diff.get("changed")
                .and_then(Value::as_array)
                .and_then(|items| items.first())
                .and_then(|item| item.get("name"))
                .and_then(Value::as_str),
            Some("amount")
        );
    }
}

#[cfg(test)]
mod output_router_capability_tests {
    use super::*;
    use crate::plugins::cdc::sink_capabilities;
    use crate::plugins::DataSink;
    use async_trait::async_trait;
    use datafusion::execution::SendableRecordBatchStream;
    use std::collections::HashMap;
    use std::sync::Arc;

    struct StubSink(&'static crate::plugins::cdc::SinkCapability);

    #[async_trait]
    impl DataSink for StubSink {
        async fn sync(
            &self,
            _stream: SendableRecordBatchStream,
            _filename: String,
            _cdc_ctx: Option<&crate::plugins::cdc::SyncContext>,
        ) -> Result<(), std::io::Error> {
            Ok(())
        }

        async fn sync_grouped(
            &self,
            mut reader: crate::plugins::GroupedBatchReader,
            _ctx: crate::plugins::GroupedSinkWriteContext<'_>,
        ) -> Result<crate::plugins::SinkWriteOutcome, std::io::Error> {
            while let Some(_chunk) = reader.next_chunk().await? {}
            Ok(crate::plugins::SinkWriteOutcome::Applied)
        }

        async fn sync_bytes(
            &self,
            _body: Vec<u8>,
            _rows: u64,
            _ctx: crate::plugins::SinkWriteContext<'_>,
        ) -> Result<crate::plugins::SinkWriteOutcome, std::io::Error> {
            Ok(crate::plugins::SinkWriteOutcome::Applied)
        }

        fn capability(&self) -> &'static crate::plugins::cdc::SinkCapability {
            self.0
        }
    }

    fn boxed_sink(
        cap: &'static crate::plugins::cdc::SinkCapability,
    ) -> Arc<dyn DataSink + Send + Sync> {
        Arc::new(StubSink(cap))
    }

    #[test]
    fn capability_for_sink_ref_is_strict_per_registered_sink() {
        let primary = "data_sinks.ds_datalake".to_string();
        let mut sinks = HashMap::new();
        sinks.insert(primary.clone(), boxed_sink(&sink_capabilities::SKIPPRLAKE));
        sinks.insert(
            "deadletter_sinks.ds_deadletters".to_string(),
            boxed_sink(&sink_capabilities::ATHENA),
        );
        let router = OutputRouter {
            primary_sink_ref: primary,
            sinks,
        };

        assert_eq!(
            router
                .capability_for_sink_ref("data_sinks.ds_datalake")
                .map(|cap| cap.name),
            Some("SkipprLake")
        );
        assert_eq!(
            router
                .capability_for_sink_ref("deadletter_sinks.ds_deadletters")
                .map(|cap| cap.name),
            Some("Athena")
        );
        assert!(router.capability_for_sink_ref("unknown_sink").is_none());
    }

    #[test]
    fn empty_sink_ref_maps_to_primary() {
        let primary = "data_sinks.ds_datalake".to_string();
        let mut sinks = HashMap::new();
        sinks.insert(primary.clone(), boxed_sink(&sink_capabilities::SKIPPRLAKE));
        let router = OutputRouter {
            primary_sink_ref: primary,
            sinks,
        };
        assert_eq!(
            router.capability_for_sink_ref("").map(|cap| cap.name),
            Some("SkipprLake")
        );
    }

    #[tokio::test]
    async fn sync_bytes_forwards_to_registered_sink() {
        let primary = "data_sinks.file".to_string();
        let mut sinks = HashMap::new();
        sinks.insert(primary.clone(), boxed_sink(&sink_capabilities::FILE));
        let router = OutputRouter {
            primary_sink_ref: primary,
            sinks,
        };
        let ctx = crate::plugins::SinkWriteContext {
            filename: "namespace=events".to_string(),
            compaction_id: "c1".to_string(),
            idempotency_key: "c1".to_string(),
            wal_refs: Vec::new(),
            write_semantics:
                crate::buffer::compaction_transaction::SinkWriteSemantics::IdempotentAtLeastOnce,
            schema_fingerprint: crate::pipeline_type::COPY_WAL_FINGERPRINT.to_string(),
            cdc_ctx: None,
            source_contract: None,
            sync_phase: crate::plugins::cdc::SyncPhase::LiveCdc,
        };
        let outcome = router
            .sync_bytes(b"{\"id\":1}\n".to_vec(), 1, ctx)
            .await
            .unwrap();
        assert_eq!(outcome, crate::plugins::SinkWriteOutcome::Applied);
    }
}

#[cfg(test)]
mod runtime_schema_persist_tests {
    use super::{pipeline_metadata_with_runtime_schema, METADATA};
    use crate::discover::{Metadata, OutputMetadata, PipelineMetadata, SkipprDataType};
    use crate::helpers::configuration::Config;
    use crate::runtime_plugins::protocol::RuntimeSchemaState;
    use crate::runtime_plugins::schema_state::{
        apply_runtime_source_schema_state, clear_runtime_source_schema_state,
    };
    use serial_test::serial;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn root_record_with_field(field_name: &str, field_type: SkipprDataType) -> Metadata {
        let mut root = Metadata::new_with_type(SkipprDataType::Record, "");
        root.fields.insert(
            field_name.to_string(),
            Metadata::new_with_type(field_type, field_name),
        );
        root
    }

    #[test]
    #[serial]
    fn empty_skippr_metadata_picks_up_arrow_ipc_runtime_namespaces() {
        let _guard = crate::metadata_test_lock();
        METADATA.store(Arc::new(PipelineMetadata::new(&Config::new())));
        clear_runtime_source_schema_state();
        let output = OutputMetadata::from_metadata(&root_record_with_field(
            "l_quantity",
            SkipprDataType::Double,
        ));
        apply_runtime_source_schema_state(
            &Config::new(),
            RuntimeSchemaState {
                version: 1,
                namespaces: BTreeMap::from([("lineitem".to_string(), output)]),
                namespace_versions: BTreeMap::from([("lineitem".to_string(), 1)]),
            },
        )
        .unwrap();
        let merged = pipeline_metadata_with_runtime_schema(
            &PipelineMetadata::new(&Config::new()),
            &Config::new(),
        )
        .unwrap();
        assert!(
            merged.metadata.contains_key("lineitem"),
            "TPC File parquet Arrow IPC must persist lineitem so skipprd query can register lineitem.lineitem"
        );
        assert!(merged.metadata["lineitem"]
            .fields
            .contains_key("l_quantity"));
        clear_runtime_source_schema_state();
        METADATA.store(Arc::new(PipelineMetadata::new(&Config::new())));
    }

    #[test]
    fn sync_complete_persists_runtime_schema_before_returning() {
        let src = include_str!("engine.rs");
        let before_complete = src
            .split("info!(\"Pipeline sync complete\")")
            .next()
            .unwrap();
        let tail = &before_complete[before_complete.len().saturating_sub(1500)..];
        assert!(
            tail.contains("pipeline_metadata_with_runtime_schema"),
            "sync must persist Arrow IPC runtime namespaces before Pipeline sync complete"
        );
        assert!(tail.contains("set_metadata"));
    }
}
