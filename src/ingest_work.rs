use crate::buffer::BufferChunker;
use crate::discover::{
    AnalyseSchema, Metadata, PipelineMetadata, SchemaUpdate, NUM_ANALYSED_RECORDS,
};
use crate::helpers::configuration::Config;
use crate::helpers::offsets::{OffsetKey, OffsetValue, Offsets};
use crate::helpers::{Helpers, IngestTransformSnapshot};
use crate::ingest::deny::{failure_code_from_error, ARRAY_MIXED_TYPES};
use crate::ingest::ingest::ingest;
use crate::runtime_plugins::protocol::{RuntimeExecutionMode, RuntimeRawIngestBatch};
use crate::runtime_plugins::schema_state::bump_pipeline_schema_version;
use crate::serdes::decode::{decode_ingest, DecodedIngest};
use crate::serdes::input_format::InputFormat;
use crate::serdes::ndjson_fast::NdjsonLineParser;
use crate::{
    data_dir_ingest_paused, record_data_dir_capacity_error, set_data_dir_ingest_paused,
    ARROW_SCHEMA, ARROW_SCHEMA_VERSION, METADATA, RUNNING,
};
use dashmap::DashMap;
use std::sync::atomic::AtomicBool;
// Per-namespace schema readiness flag to eliminate first-batch races
static SCHEMA_READY: once_cell::sync::Lazy<DashMap<String, AtomicBool>> =
    once_cell::sync::Lazy::new(|| DashMap::new());
static SCHEMA_PREP_LOCKS: once_cell::sync::Lazy<DashMap<String, Arc<std::sync::Mutex<()>>>> =
    once_cell::sync::Lazy::new(|| DashMap::new());
// Single-flight guard for metadata evolution per namespace
static EVOLUTION_LOCKS: once_cell::sync::Lazy<DashMap<String, Arc<tokio::sync::Mutex<()>>>> =
    once_cell::sync::Lazy::new(|| DashMap::new());
static DISCOVERY_COMPLETE: once_cell::sync::Lazy<AtomicBool> =
    once_cell::sync::Lazy::new(|| AtomicBool::new(false));
static DATA_DIR_INGEST_PAUSE_LAST_LOG_SECS: once_cell::sync::Lazy<AtomicU64> =
    once_cell::sync::Lazy::new(|| AtomicU64::new(0));
static DATA_DIR_MIN_FREE_TUNE_LOGGED: AtomicBool = AtomicBool::new(false);
use crate::metrics::counters as metrics_hot;
use crate::metrics::ingest_profile;
// Bounded concurrency for background metadata writes and Glue schema syncs
const METADATA_WRITE_PERMITS: u32 = 2;
static METADATA_WRITE_SEM: once_cell::sync::Lazy<Arc<tokio::sync::Semaphore>> =
    once_cell::sync::Lazy::new(|| {
        Arc::new(tokio::sync::Semaphore::new(METADATA_WRITE_PERMITS as usize))
    });

/// Held by ALTER while it reads and persists pipeline metadata: waits out
/// detached evolve persists and blocks new ones until dropped.
pub(crate) async fn exclusive_metadata_writes() -> tokio::sync::SemaphorePermit<'static> {
    let sem: &'static tokio::sync::Semaphore = &METADATA_WRITE_SEM;
    match sem.acquire_many(METADATA_WRITE_PERMITS).await {
        Ok(permit) => permit,
        Err(_) => unreachable!("METADATA_WRITE_SEM is never closed"),
    }
}
pub(crate) static INGEST_RT: once_cell::sync::Lazy<runtime::Runtime> =
    once_cell::sync::Lazy::new(|| {
        runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .thread_name("skipprd-ingest-rt")
            .build()
            .expect("shared ingest runtime")
    });

use once_cell::sync::Lazy;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};

use std::io::BufRead as _;

use std::process::exit;
use std::string::ToString;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};
use threadpool::ThreadPool;
extern crate num_cpus;
use std::sync::atomic::Ordering::AcqRel;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
// use dashmap::{DashMap};

use crate::buffer::ingest_buffer::{Buffers, IngestBufferBatch, IngestRecord};
use crate::buffer::segment_file::{CopyPart, WalPayload};
use crate::discover::evolution::{infer_specs_for_record, EvolutionProposal};
use crate::ingest::exact_arrow::{
    append_row_to_exact_partition, resolve_cached_exact_plan, ExactArrowPartition, ExactArrowPlan,
};
use crate::ingest::fast_ingest::{
    create_default_nested_message, fast_path_ingest, DEFAULT_NESTED_MESSAGE,
};
use crate::ingest::record_types::{NormalizedRecord, SourceRecord};
use crate::serdes::copy::CopyWalRecord;
// use crate::converters::skippr_avro::convert_skippr_to_avro_field_types;

use crate::converters::skippr_arrow::convert_skippr_to_arrow;
use crate::plugins::DataSink;
use arrow::compute::concat_batches;
use arrow::error::ArrowError;
use arrow::json::ReaderBuilder as ArrowJsonReaderBuilder;
use arrow::record_batch::RecordBatch;
use arrow_schema::SchemaRef;
use std::panic::AssertUnwindSafe;
use tokio::runtime;
use tokio::sync::{mpsc, oneshot};
// wal_accumulator removed

// Single-threaded slow-ingest queue to serialize metadata evolution and value coercion
#[derive(Debug, Clone)]
struct SlowIngestError {
    code: String,
    message: String,
}

impl std::fmt::Display for SlowIngestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

#[derive(Debug)]
struct SlowIngestTask {
    namespace: String,
    record: SourceRecord,
    flatten: bool,
    resp_tx: oneshot::Sender<Result<Value, SlowIngestError>>,
}

static SLOW_INGEST_TX: once_cell::sync::OnceCell<mpsc::Sender<SlowIngestTask>> =
    once_cell::sync::OnceCell::new();

enum MonitorMsg {
    Completed(u64),
    Stop,
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
        .unwrap_or_else(|| "unknown panic".to_string())
}

/// Create an ingest thread pool, backing off thread count when the OS returns EAGAIN.
fn build_ingest_thread_pool(requested: usize) -> (ThreadPool, usize) {
    let requested = requested.max(1);
    let mut threads = requested;
    loop {
        match std::panic::catch_unwind(|| {
            threadpool::Builder::new()
                .num_threads(threads)
                .thread_name("skipprd-ingest".to_string())
                .build()
        }) {
            Ok(pool) => {
                if threads != requested {
                    warn!(
                        "Reduced ingest thread pool from {requested} to {threads} after thread spawn failure (EAGAIN)"
                    );
                }
                return (pool, threads);
            }
            Err(_) => {
                if threads <= 1 {
                    panic!(
                        "Failed to create ingest thread pool even with 1 thread (os error 11 / EAGAIN)"
                    );
                }
                threads = (threads / 2).max(1);
            }
        }
    }
}

/// Persist a backward-compatible evolution, then install dest Arrow.
///
/// Compact reads that Arrow version and sends `InstallSchemaDelta`. The data
/// sink adds the new fields, then writes the file. A failed store commit
/// leaves `METADATA` and dest Arrow on the previous schema.
pub(crate) async fn publish_evolved_namespace(
    config: &Config,
    namespace: &str,
    metadata: &PipelineMetadata,
) -> Result<(), String> {
    Ingest::published_arrow_schema(config, metadata, namespace).map_err(|err| err.to_string())?;
    let _permit = METADATA_WRITE_SEM.acquire().await;
    config.set_metadata(metadata, false).await?;
    METADATA.store(Arc::new(metadata.clone()));
    Ingest::prepare_arrow_schema_with_metadata(config, namespace, metadata)
        .map_err(|err| err.to_string())?;
    Ok(())
}

fn ensure_slow_ingest_worker(config: &Config) {
    if SLOW_INGEST_TX.get().is_some() {
        return;
    }
    let (tx, mut rx) = mpsc::channel::<SlowIngestTask>(10_000);
    let _ = SLOW_INGEST_TX.set(tx);
    let worker_config = config.clone();
    // Spawn single worker
    let worker = async move {
        while let Some(task) = rx.recv().await {
            // Serialize evolution: take per-namespace lock to reduce contention
            let ns_lock = EVOLUTION_LOCKS
                .entry(task.namespace.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone();
            let _guard = ns_lock.lock().await;
            // Evolve against global METADATA snapshot.  If the namespace
            // doesn't exist yet we create it here (single-threaded) so that
            // the read-then-write from multiple ingest threads can never
            // regress already-evolved metadata.
            let mut md_local = METADATA.load().as_ref().clone();
            if !md_local.metadata.contains_key(&task.namespace) {
                info!("Discovered new namespace: {}", task.namespace);
                md_local
                    .metadata
                    .insert(task.namespace.clone(), Metadata::new().unwrap());
            }
            let mut updated = SchemaUpdate::Unchanged;
            let mut payload = task.record.inner().clone();
            if let Some(ns_meta) = md_local.metadata.get(&task.namespace) {
                match md_local.output(&task.namespace) {
                    Ok(output) => {
                        if let Some(obj) = payload.as_object_mut() {
                            if let Err(err) =
                                crate::discover::schema_alter::IngestKeys::new(ns_meta, &output)
                                    .rewrite(obj)
                            {
                                let _ = task.resp_tx.send(Err(SlowIngestError {
                                    code: "INGEST_KEY".to_string(),
                                    message: err.to_string(),
                                }));
                                continue;
                            }
                        }
                    }
                    Err(err) => {
                        let _ = task.resp_tx.send(Err(SlowIngestError {
                            code: "INGEST_KEY".to_string(),
                            message: err.to_string(),
                        }));
                        continue;
                    }
                }
            }
            let ingest_result = match std::panic::catch_unwind(AssertUnwindSafe(|| {
                if let Some(ns_meta) = md_local.metadata.get_mut(&task.namespace) {
                    ingest(
                        &worker_config,
                        &payload,
                        &mut ns_meta.fields,
                        &task.namespace,
                        &mut updated,
                        task.flatten,
                    )
                } else {
                    Err(format!("No metadata for namespace {}", task.namespace).into())
                }
            })) {
                Ok(Ok(v)) => Ok(v),
                Ok(Err(e)) => Err(slow_ingest_error_from_boxed(&task.namespace, e)),
                Err(payload) => Err(SlowIngestError {
                    code: "EVOLUTION_SLOW_PATH".to_string(),
                    message: slow_ingest_panic_error(&task.namespace, &panic_payload(&payload)),
                }),
            };

            let result = match ingest_result {
                Ok(v) => {
                    if updated.is_evolved() {
                        match md_local.normalize_namespace(&task.namespace) {
                            Ok(_) => {
                                match publish_evolved_namespace(
                                    &worker_config,
                                    &task.namespace,
                                    &md_local,
                                )
                                .await
                                {
                                    Ok(()) => Ok(v),
                                    Err(err) => {
                                        Err(slow_ingest_evolution_error(&task.namespace, &err))
                                    }
                                }
                            }
                            Err(err) => Err(slow_ingest_evolution_error(&task.namespace, &err)),
                        }
                    } else {
                        Ok(v)
                    }
                }
                Err(err) => Err(err),
            };
            let _ = task.resp_tx.send(result);
        }
    };
    let handle = runtime::Handle::try_current()
        .expect("slow_ingest_worker must be started inside a tokio runtime");
    handle.spawn(worker);
}

fn py_loads_admitted(
    config: &crate::helpers::configuration::Config,
    offsets: &Offsets,
) -> Result<Vec<crate::compute::PyLoad>, String> {
    let loads = crate::compute::py_loads(config)?;
    if loads.is_empty() {
        return Ok(loads);
    }
    let store = offsets.open_stream_state()?;
    let key =
        crate::compute::journal_key(&config.get_workspace_name(), &config.get_pipeline_name())?;
    let log = crate::compute::load_journal(store.as_ref(), &key)?;
    crate::compute::assert_py_matches_journal(&config.get_pipeline_name(), &loads, &log)?;
    Ok(loads)
}

fn copy_record_text(record: &CopyWalRecord) -> String {
    if let Some(bytes) = &record.identity {
        String::from_utf8_lossy(bytes).trim_end().to_string()
    } else {
        record.value.to_string()
    }
}

fn apply_copy_python(
    loads: &[crate::compute::PyLoad],
    records: Vec<CopyWalRecord>,
) -> Result<(Vec<CopyWalRecord>, Vec<(CopyWalRecord, String)>), String> {
    if loads.is_empty() {
        return Ok((records, Vec::new()));
    }
    let mut values = Vec::with_capacity(records.len());
    for record in &records {
        values.push(record.decoded_value().map_err(|err| err.to_string())?);
    }
    let outs = crate::compute::apply_py_records(loads, values)?;
    if outs.len() != records.len() {
        return Err(format!(
            "python compute returned {} results for {} records",
            outs.len(),
            records.len()
        ));
    }
    let mut ok = Vec::new();
    let mut failed = Vec::new();
    for (record, out) in records.into_iter().zip(outs) {
        match out {
            Ok(value) => {
                ok.push(CopyWalRecord::from_transformed(value).map_err(|err| err.to_string())?)
            }
            Err(err) => failed.push((record, err)),
        }
    }
    Ok((ok, failed))
}

fn merge_inject_fields(record: &mut Value, fields: &std::collections::BTreeMap<String, Value>) {
    if fields.is_empty() {
        return;
    }
    if let Some(obj) = record.as_object_mut() {
        for (key, value) in fields {
            let insert = match obj.get(key) {
                None => true,
                Some(existing) => {
                    existing.is_null() || matches!(existing.as_str(), Some(s) if s.is_empty())
                }
            };
            if insert {
                obj.insert(key.clone(), value.clone());
            }
        }
    }
}

/// Inject configured fields, then parse event time. Arrow ingest injects first;
/// the JSON CDC path must do the same so `inject_fields` can supply a time.
fn json_record_event_time(
    record: &mut Value,
    inject: &std::collections::BTreeMap<String, Value>,
    time_fields: &str,
    skip_time_parse: bool,
) -> Option<i64> {
    merge_inject_fields(record, inject);
    if skip_time_parse {
        None
    } else {
        Helpers::parse_time_field_with_fields(record, time_fields)
    }
}

fn inject_fields_into_record_batch(
    batch: arrow::record_batch::RecordBatch,
    fields: &std::collections::BTreeMap<String, Value>,
) -> Result<arrow::record_batch::RecordBatch, String> {
    if fields.is_empty() {
        return Ok(batch);
    }
    let n = batch.num_rows();
    let mut schema_fields: Vec<std::sync::Arc<arrow::datatypes::Field>> =
        batch.schema().fields().iter().cloned().collect();
    let mut columns = batch.columns().to_vec();
    for (name, value) in fields {
        if batch.schema().index_of(name).is_ok() {
            continue;
        }
        let data_type = crate::runtime_plugins::schema_state::inject_json_data_type(name, value)?;
        let (arrow_type, column) = match data_type {
            crate::discover::SkipprDataType::String => {
                let text = value.as_str().unwrap_or("").to_string();
                (
                    arrow::datatypes::DataType::Utf8,
                    std::sync::Arc::new(arrow::array::StringArray::from(vec![text; n]))
                        as arrow::array::ArrayRef,
                )
            }
            crate::discover::SkipprDataType::Double => {
                let number = value
                    .as_f64()
                    .ok_or_else(|| format!("inject field '{name}' is not a finite number"))?;
                (
                    arrow::datatypes::DataType::Float64,
                    std::sync::Arc::new(arrow::array::Float64Array::from(vec![number; n]))
                        as arrow::array::ArrayRef,
                )
            }
            crate::discover::SkipprDataType::Boolean => {
                let flag = value
                    .as_bool()
                    .ok_or_else(|| format!("inject field '{name}' is not a boolean"))?;
                (
                    arrow::datatypes::DataType::Boolean,
                    std::sync::Arc::new(arrow::array::BooleanArray::from(vec![flag; n]))
                        as arrow::array::ArrayRef,
                )
            }
            other => {
                return Err(format!(
                    "inject field '{name}' type {} has no ingest Arrow mapping",
                    other.as_str()
                ))
            }
        };
        schema_fields.push(std::sync::Arc::new(arrow::datatypes::Field::new(
            name, arrow_type, true,
        )));
        columns.push(column);
    }
    let schema = std::sync::Arc::new(arrow::datatypes::Schema::new(schema_fields));
    arrow::record_batch::RecordBatch::try_new(schema, columns).map_err(|err| err.to_string())
}

const EMPTY_PARTITION: &str = "";

fn ndjson_object_stream_eligible(
    config: &Config,
    format: InputFormat,
    payload: &str,
    entity_field_dot: &str,
    is_cdc_batch: bool,
) -> bool {
    format == InputFormat::Json
        && !config.get_enable_single_quote_parsing()
        && !config.get_enable_unicode_parsing()
        && entity_field_dot.is_empty()
        && !is_cdc_batch
        && {
            let trimmed = payload.trim();
            trimmed.contains('\n') && !trimmed.starts_with('[')
        }
}

enum IngestFlattenItem {
    Row {
        line: u64,
        value: Value,
    },
    NotObject {
        line: String,
        offset_pos: u64,
    },
    ParseError {
        line: String,
        offset_pos: u64,
        error: String,
    },
}

struct IngestFlattenIter<'a> {
    source: IngestFlattenSource<'a>,
    logical_line: u64,
    queue: VecDeque<Value>,
    ndjson_parser: NdjsonLineParser,
}

enum IngestFlattenSource<'a> {
    Buffered(std::vec::IntoIter<Value>),
    Ndjson(std::str::Lines<'a>),
}

impl<'a> IngestFlattenIter<'a> {
    fn from_decoded(records: Vec<Value>) -> Self {
        Self {
            source: IngestFlattenSource::Buffered(records.into_iter()),
            logical_line: 0,
            queue: VecDeque::new(),
            ndjson_parser: NdjsonLineParser::new(),
        }
    }

    fn from_ndjson(payload: &'a str) -> Self {
        Self {
            source: IngestFlattenSource::Ndjson(payload.lines()),
            logical_line: 0,
            queue: VecDeque::new(),
            ndjson_parser: NdjsonLineParser::new(),
        }
    }
}

impl Iterator for IngestFlattenIter<'_> {
    type Item = IngestFlattenItem;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(value) = self.queue.pop_front() {
                self.logical_line += 1;
                return Some(IngestFlattenItem::Row {
                    line: self.logical_line,
                    value,
                });
            }

            match &mut self.source {
                IngestFlattenSource::Buffered(iter) => {
                    let record = iter.next()?;
                    self.logical_line += 1;
                    match record {
                        Value::Object(_) => {
                            return Some(IngestFlattenItem::Row {
                                line: self.logical_line,
                                value: record,
                            });
                        }
                        Value::Array(values) => {
                            self.queue.extend(values);
                            self.logical_line -= 1;
                        }
                        _ => {
                            return Some(IngestFlattenItem::NotObject {
                                line: record.to_string(),
                                offset_pos: self.logical_line,
                            });
                        }
                    }
                }
                IngestFlattenSource::Ndjson(lines) => {
                    let line = lines.next()?;
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    self.logical_line += 1;
                    let parse_started = Instant::now();
                    match self.ndjson_parser.parse_value(trimmed) {
                        Ok(value) => match value {
                            Value::Object(_) => {
                                ingest_profile::add_decode_ns(
                                    parse_started.elapsed().as_nanos() as u64
                                );
                                return Some(IngestFlattenItem::Row {
                                    line: self.logical_line,
                                    value,
                                });
                            }
                            Value::Array(values) => {
                                ingest_profile::add_decode_ns(
                                    parse_started.elapsed().as_nanos() as u64
                                );
                                self.queue.extend(values);
                                self.logical_line -= 1;
                            }
                            _ => {
                                ingest_profile::add_decode_ns(
                                    parse_started.elapsed().as_nanos() as u64
                                );
                                return Some(IngestFlattenItem::NotObject {
                                    line: trimmed.to_string(),
                                    offset_pos: self.logical_line,
                                });
                            }
                        },
                        Err(err) => {
                            ingest_profile::add_decode_ns(parse_started.elapsed().as_nanos() as u64);
                            return Some(IngestFlattenItem::ParseError {
                                line: trimmed.to_string(),
                                offset_pos: self.logical_line,
                                error: err.to_string(),
                            });
                        }
                    }
                }
            }
        }
    }
}

fn count_logical_ingest_records(records: &[Value]) -> usize {
    let mut count = 0usize;
    for record in records {
        match record {
            Value::Object(_) => count += 1,
            Value::Array(values) => count += values.len(),
            _ => count += 1,
        }
    }
    count
}

fn slow_ingest_blocking(
    config: &Config,
    namespace: &str,
    record: &SourceRecord,
    flatten: bool,
) -> Result<Value, SlowIngestError> {
    ensure_slow_ingest_worker(config);
    let tx = SLOW_INGEST_TX
        .get()
        .expect("slow ingest channel unavailable")
        .clone();
    let (resp_tx, resp_rx) = oneshot::channel();
    let task = SlowIngestTask {
        namespace: namespace.to_string(),
        record: record.clone(),
        flatten,
        resp_tx,
    };
    if let Err(_e) = tx.blocking_send(task) {
        return Err(slow_ingest_channel_closed_error(namespace));
    }
    resp_rx
        .blocking_recv()
        .unwrap_or_else(|_| Err(slow_ingest_response_dropped_error(namespace)))
}

fn slow_ingest_channel_closed_error(ns: &str) -> SlowIngestError {
    SlowIngestError {
        code: "EVOLUTION_SLOW_PATH".to_string(),
        message: format!(
            "Slow ingest: worker channel closed ns={ns} (worker exited); record not evolved"
        ),
    }
}

fn slow_ingest_response_dropped_error(ns: &str) -> SlowIngestError {
    SlowIngestError {
        code: "EVOLUTION_SLOW_PATH".to_string(),
        message: format!("Slow ingest: worker dropped response ns={ns}"),
    }
}

fn slow_ingest_panic_error(ns: &str, payload: &str) -> String {
    format!("Slow ingest: worker panicked ns={ns}: {payload}")
}

fn slow_ingest_evolution_error(ns: &str, err: &str) -> SlowIngestError {
    SlowIngestError {
        code: "EVOLUTION_SLOW_PATH".to_string(),
        message: format!("Slow ingest ns={ns}: {err}"),
    }
}

fn slow_ingest_error_from_boxed(ns: &str, err: Box<dyn std::error::Error>) -> SlowIngestError {
    let (code, message) = failure_code_from_error(err.as_ref());
    if code == ARRAY_MIXED_TYPES {
        SlowIngestError {
            code: code.to_string(),
            message,
        }
    } else {
        SlowIngestError {
            code: code.to_string(),
            message: format!("Slow ingest ns={ns}: {message}"),
        }
    }
}

fn panic_payload(payload: &Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string())
}

use crate::ingest::deadletter::{self, DeadletterRecord};

fn partition_key_for_record(
    primary_sink_ref: &str,
    ns: &str,
    part: &str,
    time_b: &Option<i64>,
    schema_hash: &SchemaHash,
) -> IngestPartitionKey {
    (
        primary_sink_ref.to_string(),
        ns.to_string(),
        part.to_string(),
        time_b.clone(),
        schema_hash.hash.clone(),
    )
}

fn ensure_partition_buffer_entry<'a>(
    buf: &'a mut HashMap<IngestPartitionKey, IngestBufferBatch>,
    key: &IngestPartitionKey,
    insert_with: impl FnOnce() -> IngestBufferBatch,
) -> &'a mut IngestBufferBatch {
    if !buf.contains_key(key) {
        buf.insert(key.clone(), insert_with());
    }
    buf.get_mut(key).expect("partition buffer entry")
}

fn update_partition_offset(entry: &mut IngestBufferBatch, ok: &OffsetKey, pos: u64) {
    match entry.offsets.get_mut(ok) {
        Some(existing) => *existing = (*existing).max(pos),
        None => {
            entry.offsets.insert(ok.clone(), pos);
        }
    }
}

fn take_cdc_sidecar(
    attached: Option<Vec<crate::plugins::cdc::WalRowMeta>>,
    leftover: Option<Vec<crate::plugins::cdc::WalRowMeta>>,
) -> Option<Vec<crate::plugins::cdc::WalRowMeta>> {
    attached.or(leftover)
}

fn push_cdc_row_meta(
    cdc_row_buf: &mut HashMap<IngestPartitionKey, Vec<crate::plugins::cdc::WalRowMeta>>,
    key: &IngestPartitionKey,
    meta: crate::plugins::cdc::WalRowMeta,
) {
    if let Some(rows) = cdc_row_buf.get_mut(key) {
        rows.push(meta);
    } else {
        cdc_row_buf.insert(key.clone(), vec![meta]);
    }
}

fn track_partition_offset_with_key(
    buf: &mut HashMap<IngestPartitionKey, IngestBufferBatch>,
    primary_sink_ref: &str,
    key: &IngestPartitionKey,
    schema_hash: &SchemaHash,
    ns: &str,
    part: &str,
    time_b: &Option<i64>,
    ok: &OffsetKey,
    pos: u64,
    cdc_meta: Option<crate::plugins::cdc::WalRowMeta>,
    cdc_row_buf: &mut HashMap<IngestPartitionKey, Vec<crate::plugins::cdc::WalRowMeta>>,
) {
    let buffer_started = Instant::now();
    let entry = ensure_partition_buffer_entry(buf, key, || IngestBufferBatch {
        offsets: HashMap::new(),
        sink_ref: primary_sink_ref.to_string(),
        _namespace: ns.to_string(),
        _partition: part.to_string(),
        _time: time_b.clone(),
        _schema_fingerprint: String::new(),
        schema: schema_hash.schema.clone(),
        payload: crate::buffer::segment_file::WalPayload::Arrow(Vec::new()),
        cdc_rows: None,
        checkpoint_update: None,
    });
    update_partition_offset(entry, ok, pos);
    if let Some(meta) = cdc_meta {
        push_cdc_row_meta(cdc_row_buf, key, meta);
    }
    ingest_profile::add_buffer_offset_ns(buffer_started.elapsed().as_nanos() as u64);
}

fn track_partition_offset_with_schema(
    buf: &mut HashMap<IngestPartitionKey, IngestBufferBatch>,
    primary_sink_ref: &str,
    schema_hash: &SchemaHash,
    ns: &str,
    part: &str,
    time_b: &Option<i64>,
    ok: &OffsetKey,
    pos: u64,
    cdc_meta: Option<crate::plugins::cdc::WalRowMeta>,
    cdc_row_buf: &mut HashMap<IngestPartitionKey, Vec<crate::plugins::cdc::WalRowMeta>>,
) -> IngestPartitionKey {
    let buffer_started = Instant::now();
    let key = partition_key_for_record(primary_sink_ref, ns, part, time_b, schema_hash);
    let entry = ensure_partition_buffer_entry(buf, &key, || IngestBufferBatch {
        offsets: HashMap::new(),
        sink_ref: primary_sink_ref.to_string(),
        _namespace: ns.to_string(),
        _partition: part.to_string(),
        _time: time_b.clone(),
        _schema_fingerprint: String::new(),
        schema: schema_hash.schema.clone(),
        payload: crate::buffer::segment_file::WalPayload::Arrow(Vec::new()),
        cdc_rows: None,
        checkpoint_update: None,
    });
    update_partition_offset(entry, ok, pos);
    if let Some(meta) = cdc_meta {
        push_cdc_row_meta(cdc_row_buf, &key, meta);
    }
    ingest_profile::add_buffer_offset_ns(buffer_started.elapsed().as_nanos() as u64);
    key
}

fn track_partition_offset(
    config: &Config,
    buf: &mut HashMap<IngestPartitionKey, IngestBufferBatch>,
    primary_sink_ref: &str,
    schema_hash_cache: &mut HashMap<String, SchemaHash>,
    ns: &str,
    part: &str,
    time_b: &Option<i64>,
    ok: &OffsetKey,
    pos: u64,
    cdc_meta: Option<crate::plugins::cdc::WalRowMeta>,
    cdc_row_buf: &mut HashMap<IngestPartitionKey, Vec<crate::plugins::cdc::WalRowMeta>>,
) -> IngestPartitionKey {
    let schema_hash = resolve_partition_schema(config, ns, schema_hash_cache);
    track_partition_offset_with_schema(
        buf,
        primary_sink_ref,
        &schema_hash,
        ns,
        part,
        time_b,
        ok,
        pos,
        cdc_meta,
        cdc_row_buf,
    )
}

fn enqueue_legacy_record(
    config: &Config,
    buf: &mut HashMap<IngestPartitionKey, IngestBufferBatch>,
    raw_values: &mut HashMap<IngestPartitionKey, Vec<IngestRecord>>,
    cdc_row_buf: &mut HashMap<IngestPartitionKey, Vec<crate::plugins::cdc::WalRowMeta>>,
    schema_hash_cache: &mut HashMap<String, SchemaHash>,
    primary_sink_ref: &str,
    ns: &str,
    part: &str,
    time_b: &Option<i64>,
    source: SourceRecord,
    normalized: NormalizedRecord,
    ok: &OffsetKey,
    pos: u64,
    cdc_meta: Option<crate::plugins::cdc::WalRowMeta>,
) {
    let key = track_partition_offset(
        config,
        buf,
        primary_sink_ref,
        schema_hash_cache,
        ns,
        part,
        time_b,
        ok,
        pos,
        cdc_meta,
        cdc_row_buf,
    );
    match raw_values.get_mut(&key) {
        Some(records) => records.push(IngestRecord {
            source,
            normalized,
            _namespace: ns.to_string(),
            _partition: part.to_string(),
            _time: time_b.clone(),
            _offset_pos: pos,
        }),
        None => {
            raw_values.insert(
                key,
                vec![IngestRecord {
                    source,
                    normalized,
                    _namespace: ns.to_string(),
                    _partition: part.to_string(),
                    _time: time_b.clone(),
                    _offset_pos: pos,
                }],
            );
        }
    }
}

fn resolve_partition_schema(
    config: &Config,
    ns: &str,
    cache: &mut HashMap<String, SchemaHash>,
) -> SchemaHash {
    let version = ARROW_SCHEMA_VERSION
        .get(ns)
        .map(|v| v.value().load(Ordering::Acquire))
        .unwrap_or(0);
    let version_key = format!("{version}");
    if let Some(cached) = cache.get(ns) {
        if cached.hash == version_key {
            return cached.clone();
        }
    }
    let md_snapshot = METADATA.load();
    let sh = Ingest::load_stable_schema_hash(config, ns, md_snapshot.as_ref());
    drop(md_snapshot);
    cache.insert(ns.to_string(), sh.clone());
    sh
}

pub(crate) fn namespace_schema_version(ns: &str) -> u64 {
    ARROW_SCHEMA_VERSION
        .get(ns)
        .map(|v| v.value().load(Ordering::Acquire))
        .unwrap_or(0)
}

/// Pre-create Arrow templates for every bundled namespace before parallel
/// ingest. Without this, fast-path ingest fails with "No default message
/// template found" on namespaces that have not yet flushed a successful batch.
/// Dest tables are created on the first compact of that namespace.
pub(crate) async fn warm_output_schemas_for_metadata(
    config: &Config,
    pipeline: &PipelineMetadata,
) -> Result<(), String> {
    for ns in pipeline.metadata.keys() {
        if ns.is_empty() {
            continue;
        }
        Ingest::prepare_arrow_schema_with_metadata(config, ns, pipeline)
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

/// Reload metadata when the namespace schema version advances (e.g. slow-path evolution).
pub(crate) fn refresh_metadata_snapshot_for_namespace(
    ns: &str,
    snapshot: &mut Arc<PipelineMetadata>,
    versions: &mut HashMap<String, u64>,
) {
    let version = namespace_schema_version(ns);
    if versions.get(ns) == Some(&version) {
        return;
    }
    let started = Instant::now();
    *snapshot = METADATA.load().clone();
    ingest_profile::add_metadata_load_ns(started.elapsed().as_nanos() as u64);
    versions.insert(ns.to_string(), version);
}

fn merge_record_batches(
    schema: SchemaRef,
    batches: Vec<RecordBatch>,
) -> Result<Vec<RecordBatch>, String> {
    if batches.is_empty() {
        return Ok(vec![]);
    }
    if batches.len() == 1 {
        return Ok(batches);
    }
    let merged = concat_batches(&schema, &batches).map_err(|e| e.to_string())?;
    Ok(vec![merged])
}

fn try_serialize_arrow_batch(
    schema: SchemaRef,
    values: &[&serde_json::Value],
) -> Result<Vec<RecordBatch>, String> {
    let mut decoder = ArrowJsonReaderBuilder::new(schema)
        .build_decoder()
        .map_err(|e| format!("build_decoder: {e}"))?;
    decoder
        .serialize(values)
        .map_err(|e| format!("serialize: {e}"))?;
    match decoder.flush() {
        Ok(Some(b)) => Ok(vec![b]),
        Ok(None) => Err("flush returned no batch".into()),
        Err(e) => Err(format!("flush: {e}")),
    }
}

fn bisect_serialize_indices(
    schema: SchemaRef,
    records: &[IngestRecord],
    indices: &[usize],
) -> (Vec<RecordBatch>, Vec<usize>) {
    if indices.is_empty() {
        return (vec![], vec![]);
    }
    let values: Vec<&serde_json::Value> = indices
        .iter()
        .map(|&i| records[i].normalized.inner())
        .collect();
    match try_serialize_arrow_batch(schema.clone(), &values) {
        Ok(batches) => (batches, vec![]),
        Err(_) if indices.len() == 1 => (vec![], vec![indices[0]]),
        Err(_) => {
            let mid = indices.len() / 2;
            let (left, right) = indices.split_at(mid);
            let (mut ok, mut fail) = bisect_serialize_indices(schema.clone(), records, left);
            let (right_ok, right_fail) = bisect_serialize_indices(schema, records, right);
            ok.extend(right_ok);
            fail.extend(right_fail);
            (ok, fail)
        }
    }
}

fn max_offset_pos_among(records: &[IngestRecord], indices: &[usize]) -> Option<u64> {
    if indices.is_empty() {
        None
    } else {
        Some(
            indices
                .iter()
                .map(|&i| records[i]._offset_pos)
                .max()
                .unwrap_or(0),
        )
    }
}

fn set_entry_offsets_max(entry: &mut IngestBufferBatch, max_pos: u64) {
    for pos in entry.offsets.values_mut() {
        *pos = max_pos;
    }
}

fn merge_dl_offsets_for_records(
    dl_offsets: &mut HashMap<OffsetKey, u64>,
    entry: &IngestBufferBatch,
    records: &[IngestRecord],
    indices: &[usize],
) {
    let Some(max_pos) = max_offset_pos_among(records, indices) else {
        return;
    };
    if let Some((ok, _)) = entry.offsets.iter().next() {
        merge_dl_offset_for_key(dl_offsets, ok, max_pos);
    }
}

fn merge_dl_offset_for_key(
    dl_offsets: &mut HashMap<OffsetKey, u64>,
    offset_key: &OffsetKey,
    offset_pos: u64,
) {
    dl_offsets
        .entry(offset_key.clone())
        .and_modify(|p| *p = (*p).max(offset_pos))
        .or_insert(offset_pos);
}

/// Whether a record at `offset_pos` should be ingested given one offset snapshot.
/// Immutable inputs rely on `Closed`; line positions apply only to CDC or explicit `offset_pos`.
fn ingest_schema_arrow_batches(
    config: &Config,
    transform_snap: &IngestTransformSnapshot,
    primary_sink_ref: &str,
    ingest_batch: &IngestBatch,
    batches: Vec<arrow::record_batch::RecordBatch>,
    offset_snapshot: Option<&OffsetValue>,
    is_cdc_batch: bool,
    track_position: bool,
    buf: &mut HashMap<IngestPartitionKey, IngestBufferBatch>,
    schema_hash_cache: &mut HashMap<String, SchemaHash>,
    i: &mut u64,
    j: &mut i32,
    latest_timestamp: &mut i64,
) -> Result<(), String> {
    let pipeline_name = config.get_pipeline_name();
    let ns_override = ingest_batch
        .namespace
        .clone()
        .unwrap_or_else(|| pipeline_name.clone());
    let total_rows: usize = batches.iter().map(|b| b.num_rows()).sum();
    let cdc_rows = schema_arrow_cdc_sidecars(ingest_batch.cdc_rows(), total_rows)?;
    let offset_pos = ingest_batch.offset_pos.unwrap_or_else(|| {
        batches
            .iter()
            .map(|b| b.num_rows() as u64)
            .sum::<u64>()
            .max(1)
    });
    if !should_ingest_at_offset(offset_snapshot, is_cdc_batch, track_position, offset_pos) {
        return Ok(());
    }
    let mut cdc_row_buf: HashMap<IngestPartitionKey, Vec<crate::plugins::cdc::WalRowMeta>> =
        HashMap::new();
    let mut cdc_offset = 0usize;
    for batch in batches {
        let coerced = crate::ingest::schema_arrow::coerce_record_batch_to_skippr(
            &batch,
            crate::ingest::schema_arrow::skippr_schema_from_source(&batch.schema())
                .map_err(|err| err.to_string())?,
        )
        .map_err(|err| err.to_string())?;
        let coerced =
            inject_fields_into_record_batch(coerced, &config.get_transform_inject_fields())?;
        let skpr_namespace = storage_namespace(config, &ns_override);
        let skpr_partition = if transform_snap.skip_partition_parse {
            EMPTY_PARTITION.to_string()
        } else {
            let view = schema_arrow_json_row(&coerced, 0)?;
            Helpers::parse_partition_field_with_fields(
                config,
                &view,
                &PARTITION_ALLOWED_VALUES_CACHE.with(|cache| cache.read().unwrap().clone()),
                &transform_snap.partition_fields,
            )
        };
        let skpr_time = if transform_snap.skip_time_parse {
            None
        } else {
            let view = schema_arrow_json_row(&coerced, 0)?;
            Helpers::parse_time_field_with_fields(&view, &transform_snap.time_fields)
        };
        let skpr_time_bucket = skpr_time.map(|event_time| {
            if event_time > *latest_timestamp {
                *latest_timestamp = event_time;
            }
            crate::buffer::BufferChunker::event_time_bucket(config, event_time)
        });
        let schema_hash = resolve_partition_schema(config, &skpr_namespace, schema_hash_cache);
        let row_count = coerced.num_rows();
        let key = track_partition_offset_with_schema(
            buf,
            primary_sink_ref,
            &schema_hash,
            &skpr_namespace,
            &skpr_partition,
            &skpr_time_bucket,
            &ingest_batch.offset_key,
            offset_pos,
            None,
            &mut HashMap::new(),
        );
        if let Some(all) = cdc_rows {
            for meta in &all[cdc_offset..cdc_offset.saturating_add(row_count)] {
                push_cdc_row_meta(&mut cdc_row_buf, &key, meta.clone());
            }
            cdc_offset = cdc_offset.saturating_add(row_count);
        }
        if let crate::buffer::segment_file::WalPayload::Arrow(ref mut existing) =
            buf.get_mut(&key).expect("tracked").payload
        {
            existing.push(coerced);
        }
        let ingested = batch.num_rows() as u64;
        ingest_profile::add_exact_arrow_rows(ingested);
        *i = i.saturating_add(ingested);
        *j = j.saturating_add(batch.num_rows() as i32);
    }
    for (key, rows) in cdc_row_buf {
        if let Some(entry) = buf.get_mut(&key) {
            match entry.cdc_rows.as_mut() {
                Some(existing) => existing.extend(rows),
                None => entry.cdc_rows = Some(rows),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod schema_arrow_profile_tests {
    #[test]
    fn schema_arrow_ingest_counts_exact_arrow_rows() {
        let src = include_str!("ingest_work.rs");
        let body = src
            .split("fn ingest_schema_arrow_batches(")
            .nth(1)
            .expect("ingest_schema_arrow_batches")
            .split("fn schema_arrow_cdc_sidecars(")
            .next()
            .expect("schema_arrow_cdc_sidecars");
        assert!(
            body.contains("ingest_profile::add_exact_arrow_rows(ingested)"),
            "Arrow IPC / parquet / avro ingest must count exact_arrow_rows"
        );
    }
}

fn schema_arrow_cdc_sidecars(
    cdc_rows: Option<&[crate::plugins::cdc::WalRowMeta]>,
    total_rows: usize,
) -> Result<Option<&[crate::plugins::cdc::WalRowMeta]>, String> {
    match cdc_rows {
        None => Ok(None),
        Some(rows) if rows.len() == total_rows => Ok(Some(rows)),
        Some(rows) => Err(format!(
            "CDC row metadata has {} entries but schema Arrow batch has {} rows",
            rows.len(),
            total_rows
        )),
    }
}

fn schema_arrow_json_row(
    batch: &arrow::record_batch::RecordBatch,
    row: usize,
) -> Result<Value, String> {
    if row >= batch.num_rows() {
        return Ok(Value::Object(Default::default()));
    }
    let sliced = batch.slice(row, 1);
    let mut values = crate::ingest::schema_arrow::record_batch_to_json_values(&sliced)
        .map_err(|err| err.to_string())?;
    Ok(values
        .pop()
        .unwrap_or_else(|| Value::Object(Default::default())))
}

/// Live log CDC (insert/update/delete) bypasses Closed so the same partition
/// can keep advancing. Snapshot sidecars do not: they are immutable chunks.
fn pipeline_input_format(config: &Config) -> Result<InputFormat, String> {
    config.get_pipeline_input_plugin_config().map(|plugin| {
        InputFormat::ingest_wire_for_plugin(&plugin.plugin_name, plugin.input_format())
    })
}

fn cdc_log_batch(cdc_rows: Option<&[crate::plugins::cdc::WalRowMeta]>) -> bool {
    cdc_rows
        .map(|rows| {
            rows.iter()
                .any(|row| !matches!(row.mutation, crate::plugins::cdc::MutationKind::Snapshot))
        })
        .unwrap_or(false)
}

/// Line-position gating is for live log CDC and explicit offset_pos. Snapshot
/// sidecars use Closed chunk skip, not line comparison.
fn track_offset_position(is_cdc_batch: bool, offset_pos: Option<u64>) -> bool {
    is_cdc_batch || offset_pos.is_some()
}

fn should_ingest_at_offset(
    snapshot: Option<&OffsetValue>,
    is_cdc_batch: bool,
    track_position: bool,
    offset_pos: u64,
) -> bool {
    if is_cdc_batch {
        return true;
    }
    let Some(snap) = snapshot else {
        return true;
    };
    if snap.closed.get() != 0 {
        return false;
    }
    if track_position && snap.line.get() >= offset_pos {
        return false;
    }
    true
}

/// Physical metadata / warehouse table key for a source namespace.
///
/// Delegates to [`Helpers::clean_field_name`] (same rules as legacy namespace parsing):
/// lowercase snake_case, non-alphanumeric characters → `_`, collapsed underscores.
/// Apply once at ingest; sinks (Athena, Glue, etc.) must use the namespace as-is.
pub fn storage_namespace(config: &Config, namespace: &str) -> String {
    Helpers::clean_field_name(config, namespace.to_string())
}

/// Dest metadata key for an ingest batch. Plugin `IngestBatch.namespace` when
/// set, otherwise the pipeline name — the same key sync compact uses. Discover
/// must not invent a second key from the source path or file extension.
pub fn ingest_dest_namespace(config: &Config, batch_namespace: Option<&str>) -> String {
    match batch_namespace.map(str::trim).filter(|ns| !ns.is_empty()) {
        Some(ns) => storage_namespace(config, ns),
        None => storage_namespace(config, &config.get_pipeline_name()),
    }
}

fn ack_discover_payloads(ingest_batches: &IngestTasks) {
    for task in ingest_batches.tasks.iter() {
        if task.submit_id != 0 {
            crate::buffer::wal_writer::complete_request_without_wal(task.submit_id);
        }
    }
}

static STORAGE_PATH_NON_ALNUM: Lazy<regex::Regex> =
    Lazy::new(|| regex::Regex::new(r"[^a-z0-9_]+").expect("valid regex"));
static STORAGE_PATH_COLLAPSE: Lazy<regex::Regex> =
    Lazy::new(|| regex::Regex::new(r"_+").expect("valid regex"));

/// Sanitize a path token (partition value or simple key) without field-name rules
/// (no leading-digit strip, no `item_` prefix for numeric-only tokens).
fn storage_path_token(raw: &str) -> String {
    let lower = raw.to_lowercase();
    let out = STORAGE_PATH_NON_ALNUM.replace_all(&lower, "_");
    STORAGE_PATH_COLLAPSE
        .replace_all(out.as_ref(), "_")
        .trim_matches('_')
        .to_string()
}

/// Sanitize a partition key or offset partition string for storage paths.
///
/// Hive-style paths (`col=val/...`) keep `/` and `=`; segment names use [`Helpers::clean_field_name`];
/// values use [`storage_path_token`] so years and timestamps keep leading digits.
pub fn storage_partition(config: &Config, partition: &str) -> String {
    if partition.is_empty() {
        return String::new();
    }
    if partition.contains('/') {
        partition
            .split('/')
            .filter(|segment| !segment.is_empty())
            .map(|segment| {
                if let Some((key, value)) = segment.split_once('=') {
                    format!(
                        "{}={}",
                        Helpers::clean_field_name(config, key.to_string()),
                        storage_path_token(value)
                    )
                } else {
                    Helpers::clean_field_name(config, segment.to_string())
                }
            })
            .collect::<Vec<_>>()
            .join("/")
    } else {
        storage_path_token(partition)
    }
}

// Bare metal platforms usually have very small amounts of RAM
// (in the order of hundreds of KB)
pub const _WRITE_BUF_SIZE: usize = if cfg!(target_os = "espidf") {
    512
} else {
    512 * 1024
};

thread_local! {
    pub static PARSE_NAMESPACE_CACHE: Lazy<RwLock<HashMap<String, String>>> = Lazy::new(|| RwLock::new(HashMap::new()));

    pub static PARTITION_ALLOWED_VALUES_CACHE: Lazy<RwLock<HashSet<String>>> = Lazy::new(|| RwLock::new(HashSet::new()));
}

fn cleaned_partition_allowed_values(config: &Config, raw: &str) -> HashSet<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| Helpers::clean_field_name(config, value.to_string()))
        .filter(|value| !value.is_empty())
        .collect()
}

#[cfg(test)]
mod partition_allowed_values_tests {
    use super::cleaned_partition_allowed_values;
    use crate::helpers::configuration::Config;

    #[test]
    fn empty_partition_allowed_values_remain_unrestricted() {
        assert!(cleaned_partition_allowed_values(&Config::new(), "").is_empty());
        assert!(cleaned_partition_allowed_values(&Config::new(), " , ").is_empty());
    }

    #[test]
    fn partition_allowed_values_are_cleaned_and_filtered() {
        // Numeric tokens become `item_<n>` only when flatten_events is off. Pin that mode so
        // parallel tests that enable TRANSFORM_FLATTEN_EVENTS cannot empty "123" after digit trim.
        Config::reset_envcache();
        Config::set_evncache("TRANSFORM_FLATTEN_EVENTS", "no");

        let allowed = cleaned_partition_allowed_values(&Config::new(), "Foo Bar, 123, , baz");

        assert!(allowed.contains("foo_bar"));
        assert!(allowed.contains("item_123"));
        assert!(allowed.contains("baz"));
        assert_eq!(allowed.len(), 3);

        Config::reset_envcache();
    }
}

#[derive(Clone, Debug)]
struct SchemaHash {
    schema: SchemaRef,
    hash: String,
}

type IngestPartitionKey = (String, String, String, Option<i64>, String);

const DEADLETTER_WAL_WARN_INTERVAL_SECS: u64 = 30;
static DEADLETTER_WAL_WARN_LAST_SECS: AtomicU64 = AtomicU64::new(0);
static DEADLETTER_WAL_WARN_PENDING: AtomicU64 = AtomicU64::new(0);

/// Coalesce per-record ingest WARNs. The first event logs immediately; later
/// events in the interval are counted and emitted on the next interval.
fn take_deadletter_wal_warn_with(
    now_secs: u64,
    add: u64,
    last_secs: &AtomicU64,
    pending: &AtomicU64,
    interval_secs: u64,
) -> Option<u64> {
    if add == 0 {
        return None;
    }
    pending.fetch_add(add, Ordering::Relaxed);
    let last = last_secs.load(Ordering::Relaxed);
    if last != 0 && now_secs.saturating_sub(last) < interval_secs {
        return None;
    }
    if last_secs
        .compare_exchange(last, now_secs, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return None;
    }
    match pending.swap(0, Ordering::Relaxed) {
        0 => None,
        n => Some(n),
    }
}

fn emit_deadlettered_into_wal(count: usize) {
    let now_secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if let Some(n) = take_deadletter_wal_warn_with(
        now_secs,
        count as u64,
        &DEADLETTER_WAL_WARN_LAST_SECS,
        &DEADLETTER_WAL_WARN_PENDING,
        DEADLETTER_WAL_WARN_INTERVAL_SECS,
    ) {
        warn!("Deadlettered {} records into WAL", n);
    }
}

/// Bind deadletter records into Arrow WAL with offsets, or publish Closed/Position
/// when there is no deadletter sink. Returns false if the request already failed.
fn commit_deadletters(
    config: &Config,
    _offset_db: &Offsets,
    submit_id: u64,
    buf: &mut HashMap<IngestPartitionKey, IngestBufferBatch>,
    dl_records: Vec<DeadletterRecord>,
    mut dl_offsets: HashMap<OffsetKey, u64>,
) -> bool {
    if dl_records.is_empty() {
        return true;
    }
    let dl_count = dl_records.len();
    metrics_hot::add_deadletters(dl_count as u64);
    let mut dl_offsets_committed = false;
    if config.get_pipeline_deadletters_ref().is_some() {
        if let Err(err) = deadletter::ensure_namespace_registered(config) {
            error!("deadletter schema: {err}");
            return false;
        }
    }
    if let Some(deadletter_sink_ref) = config.get_pipeline_deadletters_ref() {
        let dl_ns = deadletter::table_name(config);
        let dl_schema: SchemaRef = deadletter::arrow_schema();
        let dl_time_bucket = BufferChunker::event_time_bucket(
            config,
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64,
        );
        if let Some(batch) = deadletter::build_batch(&dl_records) {
            let key = (
                deadletter_sink_ref.clone(),
                dl_ns.clone(),
                String::new(),
                Some(dl_time_bucket),
                "0".to_string(),
            );
            buf.insert(
                key,
                IngestBufferBatch {
                    offsets: std::mem::take(&mut dl_offsets),
                    sink_ref: deadletter_sink_ref,
                    _namespace: dl_ns,
                    _partition: String::new(),
                    _time: Some(dl_time_bucket),
                    _schema_fingerprint: String::new(),
                    schema: dl_schema,
                    payload: crate::buffer::segment_file::WalPayload::Arrow(vec![batch]),
                    cdc_rows: None,
                    checkpoint_update: None,
                },
            );
            dl_offsets_committed = true;
            emit_deadlettered_into_wal(dl_count);
        }
    } else {
        warn!(
            "Discarded {} deadletter records because no deadletter sink is configured",
            dl_count
        );
        let sample_limit = std::cmp::min(dl_count, 5);
        for (i, rec) in dl_records.iter().take(sample_limit).enumerate() {
            warn!(
                "deadletter[{}/{}]: failure_code={} error={} namespace={} record={}",
                i + 1,
                dl_count,
                rec.failure_code,
                rec.error,
                rec.namespace,
                &rec.record[..std::cmp::min(rec.record.len(), 200)],
            );
        }
    }
    if !dl_offsets_committed && !dl_offsets.is_empty() {
        if let Some(handle) = crate::buffer::wal_store::ingest_wal_handle() {
            for (ok, pos) in dl_offsets.drain() {
                if let Err(err) = crate::buffer::wal_store::block_on_async(async {
                    handle
                        .persist_offset_hint(&ok.namespace, &ok.partition, pos, true)
                        .await
                        .map_err(|err| std::io::Error::other(err.to_string()))
                }) {
                    warn!("deadletter offset publish failed: {err}");
                }
            }
        } else {
            warn!("deadletter offset publish failed: WAL catalog handle missing");
        }
    }
    true
}

#[cfg(test)]
mod deadletter_wal_warn_tests {
    use super::*;

    #[test]
    fn first_deadletter_warns_immediately() {
        let last = AtomicU64::new(0);
        let pending = AtomicU64::new(0);
        assert_eq!(
            take_deadletter_wal_warn_with(10, 1, &last, &pending, 30),
            Some(1)
        );
        assert_eq!(pending.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn same_interval_does_not_warn_per_record() {
        let last = AtomicU64::new(0);
        let pending = AtomicU64::new(0);
        assert_eq!(
            take_deadletter_wal_warn_with(10, 1, &last, &pending, 30),
            Some(1)
        );
        for _ in 0..17 {
            assert_eq!(
                take_deadletter_wal_warn_with(10, 1, &last, &pending, 30),
                None,
                "one-row ingest tasks must not each emit WARN"
            );
        }
        assert_eq!(pending.load(Ordering::Relaxed), 17);
        assert_eq!(
            take_deadletter_wal_warn_with(40, 1, &last, &pending, 30),
            Some(18)
        );
        assert_eq!(pending.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn zero_add_does_not_warn() {
        let last = AtomicU64::new(0);
        let pending = AtomicU64::new(0);
        assert_eq!(
            take_deadletter_wal_warn_with(10, 0, &last, &pending, 30),
            None
        );
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct IngestBatch {
    pub offset_key: OffsetKey,
    pub data: Vec<u8>,
    pub bytes: usize,
    pub offset_pos: Option<u64>,
    #[allow(dead_code)]
    pub source_uri: String,
    /// Explicit namespace override from the input plugin (e.g. table name for
    /// MSSQL). When `None`, the pipeline name + `transform.namespace_fields`
    /// config is used to derive the namespace from message content.
    pub namespace: Option<String>,
    /// Per-row CDC metadata. When `Some`, each element aligns 1:1 with the
    /// rows parsed from `data`. Sources that don't produce CDC leave this as
    /// `None` (append semantics).
    pub cdc_rows: Option<Vec<crate::plugins::cdc::WalRowMeta>>,
}

impl IngestBatch {
    fn normalize_cdc_rows(
        rows: Option<Vec<crate::plugins::cdc::WalRowMeta>>,
    ) -> Option<Vec<crate::plugins::cdc::WalRowMeta>> {
        rows.filter(|rows| !rows.is_empty())
    }

    pub fn normalized_offset_key(
        config: &Config,
        namespace: impl Into<String>,
        partition: impl Into<String>,
    ) -> OffsetKey {
        OffsetKey {
            namespace: storage_namespace(config, &namespace.into()),
            partition: storage_partition(config, &partition.into()),
        }
    }

    /// Offset key as observed by host ingest after the runtime plugin → host round trip.
    ///
    /// Runtime sources normalize once in [`IngestBatch::new`], serialize the already-normalized
    /// key across the wire, then the host reconstructs via [`From<RuntimeRawIngestBatch>`] which
    /// calls [`IngestBatch::new`] again. `storage_partition` is not always idempotent (numeric
    /// path segments under `flatten_events`), so list-time validation must use this twice-applied
    /// form to match Closed offsets written by prior host ingest.
    pub fn runtime_roundtrip_offset_key(
        config: &Config,
        namespace: impl Into<String>,
        partition: impl Into<String>,
    ) -> OffsetKey {
        let once = Self::normalized_offset_key(config, namespace, partition);
        Self::normalized_offset_key(config, once.namespace, once.partition)
    }

    pub fn new(
        config: &Config,
        offset_key: OffsetKey,
        data: impl Into<Vec<u8>>,
        bytes: usize,
        source_uri: String,
        namespace: Option<String>,
        cdc_rows: Option<Vec<crate::plugins::cdc::WalRowMeta>>,
    ) -> Self {
        let offset_key =
            Self::normalized_offset_key(config, offset_key.namespace, offset_key.partition);
        Self {
            offset_key,
            data: data.into(),
            bytes,
            offset_pos: None,
            source_uri,
            namespace: namespace.map(|ns| storage_namespace(config, &ns)),
            cdc_rows: Self::normalize_cdc_rows(cdc_rows),
        }
    }

    pub fn new_with_offset_pos(
        config: &Config,
        offset_key: OffsetKey,
        data: impl Into<Vec<u8>>,
        bytes: usize,
        offset_pos: u64,
        source_uri: String,
        namespace: Option<String>,
        cdc_rows: Option<Vec<crate::plugins::cdc::WalRowMeta>>,
    ) -> Self {
        let mut batch = Self::new(
            config, offset_key, data, bytes, source_uri, namespace, cdc_rows,
        );
        batch.offset_pos = Some(offset_pos);
        batch
    }

    pub fn offset_key(&self) -> &OffsetKey {
        &self.offset_key
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn offset_pos_for_line(&self, line: u64) -> u64 {
        self.offset_pos
            .map(|base| base.saturating_add(line.saturating_sub(1)))
            .unwrap_or(line)
    }

    pub fn source_uri(&self) -> &str {
        &self.source_uri
    }

    pub fn namespace_override(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    pub fn cdc_rows(&self) -> Option<&[crate::plugins::cdc::WalRowMeta]> {
        self.cdc_rows.as_deref()
    }
}

#[cfg(test)]
mod ingest_batch_tests {
    use super::*;

    #[test]
    fn explicit_offset_pos_overrides_line_number() {
        let batch = IngestBatch::new_with_offset_pos(
            &Config::new(),
            OffsetKey::new("postgres.orders", "orders"),
            "{}".to_string(),
            2,
            42,
            "postgres://orders".to_string(),
            Some("postgres.orders".to_string()),
            None,
        );

        assert_eq!(batch.offset_pos_for_line(1), 42);
        assert_eq!(batch.offset_pos_for_line(3), 44);
    }

    #[test]
    fn default_offset_pos_uses_line_number() {
        let batch = IngestBatch::new(
            &Config::new(),
            OffsetKey::new("file.orders", "orders"),
            "{}".to_string(),
            2,
            "file://orders".to_string(),
            Some("file.orders".to_string()),
            None,
        );

        assert_eq!(batch.offset_pos_for_line(3), 3);
    }

    #[test]
    fn normalized_offset_key_matches_constructor() {
        let raw_key = OffsetKey::new("source-bucket", "raw/path/date=2026-06-24/file-1.json.gz");
        let helper_key = IngestBatch::normalized_offset_key(
            &Config::new(),
            raw_key.namespace.clone(),
            raw_key.partition.clone(),
        );
        let batch = IngestBatch::new(
            &Config::new(),
            raw_key,
            "{}".to_string(),
            2,
            "s3://source-bucket/raw/path/date=2026-06-24/file-1.json.gz".to_string(),
            None,
            None,
        );

        assert_eq!(batch.offset_key, helper_key);
    }

    #[test]
    fn runtime_roundtrip_offset_key_matches_host_after_wire() {
        // Production device_data has flatten_events=yes. Under that mode, clean_field_name
        // keeps numeric-only segments as digits then strips leading digits, so one vs two
        // normalizations diverge (empty path segments appear after the first pass and are
        // dropped on the second). Bind flatten on this Config so we do not mutate process env.
        Helpers::reset_clean_field_cache_for_test();
        let config =
            serde_json::from_value::<crate::helpers::configuration::Config>(serde_json::json!({
                "pipelines": {
                    "roundtrip": {
                        "transform": { "flatten_events": "yes" }
                    }
                }
            }))
            .unwrap()
            .bind_pipeline("roundtrip");
        assert!(config.get_transform_flatten_events());

        let bucket = "production-datastorage-stac-rawdevicejson568138dc-1djhnp70ebsko";
        // Unique suffix avoids CLEAN_FIELD_CACHE pollution from other tests.
        let object_key = "data/2021/05/19/11/Production-DataStorage-Stack-v3firehose-roundtrip-probe-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

        let once = IngestBatch::normalized_offset_key(&config, bucket, object_key);
        let plugin_batch = IngestBatch::new(
            &config,
            OffsetKey::new(bucket, object_key),
            "{}".to_string(),
            2,
            format!("s3://{bucket}/{object_key}"),
            None,
            None,
        );
        assert_eq!(plugin_batch.offset_key, once);

        let wire: RuntimeRawIngestBatch = plugin_batch.clone().into();
        let host_batch = IngestBatch::from_runtime(&config, wire);
        let roundtrip = IngestBatch::runtime_roundtrip_offset_key(&config, bucket, object_key);

        assert_eq!(host_batch.offset_key, roundtrip);
        assert_ne!(
            once.partition, roundtrip.partition,
            "production key shape must exercise non-idempotent storage_partition under flatten_events; once={:?} roundtrip={:?}",
            once.partition, roundtrip.partition
        );

        Helpers::reset_clean_field_cache_for_test();
    }
}

impl From<IngestBatch> for RuntimeRawIngestBatch {
    fn from(batch: IngestBatch) -> Self {
        Self {
            offset_key: batch.offset_key,
            data: batch.data,
            bytes: batch.bytes,
            offset_pos: batch.offset_pos,
            source_uri: batch.source_uri,
            namespace: batch.namespace,
            cdc_rows: batch.cdc_rows,
        }
    }
}

impl IngestBatch {
    pub fn from_runtime(config: &Config, batch: RuntimeRawIngestBatch) -> Self {
        let mut ingest_batch = IngestBatch::new(
            config,
            batch.offset_key,
            batch.data,
            batch.bytes,
            batch.source_uri,
            batch.namespace,
            batch.cdc_rows,
        );
        ingest_batch.offset_pos = batch.offset_pos;
        ingest_batch
    }
}

#[derive(Clone)]
pub struct IngestTask {
    pub(crate) datas: Arc<Vec<IngestBatch>>,
    offset_db: Arc<Offsets>,
    shared_output: Arc<Box<dyn DataSink + Send + Sync>>,
    submit_id: u64,
}

impl IngestTask {
    pub fn new(
        datas: Vec<IngestBatch>,
        offset_db: Arc<Offsets>,
        shared_output: Arc<Box<dyn DataSink + Send + Sync>>,
    ) -> IngestTask {
        IngestTask {
            datas: Arc::new(datas),
            offset_db,
            shared_output,
            submit_id: 0,
        }
    }

    pub fn with_submit_id(mut self, submit_id: u64) -> Self {
        self.submit_id = submit_id;
        self
    }
}

#[derive(Clone)]
pub struct IngestTasks {
    tasks: Vec<IngestTask>,
    bytes: usize,
}

impl IngestTasks {
    pub fn new() -> IngestTasks {
        let num_cpus = num_cpus::get();

        IngestTasks {
            tasks: Vec::with_capacity(num_cpus),
            bytes: 0,
        }
    }

    pub fn add(&mut self, task: IngestTask) {
        self.bytes += task.datas.iter().map(|v| v.bytes).sum::<usize>();
        self.tasks.push(task);
    }
}

/// Return type for ingest_file that includes throughput metrics
#[derive(Clone, Debug)]
pub struct ThroughputMetrics {
    pub bytes_per_second: u64,
    pub active_cores: usize,
    pub queue_length: usize,
    pub optimal_chunk_size: usize,
}

/// Main struct for managing ingestion of data
/// Handles queueing, processing, and distribution of tasks to worker threads
pub struct Ingest {
    app_config: Config,
    thread_pool: Arc<ThreadPool>,
    num_cpus: usize,
    execution_mode: RuntimeExecutionMode,
    tx: Sender<MonitorMsg>,
    monitor: Option<JoinHandle<()>>,
    monitor_exited: Arc<AtomicBool>,
    active_count: Arc<AtomicUsize>, // Track total number of active threads
    queue_length: Arc<AtomicUsize>, // Track total number of queued tasks
    /// Sum of `IngestBatch::bytes` for tasks not yet signaled complete on `tx`
    /// (queued or running). Paired with completion messages on `tx`.
    outstanding_bytes: Arc<AtomicUsize>,
    analyse_schema: AnalyseSchema,
    throughput_window: Arc<RwLock<VecDeque<(Instant, u64)>>>,
    throughput_lock: Arc<RwLock<()>>,
    window_size: Duration,
    task_queue: Arc<RwLock<VecDeque<IngestTask>>>,
    queue_lock: Arc<RwLock<()>>,
    queue_cv: Arc<(Mutex<()>, Condvar)>,
    max_queue_length: usize, // Maximum number of tasks to queue
    optimal_chunk_size: Arc<AtomicUsize>,
    throughput_history: Arc<RwLock<VecDeque<(Instant, u64)>>>, // Track throughput over time
    max_chunk_size: usize,
}

use tracing::{debug, error, info, warn};

impl Drop for Ingest {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum DataDirCapacityDecision {
    EnterPause,
    Resume,
    /// Current pipeline WAL is drained but disk is still above the low watermark.
    /// Stop this pipeline's ingest so the multi-pipeline sync loop can advance and
    /// force-compact other pipelines. Does not poison process-global RUNNING.
    YieldPipeline,
    Fatal {
        message: String,
    },
}

impl Ingest {
    pub fn reset_discovery_progress() {
        *NUM_ANALYSED_RECORDS.write() = 0;
        DISCOVERY_COMPLETE.store(false, Ordering::Release);
    }

    pub fn discovery_complete() -> bool {
        DISCOVERY_COMPLETE.load(Ordering::Acquire)
    }

    fn normalize_data_dir_watermarks(high: u8, low: u8) -> Option<(u8, u8)> {
        if high == 0 {
            return None;
        }
        let high = high.clamp(1, 99);
        let low = low.clamp(0, 98);
        if low < high {
            Some((high, low))
        } else {
            Some((high, high.saturating_sub(5).max(1)))
        }
    }

    fn data_dir_watermarks() -> Option<(u8, u8)> {
        let high = Config::getenv("DATA_DIR_HIGH_WATERMARK_PCT", "90")
            .parse::<u8>()
            .unwrap_or(90);
        let low = Config::getenv("DATA_DIR_LOW_WATERMARK_PCT", "80")
            .parse::<u8>()
            .unwrap_or(80);
        Self::normalize_data_dir_watermarks(high, low)
    }

    #[cfg(unix)]
    fn data_dir_disk_usage(config: &Config) -> Option<(u64, u64, f64)> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::path::Path;

        let data_dir = config.get_data_dir();
        let path = Path::new(&data_dir);
        let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), stats.as_mut_ptr()) };
        if rc != 0 {
            return None;
        }
        let stats = unsafe { stats.assume_init() };
        let block_size = u128::from(if stats.f_frsize > 0 {
            stats.f_frsize
        } else {
            stats.f_bsize
        });
        let total_bytes_u128 = u128::from(stats.f_blocks).checked_mul(block_size)?;
        let avail_bytes_u128 = u128::from(stats.f_bavail).checked_mul(block_size)?;
        let total_bytes = u64::try_from(total_bytes_u128).ok()?;
        let avail_bytes = u64::try_from(avail_bytes_u128).ok()?;
        if total_bytes == 0 {
            return None;
        }
        let used_pct = 100.0 - ((avail_bytes as f64 * 100.0) / total_bytes as f64);
        Some((avail_bytes, total_bytes, used_pct))
    }

    #[cfg(not(unix))]
    fn data_dir_disk_usage() -> Option<(u64, u64, f64)> {
        None
    }

    const DEFAULT_MIN_FREE_BYTES: u64 = 5 * 1024 * 1024 * 1024; // 5 GB

    fn min_free_bytes() -> u64 {
        Config::getenv("DATA_DIR_MIN_FREE_BYTES", "")
            .parse::<u64>()
            .unwrap_or(Self::DEFAULT_MIN_FREE_BYTES)
    }

    /// Cap the absolute free-disk floor so it cannot sit above the free space
    /// implied by the high watermark. On a 20 GB volume the default 5 GB floor
    /// is 25% of the disk: ingest pauses at 5 GB free and cannot resume without
    /// shrinking WAL back over that same line. Tuning the floor down to the
    /// high-watermark remainder (2 GB at 90%) lets the 90/80% pair keep
    /// hysteresis.
    fn negotiate_min_free_bytes(total_bytes: u64, min_free_bytes: u64, high_watermark: u8) -> u64 {
        if min_free_bytes == 0 || total_bytes == 0 || high_watermark >= 100 {
            return min_free_bytes;
        }
        let free_at_high =
            total_bytes.saturating_mul(u64::from(100u8.saturating_sub(high_watermark))) / 100;
        min_free_bytes.min(free_at_high)
    }

    fn negotiated_min_free_bytes(total_bytes: u64, high_watermark: u8) -> u64 {
        let configured = Self::min_free_bytes();
        let tuned = Self::negotiate_min_free_bytes(total_bytes, configured, high_watermark);
        if tuned < configured && !DATA_DIR_MIN_FREE_TUNE_LOGGED.swap(true, Ordering::Relaxed) {
            warn!(
                "DATA_DIR min free tuned down from {} to {} on a {} volume (high watermark {}% would leave less than the floor). Compaction pause/resume uses the percentage watermarks so ingest cannot lock on the remaining-disk limit.",
                Helpers::human_readable_size(configured),
                Helpers::human_readable_size(tuned),
                Helpers::human_readable_size(total_bytes),
                high_watermark,
            );
        }
        tuned
    }

    fn data_dir_should_block(
        avail_bytes: u64,
        used_pct: f64,
        high_watermark: u8,
        min_free_bytes: u64,
    ) -> bool {
        avail_bytes < min_free_bytes || used_pct >= high_watermark as f64
    }

    fn data_dir_should_resume(
        avail_bytes: u64,
        used_pct: f64,
        low_watermark: u8,
        min_free_bytes: u64,
    ) -> bool {
        avail_bytes >= min_free_bytes && used_pct <= low_watermark as f64
    }

    fn evaluate_exhausted_pause_escape(
        config: &Config,
        avail_bytes: u64,
        total_bytes: u64,
        used_pct: f64,
        min_free_bytes: u64,
        high_watermark: u8,
        low_watermark: u8,
        reconcile: &crate::buffer::ingest_buffer::WalReconcileResult,
    ) -> DataDirCapacityDecision {
        if reconcile.unreadable_segments > 0 {
            return DataDirCapacityDecision::Fatal {
                message: format!(
                    "DATA_DIR pause escape found {} unreadable committed WAL segment(s) for pipeline {}; integrity check required before resuming ingest",
                    reconcile.unreadable_segments,
                    config.get_pipeline_name()
                ),
            };
        }

        let pressure = crate::buffer::ingest_buffer::Buffers::wal_pressure_snapshot(config);
        if reconcile.schedulable_refs > 0
            || pressure.wal_compactions_in_flight > 0
            || pressure.sink_work_in_flight > 0
        {
            return DataDirCapacityDecision::EnterPause;
        }

        if Self::data_dir_should_resume(avail_bytes, used_pct, low_watermark, min_free_bytes) {
            return DataDirCapacityDecision::Resume;
        }

        // WAL for this pipeline is drained but disk is still above the low watermark.
        // Yield so sync can advance to another pipeline and force-compact there —
        // do not resume ingest on this pipeline (thrash) or Fatal (process poison).
        let _ = (total_bytes, high_watermark);
        DataDirCapacityDecision::YieldPipeline
    }

    fn log_yield_pipeline_after_wal_drain(
        config: &Config,
        avail_bytes: u64,
        total_bytes: u64,
        used_pct: f64,
        low_watermark: u8,
    ) {
        let progress = crate::buffer::ingest_buffer::Buffers::pause_progress_snapshot(config);
        info!(
            "Yielding pipeline after WAL drain: DATA_DIR usage {:.1}% remains above low watermark {}% (free {} / total {}). Advancing so other pipelines can compact. pipeline={}, committed_segments={}, indexed_refs={}, bytes_reclaimed={}, last_progress_age_secs={:?}",
            used_pct,
            low_watermark,
            Helpers::human_readable_size(avail_bytes),
            Helpers::human_readable_size(total_bytes),
            progress.pipeline,
            progress.committed_segments,
            progress.indexed_refs,
            progress.bytes_reclaimed_cumulative,
            progress.last_progress_age_secs,
        );
    }

    fn attempt_pause_escape(
        config: &Config,
        avail_bytes: u64,
        total_bytes: u64,
        used_pct: f64,
        min_free_bytes: u64,
        high_watermark: u8,
        low_watermark: u8,
    ) -> DataDirCapacityDecision {
        let _sweep = crate::buffer::ingest_buffer::Buffers::sweep_pressure_safe(config);
        let reconcile = crate::buffer::ingest_buffer::Buffers::catalog_pressure_reconcile(config);
        let refreshed = Self::data_dir_disk_usage(config);
        let (avail_bytes, total_bytes, used_pct) =
            refreshed.unwrap_or((avail_bytes, total_bytes, used_pct));
        Self::evaluate_exhausted_pause_escape(
            config,
            avail_bytes,
            total_bytes,
            used_pct,
            min_free_bytes,
            high_watermark,
            low_watermark,
            &reconcile,
        )
    }

    fn throughput_metrics(&self) -> ThroughputMetrics {
        ThroughputMetrics {
            bytes_per_second: self.get_current_throughput(),
            active_cores: self.active_count.load(Ordering::Acquire),
            queue_length: self.queue_length.load(Ordering::Acquire),
            optimal_chunk_size: self.optimal_chunk_size.load(Ordering::Acquire),
        }
    }

    fn wait_for_data_dir_capacity(config: &Config) -> bool {
        if crate::data_dir_capacity_exceeded() {
            return false;
        }
        let Some((high_watermark, low_watermark)) = Self::data_dir_watermarks() else {
            return true;
        };
        let mut paused = data_dir_ingest_paused();

        loop {
            let Some((avail_bytes, total_bytes, used_pct)) = Self::data_dir_disk_usage(config)
            else {
                if paused {
                    set_data_dir_ingest_paused(false);
                }
                return true;
            };

            let min_free_bytes = Self::negotiated_min_free_bytes(total_bytes, high_watermark);
            let below_min_free = avail_bytes < min_free_bytes;
            let should_block =
                Self::data_dir_should_block(avail_bytes, used_pct, high_watermark, min_free_bytes);

            if !paused {
                if !should_block {
                    return true;
                }
                if !Buffers::has_reclaimable_wal(config) {
                    match Self::attempt_pause_escape(
                        config,
                        avail_bytes,
                        total_bytes,
                        used_pct,
                        min_free_bytes,
                        high_watermark,
                        low_watermark,
                    ) {
                        DataDirCapacityDecision::Resume => return true,
                        DataDirCapacityDecision::EnterPause => {
                            paused = true;
                            set_data_dir_ingest_paused(true);
                            Buffers::wake_compactor();
                        }
                        DataDirCapacityDecision::YieldPipeline => {
                            // Keep ingest paused so the next pipeline force-compacts immediately.
                            set_data_dir_ingest_paused(true);
                            Self::log_yield_pipeline_after_wal_drain(
                                config,
                                avail_bytes,
                                total_bytes,
                                used_pct,
                                low_watermark,
                            );
                            return false;
                        }
                        DataDirCapacityDecision::Fatal { message } => {
                            error!("{}", message);
                            record_data_dir_capacity_error(message);
                            return false;
                        }
                    }
                } else {
                    paused = true;
                    set_data_dir_ingest_paused(true);
                    Buffers::wake_compactor();
                }
                if paused {
                    DATA_DIR_INGEST_PAUSE_LAST_LOG_SECS.store(0, Ordering::Relaxed);
                    let progress =
                        crate::buffer::ingest_buffer::Buffers::pause_progress_snapshot(config);
                    if below_min_free {
                        warn!(
                            "Pausing ingest: free {} is below minimum {} (usage {:.1}%, total {}). Force compaction will run with raised concurrency until resume thresholds are met. WAL state: pipeline={}, committed_segments={}, indexed_refs={}, schedulable_refs={}",
                            Helpers::human_readable_size(avail_bytes),
                            Helpers::human_readable_size(min_free_bytes),
                            used_pct,
                            Helpers::human_readable_size(total_bytes),
                            progress.pipeline,
                            progress.committed_segments,
                            progress.indexed_refs,
                            progress.schedulable_refs,
                        );
                    } else {
                        warn!(
                            "Pausing ingest: DATA_DIR usage {:.1}% is above high watermark {}% (free {} / total {}). Force compaction will run with raised concurrency until resume thresholds are met. WAL state: pipeline={}, committed_segments={}, indexed_refs={}, schedulable_refs={}",
                            used_pct,
                            high_watermark,
                            Helpers::human_readable_size(avail_bytes),
                            Helpers::human_readable_size(total_bytes),
                            progress.pipeline,
                            progress.committed_segments,
                            progress.indexed_refs,
                            progress.schedulable_refs,
                        );
                    }
                }
            }

            if Self::data_dir_should_resume(avail_bytes, used_pct, low_watermark, min_free_bytes) {
                set_data_dir_ingest_paused(false);
                info!(
                    "Resuming ingest: DATA_DIR usage {:.1}% is below low watermark {}% (free {} / total {}).",
                    used_pct,
                    low_watermark,
                    Helpers::human_readable_size(avail_bytes),
                    Helpers::human_readable_size(total_bytes)
                );
                return true;
            }

            if Buffers::current_pipeline_work_exhausted(config) {
                match Self::attempt_pause_escape(
                    config,
                    avail_bytes,
                    total_bytes,
                    used_pct,
                    min_free_bytes,
                    high_watermark,
                    low_watermark,
                ) {
                    DataDirCapacityDecision::Resume => {
                        set_data_dir_ingest_paused(false);
                        info!(
                            "Resuming ingest: DATA_DIR usage {:.1}% is at/below low watermark {}% after WAL drain (free {} / total {}).",
                            used_pct,
                            low_watermark,
                            Helpers::human_readable_size(avail_bytes),
                            Helpers::human_readable_size(total_bytes)
                        );
                        return true;
                    }
                    DataDirCapacityDecision::EnterPause => {}
                    DataDirCapacityDecision::YieldPipeline => {
                        // Keep ingest paused so the next pipeline force-compacts immediately.
                        set_data_dir_ingest_paused(true);
                        Self::log_yield_pipeline_after_wal_drain(
                            config,
                            avail_bytes,
                            total_bytes,
                            used_pct,
                            low_watermark,
                        );
                        return false;
                    }
                    DataDirCapacityDecision::Fatal { message } => {
                        error!("{}", message);
                        record_data_dir_capacity_error(message);
                        return false;
                    }
                }
            }

            let now_secs = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let last_log = DATA_DIR_INGEST_PAUSE_LAST_LOG_SECS.load(Ordering::Relaxed);
            if now_secs.saturating_sub(last_log) >= 30 {
                DATA_DIR_INGEST_PAUSE_LAST_LOG_SECS.store(now_secs, Ordering::Relaxed);
                let progress =
                    crate::buffer::ingest_buffer::Buffers::pause_progress_snapshot(config);
                info!(
                    "Ingest remains paused: DATA_DIR usage {:.1}% (resume below {}%, free {} / total {}). WAL pressure: pipeline={}, committed_segments={}, indexed_refs={}, schedulable_refs={}, sink_work_inflight={}, wal_compactions_inflight={}, segments_deleted={}, bytes_reclaimed={}, last_progress_age_secs={:?}, wal_compactions_completed={}, wal_txn_completed={}, wal_refs_tombstoned={}",
                    used_pct,
                    low_watermark,
                    Helpers::human_readable_size(avail_bytes),
                    Helpers::human_readable_size(total_bytes),
                    progress.pipeline,
                    progress.committed_segments,
                    progress.indexed_refs,
                    progress.schedulable_refs,
                    progress.sink_work_in_flight,
                    progress.wal_compactions_in_flight,
                    progress.segments_deleted_cumulative,
                    Helpers::human_readable_size(progress.bytes_reclaimed_cumulative),
                    progress.last_progress_age_secs,
                    progress.wal_compactions_completed,
                    progress.wal_txn_completed,
                    progress.wal_refs_tombstoned,
                );
            }

            if !RUNNING.read().load(Ordering::SeqCst) {
                return true;
            }

            // The compactor service owns pause tuning and polls while paused.
            // Entering pause already wakes it, so repeated wakes here only
            // create command-queue storms without improving liveness.
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    // Lightweight Linux memory readers; on non-Linux fall back to None
    fn read_meminfo_kib(key: &str) -> Option<u64> {
        if let Ok(file) = std::fs::File::open("/proc/meminfo") {
            let reader = std::io::BufReader::new(file);
            for line in reader.lines().flatten() {
                if line.starts_with(key) {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 2 {
                        if let Ok(v) = parts[1].parse::<u64>() {
                            return Some(v);
                        }
                    }
                }
            }
        }
        None
    }
    fn read_mem_total_mib() -> Option<u64> {
        Self::read_meminfo_kib("MemTotal:").map(|kib| kib / 1024)
    }
    fn read_mem_available_mib() -> Option<u64> {
        Self::read_meminfo_kib("MemAvailable:").map(|kib| kib / 1024)
    }

    /// Autotuned cap on summed in-flight ingest payload bytes (queued + active).
    /// With `WAL_STORAGE=s3`, uses this process’s share of the **combined** S3 WAL memory
    /// envelope (see `buffer::s3_wal_memory_budget`): admission + S3 body LRU never exceed
    /// ~70% of MemAvailable (Linux) / total RAM (macOS) together.
    /// Disk WAL is a flat **25%** of that hint. Do not scale with ingest thread count:
    /// `*(n+2)/4` on a 32-core box grew the budget past RAM and never paused.
    fn compute_admission_budget_bytes(
        hint_bytes: usize,
        wal_s3: bool,
        _num_ingest_threads: usize,
    ) -> usize {
        let budget = if wal_s3 {
            crate::buffer::s3_wal_memory_budget::split_s3_wal_memory_budget(hint_bytes).0
        } else {
            let raw = hint_bytes.saturating_mul(25).saturating_div(100);
            const MIN_B: usize = 256 * 1024 * 1024;
            const MAX_B: usize = 64 * 1024 * 1024 * 1024;
            raw.clamp(MIN_B, MAX_B)
        };
        budget
    }

    fn autotuned_ingest_admission_budget_bytes(
        config: &Config,
        num_ingest_threads: usize,
    ) -> usize {
        let hint = crate::buffer::s3_wal_memory_budget::memory_hint_bytes()
            .unwrap_or(crate::buffer::s3_wal_memory_budget::FALLBACK_MEMORY_HINT_BYTES);
        let wal_s3 = matches!(
            config.get_wal_storage(),
            crate::helpers::wal_storage::WalStorage::S3
        );
        Self::compute_admission_budget_bytes(hint, wal_s3, num_ingest_threads)
    }

    /// `LOG_WAL`: snapshot of ingest byte admission vs autotuned budget.
    pub(crate) fn log_wal_ingest_pressure_snapshot(&self) {
        if !Config::log_wal_enabled() {
            return;
        }
        let outstanding = self.outstanding_bytes.load(Ordering::Acquire);
        let budget = Self::autotuned_ingest_admission_budget_bytes(&self.app_config, self.num_cpus);
        let ql = self.queue_length.load(Ordering::Acquire);
        let active = self.active_count.load(Ordering::Acquire);
        info!(
            "ingest core WAL pressure: outstanding_bytes={} admission_budget_bytes={} queue_len={} active_threads={}/{} max_queue_len={}",
            outstanding, budget, ql, active, self.num_cpus, self.max_queue_length
        );
    }

    #[cfg(test)]
    pub(crate) fn admission_budget_for_tests(
        hint_bytes: usize,
        wal_s3: bool,
        num_ingest_threads: usize,
    ) -> usize {
        Self::compute_admission_budget_bytes(hint_bytes, wal_s3, num_ingest_threads)
    }

    pub(crate) fn outstanding_payload_bytes(&self) -> usize {
        self.outstanding_bytes.load(Ordering::Acquire)
    }

    pub(crate) fn admission_budget_bytes(&self) -> usize {
        Self::autotuned_ingest_admission_budget_bytes(&self.app_config, self.num_cpus)
    }

    #[allow(dead_code)]
    fn infer_required_type(value: &serde_json::Value) -> (String, Option<String>) {
        use serde_json::Value as V;
        match value {
            V::Null => ("string".to_string(), None),
            V::Bool(_) => ("boolean".to_string(), None),
            V::Number(n) => {
                if n.is_i64() {
                    ("long".to_string(), None)
                } else {
                    ("double".to_string(), None)
                }
            }
            V::String(_) => ("string".to_string(), None),
            V::Array(arr) => {
                if let Some(V::Object(_)) = arr.get(0) {
                    ("array".to_string(), Some("record".to_string()))
                } else {
                    ("array".to_string(), Some("string".to_string()))
                }
            }
            V::Object(_) => ("record".to_string(), None),
        }
    }

    #[allow(dead_code)]
    fn build_evolution_from_record(
        namespace: &str,
        record: &serde_json::Value,
        metadata: &HashMap<String, Metadata>,
    ) -> EvolutionProposal {
        let fields = infer_specs_for_record(record, metadata);
        EvolutionProposal {
            namespace: namespace.to_string(),
            fields,
        }
    }
    #[inline]
    fn load_stable_schema_hash(
        config: &Config,
        skpr_namespace: &str,
        pipeline: &PipelineMetadata,
    ) -> SchemaHash {
        const MAX_ITERS: u32 = 50; // ~500ms
        let mut iters = 0u32;
        loop {
            let v1 = ARROW_SCHEMA_VERSION
                .get(skpr_namespace)
                .map(|v| v.value().load(Ordering::Acquire))
                .unwrap_or(0);
            let schema_opt = ARROW_SCHEMA
                .get(skpr_namespace)
                .map(|e| Arc::clone(&e.value().load()));
            if schema_opt.is_none() {
                // Singleflight prepare
                let lock = SCHEMA_PREP_LOCKS
                    .entry(skpr_namespace.to_string())
                    .or_insert_with(|| Arc::new(std::sync::Mutex::new(())))
                    .clone();
                let _guard = lock.lock().unwrap();
                if ARROW_SCHEMA.get(skpr_namespace).is_none() {
                    Ingest::prepare_arrow_schema_with_metadata(config, skpr_namespace, pipeline)
                        .unwrap_or_else(|err| {
                            panic!("published dest Arrow schema for {skpr_namespace}: {err}")
                        });
                }
            }
            let schema: SchemaRef = ARROW_SCHEMA
                .get(skpr_namespace)
                .map(|e| Arc::clone(&e.value().load()))
                .unwrap();
            let v2 = ARROW_SCHEMA_VERSION
                .get(skpr_namespace)
                .map(|v| v.value().load(Ordering::Acquire))
                .unwrap_or(0);
            if v1 == v2 {
                let hash = format!("{}", v2);
                return SchemaHash { schema, hash };
            }
            if iters >= MAX_ITERS {
                let shard_version = ARROW_SCHEMA_VERSION
                    .get(skpr_namespace)
                    .map(|v| v.value().load(Ordering::Acquire))
                    .unwrap_or(0);
                let hash = format!("{}", shard_version);
                if iters > 0 {
                    warn!(
                        "Schema for namespace {} changed during stable read, proceeding with latest version",
                        skpr_namespace
                    );
                }
                return SchemaHash { schema, hash };
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            iters += 1;
        }
    }
    pub fn new(config: &Config) -> Ingest {
        Self::new_for_execution(config, RuntimeExecutionMode::Sync)
    }

    pub fn new_for_execution(config: &Config, execution_mode: RuntimeExecutionMode) -> Ingest {
        // We always want to use all cores unless overridden by env
        // On CI, cap default threads to reduce contention unless explicitly overridden
        let is_ci = {
            let ga = Config::getenv("GITHUB_ACTIONS", "");
            let ci = Config::getenv("CI", "");
            ga.eq_ignore_ascii_case("true") || ci == "1" || ci.eq_ignore_ascii_case("true")
        };
        let default_threads = match execution_mode {
            RuntimeExecutionMode::Sync => {
                let cores = num_cpus::get();
                if is_ci {
                    cores.min(8)
                } else {
                    cores
                }
            }
            RuntimeExecutionMode::Discover => 1,
        };
        let num_cpus = Config::ingest_threads_or(default_threads);

        info!("Starting with {} optimized threads for ingest", num_cpus);

        // Optional: cap hot-path concurrencies via env, and auto-cap on CI
        let is_ci = {
            let ga = Config::getenv("GITHUB_ACTIONS", "");
            let ci = Config::getenv("CI", "");
            ga.eq_ignore_ascii_case("true") || ci == "1" || ci.eq_ignore_ascii_case("true")
        };

        // Stats tailer disabled

        // Apply one-time environment overrides and CI caps via tuner
        crate::ingest::tuner::apply_env_caps();

        let (tx, rx) = channel();
        let tx_clone = tx.clone();
        let active_count = Arc::new(AtomicUsize::new(0));
        let active_count_clone = active_count.clone();
        let queue_length = Arc::new(AtomicUsize::new(0));
        let outstanding_bytes = Arc::new(AtomicUsize::new(0));
        let outstanding_bytes_clone = outstanding_bytes.clone();
        let start_chunk: usize = Config::getenv("INGEST_START_CHUNK_BYTES", "5000000")
            .parse::<usize>()
            .unwrap_or(5_000_000);
        // Auto-tune maximum adaptive chunk size from system memory (no flag)
        let total_mib_opt = Self::read_mem_total_mib();
        // Reserve ~20% of total memory for ingest payloads across active tasks (num_cpus) and Arrow overhead (~2x)
        let denom = (num_cpus * 2).max(2);
        let mut max_chunk_size: usize = match total_mib_opt {
            Some(mib) => {
                let budget_bytes = ((mib as usize).saturating_mul(1024 * 1024)) / 5; // 20%
                let per_task = budget_bytes / denom;
                per_task
            }
            None => 64 * 1024 * 1024, // Fallback 64 MiB if memory unknown
        };
        // Clamp to a sane range [4 MiB, 128 MiB]
        if max_chunk_size < 4 * 1024 * 1024 {
            max_chunk_size = 4 * 1024 * 1024;
        }
        if max_chunk_size > 128 * 1024 * 1024 {
            max_chunk_size = 128 * 1024 * 1024;
        }
        let initial_chunk = std::cmp::min(start_chunk, max_chunk_size);
        let optimal_chunk_size = Arc::new(AtomicUsize::new(initial_chunk));
        let queue_length_clone = queue_length.clone();
        let task_queue: Arc<RwLock<VecDeque<IngestTask>>> = Arc::new(RwLock::new(VecDeque::new()));
        let task_queue_clone = task_queue.clone();
        let queue_lock = Arc::new(RwLock::new(()));
        let queue_cv: Arc<(Mutex<()>, Condvar)> = Arc::new((Mutex::new(()), Condvar::new()));
        let queue_lock_clone = queue_lock.clone();
        let queue_cv_clone = queue_cv.clone();

        let (thread_pool, effective_cpus) = build_ingest_thread_pool(num_cpus);
        if effective_cpus != num_cpus {
            info!(
                "Using {} ingest threads (requested {})",
                effective_cpus, num_cpus
            );
        }
        let num_cpus = effective_cpus;
        crate::buffer::wal_writer::start(config, num_cpus);
        let thread_pool = Arc::new(thread_pool);
        let thread_pool_clone = thread_pool.clone();

        let shared_handle = INGEST_RT.handle().clone();

        let queue_factor: usize =
            Config::getenv("INGEST_MAX_QUEUE_FACTOR", if is_ci { "1" } else { "2" })
                .parse::<usize>()
                .unwrap_or(if is_ci { 1 } else { 2 });
        let max_queue_length = (num_cpus * queue_factor).max(num_cpus);
        let worker_config = config.clone();
        let monitor_exited = Arc::new(AtomicBool::new(false));
        let monitor_exited_clone = monitor_exited.clone();
        let monitor = std::thread::Builder::new()
            .name("skipprd-ingest-monitor".to_string())
            .spawn(move || {
                while let Ok(msg) = rx.recv() {
                    let completed_bytes = match msg {
                        MonitorMsg::Stop => break,
                        MonitorMsg::Completed(completed_bytes) => completed_bytes,
                    };

                    active_count_clone.fetch_sub(1, AcqRel);
                    queue_length_clone.fetch_sub(1, AcqRel);
                    outstanding_bytes_clone.fetch_sub(completed_bytes as usize, AcqRel);
                    // Wake any producers waiting on queue capacity
                    let (lock, cv) = &*queue_cv_clone;
                    if let Ok(_g) = lock.lock() {
                        cv.notify_all();
                    }

                    let current_queue_length = queue_length_clone.load(Ordering::Acquire);
                    let current_active_threads = active_count_clone.load(Ordering::Acquire);
                    crate::metrics::counters::set_active_threads(current_active_threads);
                    crate::metrics::counters::set_queue_length(current_queue_length);

                    // Process any queued tasks if we have capacity
                    if current_active_threads < num_cpus {
                        let _lock = match queue_lock_clone.write() {
                            Ok(lock) => lock,
                            Err(e) => {
                                error!("Failed to acquire queue lock: {:?}", e);
                                continue;
                            }
                        };

                        let mut task_queue = match task_queue_clone.write() {
                            Ok(queue) => queue,
                            Err(e) => {
                                error!("Failed to acquire task queue: {:?}", e);
                                continue;
                            }
                        };

                        // Process tasks from the queue while we have capacity
                        while let Some(ingest_task) = task_queue.pop_front() {
                            if active_count_clone.load(Ordering::Acquire) >= num_cpus {
                                // Put the task back if we're at capacity
                                task_queue.push_front(ingest_task);
                                break;
                            }

                            // Process the queued task
                            let tx = tx_clone.clone();
                            let offset_db_clone = ingest_task.offset_db.clone();
                            let datas_clone = ingest_task.datas.clone();
                            let shared_output_clone = ingest_task.shared_output.clone();
                            let submit_id = ingest_task.submit_id;

                            // Increment active count before spawning
                            active_count_clone.fetch_add(1, AcqRel);
                            crate::metrics::counters::set_active_threads(
                                active_count_clone.load(Ordering::Acquire),
                            );
                            // Note: We don't increment queue_length here since we're processing from the queue,
                            // and the task was already counted in queue_length when it was added to the queue

                            let queued_handle = shared_handle.clone();
                            let completed_bytes: u64 =
                                datas_clone.iter().map(|b| b.bytes as u64).sum();
                            let queued_config = worker_config.clone();
                            thread_pool_clone.execute(move || {
                                let result =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        Ingest::process_batch(
                                            &queued_config,
                                            &datas_clone,
                                            &offset_db_clone,
                                            queued_handle,
                                            shared_output_clone,
                                            submit_id,
                                        );
                                    }));
                                if let Err(payload) = result {
                                    let detail = panic_message(payload.as_ref());
                                    error!(
                                        "Queued ingest task panicked; forcing completion signal: {detail}"
                                    );
                                    crate::buffer::wal_writer::fail_request(
                                        submit_id,
                                        format!("queued ingest task panicked: {detail}"),
                                    );
                                }
                                let _ = tx.send(MonitorMsg::Completed(completed_bytes));
                            });
                        }
                    }
                }
                monitor_exited_clone.store(true, Ordering::Release);
                debug!("Monitoring thread exited");
            })
            .expect("ingest monitor thread");

        let analyse_schema: AnalyseSchema = AnalyseSchema { i: 0 };
        let throughput_window = Arc::new(RwLock::new(VecDeque::with_capacity(100)));
        let throughput_lock = Arc::new(RwLock::new(()));
        let window_size = Duration::from_secs(5); // 5 second window for throughput calculation

        let throughput_history = Arc::new(RwLock::new(VecDeque::with_capacity(100)));
        let _last_adjustment = Arc::new(RwLock::new(Instant::now()));
        // let adjustment_cooldown = Duration::from_secs(10); // 10 second cooldown between adjustments

        Ingest {
            app_config: config.clone(),
            num_cpus,
            execution_mode,
            thread_pool,
            tx,
            monitor: Some(monitor),
            monitor_exited,
            active_count,
            queue_length,
            outstanding_bytes,
            analyse_schema,
            throughput_window,
            throughput_lock,
            window_size,
            task_queue,
            queue_lock,
            queue_cv,
            max_queue_length,
            optimal_chunk_size,
            throughput_history,
            max_chunk_size,
        }
    }

    fn shutdown(&mut self) {
        let Some(monitor) = self.monitor.take() else {
            return;
        };

        let remaining = self.queue_length.load(Ordering::SeqCst);
        if remaining > 0 {
            info!(
                "Completing, waiting for {remaining} ingest tasks to finish before stopping the monitor"
            );
        }

        let mut last_report_time = Instant::now();
        while self.queue_length.load(Ordering::SeqCst) > 0
            || self.outstanding_bytes.load(Ordering::SeqCst) > 0
        {
            if last_report_time.elapsed() > Duration::from_secs(5) {
                info!(
                    "Waiting for ingest queue before monitor stop: {} tasks outstanding ({} active), outstanding_bytes={}",
                    self.queue_length.load(Ordering::SeqCst),
                    self.active_count.load(Ordering::SeqCst),
                    self.outstanding_bytes.load(Ordering::SeqCst),
                );
                last_report_time = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        let _ = self.tx.send(MonitorMsg::Stop);
        if monitor.join().is_err() {
            error!("Ingest monitor thread panicked");
        }
        debug_assert!(
            self.monitor_exited.load(Ordering::Acquire),
            "ingest monitor must set monitor_exited before join returns"
        );
        self.thread_pool.join();
    }

    #[cfg(test)]
    fn monitor_exit_flag(&self) -> Arc<AtomicBool> {
        self.monitor_exited.clone()
    }

    pub fn wait_for_completion(&self) {
        let remaining = self.queue_length.load(Ordering::SeqCst);
        if remaining > 0 {
            info!("Draining ingest queue: {remaining} tasks outstanding");
        }

        let mut last_report_time = Instant::now();
        while self.queue_length.load(Ordering::SeqCst) > 0
            || self.outstanding_bytes.load(Ordering::SeqCst) > 0
            || crate::buffer::wal_writer::has_pending_work()
        {
            if last_report_time.elapsed() > Duration::from_secs(5) {
                info!(
                    "Draining ingest queue: {} tasks outstanding ({} active), outstanding_bytes={}, wal_pending_count={}, wal_pending_bytes={}",
                    self.queue_length.load(Ordering::SeqCst),
                    self.active_count.load(Ordering::SeqCst),
                    self.outstanding_bytes.load(Ordering::SeqCst),
                    crate::buffer::wal_writer::pending_count(),
                    crate::buffer::wal_writer::pending_bytes(),
                );
                last_report_time = Instant::now();
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }

        if remaining > 0 {
            info!("Ingest queue drained");
        }
    }

    fn update_throughput(&self, bytes: u64) {
        let now = Instant::now();
        let _lock = self.throughput_lock.write().unwrap();
        let mut window = self.throughput_window.write().unwrap();

        // Add new measurement
        window.push_back((now, bytes));

        // Remove old measurements outside window
        while let Some((time, _)) = window.front() {
            if now.duration_since(*time) > self.window_size {
                window.pop_front();
            } else {
                break;
            }
        }
    }

    fn get_current_throughput(&self) -> u64 {
        let now = Instant::now();
        let _lock = self.throughput_lock.read().unwrap();
        let window = self.throughput_window.read().unwrap();

        if window.is_empty() {
            return 0;
        }

        let oldest_time = window.front().unwrap().0;
        let total_bytes: u64 = window.iter().map(|(_, bytes)| bytes).sum();
        crate::ingest::tuner::rolling_rate_bytes_per_sec(
            oldest_time,
            now,
            total_bytes,
            crate::ingest::tuner::MIN_THROUGHPUT_RATE_WINDOW,
        )
    }

    // get_optmial_chunk_size removed: logic moved to tuner and applied inline where invoked

    /// Add a file to the ingestion queue
    ///
    /// This function will either process the file immediately if there is capacity
    /// or queue it for later processing. It includes backpressure handling to prevent
    /// unbounded queue growth.
    ///
    /// Returns: A ThroughputMetrics struct containing current system state and optimal chunk size
    pub fn ingest_file(
        &self,
        config: &Config,
        ingest_batches: &Arc<IngestTasks>,
        offset_db: &Arc<Offsets>,
        shared_output: Arc<Box<dyn DataSink + Send + Sync>>,
    ) -> ThroughputMetrics {
        if crate::data_dir_capacity_exceeded() {
            info!("Waiting for remaining ingest tasks after DATA_DIR capacity exhaustion");
            for task in ingest_batches.tasks.iter() {
                if task.submit_id != 0 {
                    crate::buffer::wal_writer::fail_request(
                        task.submit_id,
                        "DATA_DIR capacity exhausted before ingest tasks could be scheduled",
                    );
                }
            }
            self.wait_for_completion();
            return self.throughput_metrics();
        }

        // If we're not running, exit after current threads finish.
        if !RUNNING.read().load(Ordering::SeqCst) {
            info!("Waiting for remaining threads to complete");
            self.wait_for_completion();
            exit(0);
        } else {
            match self.execution_mode {
                RuntimeExecutionMode::Sync => {}
                RuntimeExecutionMode::Discover => {
                    let max_records = 1000;
                    let pipeline_metadata_arc = METADATA.load();
                    let mut pipeline_metadata: PipelineMetadata =
                        pipeline_metadata_arc.as_ref().clone();
                    let mut count: u64 = 0;

                    let first_task_datas = ingest_batches.tasks.first().map(|t| &t.datas);
                    match pipeline_input_format(config) {
                        Err(err) => {
                            error!("discover input format: {err}");
                            for task in ingest_batches.tasks.iter() {
                                if task.submit_id != 0 {
                                    crate::buffer::wal_writer::fail_request(
                                        task.submit_id,
                                        err.clone(),
                                    );
                                }
                            }
                            return self.throughput_metrics();
                        }
                        Ok(format) => {
                            for data in first_task_datas.into_iter().flat_map(|d| d.iter()) {
                                let batch_ns =
                                    ingest_dest_namespace(config, data.namespace.as_deref());
                                if format.is_schema_arrow() {
                                    if let Ok(DecodedIngest::Arrow(batches)) =
                                        decode_ingest(config, format, &data.data)
                                    {
                                        if let Some(batch) = batches.first() {
                                            if let Ok(derived) =
                                        crate::ingest::schema_arrow::metadata_for_arrow_schema(
                                            &batch.schema(),
                                        )
                                    {
                                        pipeline_metadata
                                            .metadata
                                            .insert(batch_ns.clone(), derived);
                                        count = count.saturating_add(batch.num_rows() as u64);
                                    }
                                        }
                                    }
                                } else if let Ok(mut text) = String::from_utf8(data.data.clone()) {
                                    count += self.analyse_schema.infer_json_schema(
                                        config,
                                        &mut text,
                                        Some(max_records),
                                        &mut pipeline_metadata.metadata,
                                        Some(batch_ns.as_str()),
                                    );
                                }

                                {
                                    *NUM_ANALYSED_RECORDS.write() += count;
                                }

                                if *NUM_ANALYSED_RECORDS.read() >= max_records {
                                    break;
                                }
                            }
                        }
                    }

                    {
                        pipeline_metadata.migrate_persisted_metadata();
                        let mut new_pm = METADATA.load().as_ref().clone();
                        new_pm.metadata = pipeline_metadata.metadata.clone();
                        new_pm.metadata_version = pipeline_metadata.metadata_version;
                        new_pm.schema_id = pipeline_metadata.schema_id;
                        METADATA.store(Arc::new(new_pm));
                    }

                    if *NUM_ANALYSED_RECORDS.read() >= max_records {
                        let mut pipeline_metadata = METADATA.load().as_ref().clone();

                        if pipeline_metadata.metadata.is_empty() {
                            warn!("No data found in data source, skipping schema discovery");
                        } else {
                            let flatten = config.get_transform_flatten_events();

                            for (_namespace, metadata) in pipeline_metadata.metadata.iter_mut() {
                                AnalyseSchema::determine_field_types(
                                    config,
                                    &mut metadata.fields,
                                    None,
                                    flatten,
                                );
                            }

                            info!("Schema discovery complete, writing metadata to Skippr");

                            pipeline_metadata.enabled = true;
                            pipeline_metadata.migrate_persisted_metadata();
                            {
                                let mut stored = METADATA.load().as_ref().clone();
                                stored.metadata = pipeline_metadata.metadata.clone();
                                stored.metadata_version = pipeline_metadata.metadata_version;
                                stored.schema_id = pipeline_metadata.schema_id;
                                stored.enabled = true;
                                METADATA.store(Arc::new(stored));
                            }
                            if let Err(err) =
                                INGEST_RT.block_on(config.set_metadata(&pipeline_metadata, false))
                            {
                                error!("schema persist: {err}");
                                return ThroughputMetrics {
                                    bytes_per_second: self.get_current_throughput(),
                                    active_cores: self.active_count.load(Ordering::Acquire),
                                    queue_length: self.queue_length.load(Ordering::Acquire),
                                    optimal_chunk_size: self
                                        .optimal_chunk_size
                                        .load(Ordering::Acquire),
                                };
                            }
                        }
                        DISCOVERY_COMPLETE.store(true, Ordering::Release);
                    }

                    info!(
                        "Analysed schema for {} -> {}/{} records",
                        count,
                        *NUM_ANALYSED_RECORDS.read(),
                        max_records
                    );

                    ack_discover_payloads(ingest_batches);
                    return ThroughputMetrics {
                        bytes_per_second: self.get_current_throughput(),
                        active_cores: self.active_count.load(Ordering::Acquire),
                        queue_length: self.queue_length.load(Ordering::Acquire),
                        optimal_chunk_size: self.optimal_chunk_size.load(Ordering::Acquire),
                    };
                }
            }

            // Calculate total bytes in this batch
            let batch_bytes = ingest_batches.bytes;

            // Per-batch: no pre-wait; we gate per-task below to keep queue depth bounded

            // Get current CPU utilization (refresh inside loop to avoid oversubscription)
            let mut _active_threads_snapshot = self.active_count.load(Ordering::SeqCst);

            for datas in ingest_batches.tasks.iter() {
                if !Self::wait_for_data_dir_capacity(config) {
                    info!("Stopping ingest after DATA_DIR capacity exhaustion");
                    // Units already registered with the WAL writer must resolve. YieldPipeline
                    // does not set DATA_DIR_CAPACITY_EXCEEDED, so without an explicit fail the
                    // source would wait forever for unqueued sibling tasks sharing submit_id.
                    if datas.submit_id != 0 {
                        crate::buffer::wal_writer::fail_request(
                            datas.submit_id,
                            "DATA_DIR capacity pressure yielded or exhausted before all ingest tasks were scheduled",
                        );
                    }
                    self.wait_for_completion();
                    return self.throughput_metrics();
                }
                let task_bytes: usize = datas.datas.iter().map(|v| v.bytes).sum();
                let byte_budget =
                    Self::autotuned_ingest_admission_budget_bytes(&self.app_config, self.num_cpus)
                        .max(task_bytes);
                let (lock, cv) = &*self.queue_cv;
                let mut guard = lock.lock().unwrap();
                let mut pressure_logged = false;
                loop {
                    let ql = self.queue_length.load(Ordering::Acquire);
                    let ob = self.outstanding_bytes.load(Ordering::Acquire);
                    if ql < self.max_queue_length && ob.saturating_add(task_bytes) <= byte_budget {
                        break;
                    }
                    if Config::log_wal_enabled() && !pressure_logged {
                        pressure_logged = true;
                        info!(
                            "ingest admission backpressure: ql={}/{} outstanding_bytes={} task_bytes={} byte_budget={} active={}/{}",
                            ql,
                            self.max_queue_length,
                            ob,
                            task_bytes,
                            byte_budget,
                            self.active_count.load(Ordering::Acquire),
                            self.num_cpus,
                        );
                    }
                    guard = cv.wait(guard).unwrap();
                }
                drop(guard);
                self.outstanding_bytes
                    .fetch_add(task_bytes, Ordering::AcqRel);

                // Refresh snapshot each iteration to avoid spawning beyond capacity
                _active_threads_snapshot = self.active_count.load(Ordering::SeqCst);
                if _active_threads_snapshot < self.num_cpus {
                    let tx = self.tx.clone();
                    let offset_db_clone = offset_db.clone();
                    let datas_clone = datas.datas.clone();
                    let handle = runtime::Handle::current();
                    let shared_output_clone = shared_output.clone();
                    let submit_id = datas.submit_id;
                    let completed_bytes: u64 = datas_clone.iter().map(|b| b.bytes as u64).sum();
                    let cfg = config.clone();

                    // Increment active count and queue length before spawning
                    self.active_count.fetch_add(1, Ordering::Acquire);
                    self.queue_length.fetch_add(1, Ordering::Acquire);
                    crate::metrics::counters::set_active_threads(
                        self.active_count.load(Ordering::Acquire),
                    );
                    crate::metrics::counters::set_queue_length(
                        self.queue_length.load(Ordering::Acquire),
                    );

                    // Spawn the task and ensure it's executed
                    self.thread_pool.execute(move || {
                        // Ensure panics do not wedge queue accounting; always signal completion
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            Ingest::process_batch(
                                &cfg,
                                &datas_clone,
                                &offset_db_clone,
                                handle,
                                shared_output_clone,
                                submit_id,
                            );
                        }));
                        if let Err(payload) = result {
                            let detail = panic_message(payload.as_ref());
                            error!(
                                "Active ingest task panicked; forcing completion signal: {detail}"
                            );
                            crate::buffer::wal_writer::fail_request(
                                submit_id,
                                format!("active ingest task panicked: {detail}"),
                            );
                        }
                        let _ = tx.send(MonitorMsg::Completed(completed_bytes));
                    });

                    self.update_throughput(completed_bytes);
                } else {
                    // Queue the task for later processing
                    let _lock = self.queue_lock.write().unwrap();
                    self.task_queue.write().unwrap().push_back(IngestTask {
                        datas: datas.datas.clone(),
                        offset_db: offset_db.clone(),
                        shared_output: shared_output.clone(),
                        submit_id: datas.submit_id,
                    });

                    // Increment queue length when adding to queue
                    self.queue_length.fetch_add(1, Ordering::Acquire);
                    crate::metrics::counters::set_queue_length(
                        self.queue_length.load(Ordering::Acquire),
                    );

                    self.update_throughput(task_bytes as u64);
                }
            }

            // Chunk-size tuning (delegated to tuner)
            {
                let active_cores = self.active_count.load(Ordering::Acquire);
                let queue_length = self.queue_length.load(Ordering::Acquire);
                let current_throughput = self.get_current_throughput();
                let current_chunk_size = self.optimal_chunk_size.load(Ordering::Acquire);
                let (optimal_chunk_size, throughput_trend) = {
                    let mut history = self.throughput_history.write().unwrap();
                    crate::ingest::tuner::tune_chunk_size(
                        current_chunk_size,
                        active_cores,
                        queue_length,
                        self.num_cpus,
                        self.max_queue_length,
                        current_throughput,
                        self.max_chunk_size,
                        Self::read_mem_available_mib().map(|v| v as usize),
                        &mut history,
                    )
                };
                if current_chunk_size != optimal_chunk_size {
                    let trend_label = if throughput_trend > 0.0 {
                        "rising"
                    } else if throughput_trend < 0.0 {
                        "falling"
                    } else {
                        "stable"
                    };
                    info!(
                        "Optimising chunk size: active_cores: {}, active_tasks: {}, throughput: {}/s ({}), chunk_size: {} -> {}, adjustment: {:.2}x",
                        active_cores,
                        queue_length,
                        Helpers::human_readable_size(current_throughput),
                        trend_label,
                        Helpers::human_readable_size(current_chunk_size as u64),
                        Helpers::human_readable_size(optimal_chunk_size as u64),
                        (optimal_chunk_size as f64) / (current_chunk_size as f64)
                    );
                    self.optimal_chunk_size
                        .store(optimal_chunk_size, Ordering::SeqCst);
                }
            }

            // Self-tune concurrency targets based on queue pressure and active cores
            {
                let active = self.active_count.load(Ordering::Acquire);
                let queued = self.queue_length.load(Ordering::Acquire);
                let has_flush_backlog =
                    crate::buffer::ingest_buffer::Buffers::ingest_tick_has_flush_backlog();
                crate::ingest::tuner::update_flush_budget(
                    has_flush_backlog,
                    Some((active, queued)),
                );
            }

            // Get current metrics for logging
            let current_queue_length = self.queue_length.load(Ordering::Acquire);
            let current_active_threads = self.active_count.load(Ordering::Acquire);
            let queued_tasks = self.task_queue.read().unwrap().len();

            // Export runtime state for summary logging and metrics payload
            crate::metrics::counters::set_active_threads(current_active_threads);
            crate::metrics::counters::set_queue_length(current_queue_length);

            info!(
                "Queueing {} ingest tasks of {} ({} tasks in queue, {}/{} active threads, {} tasks waiting)",
                ingest_batches.tasks.len(),
                Helpers::human_readable_size(batch_bytes as u64),
                current_queue_length,
                current_active_threads,
                self.num_cpus,
                queued_tasks
            );
            if Config::log_wal_enabled() {
                let outstanding = self.outstanding_bytes.load(Ordering::Acquire);
                let budget =
                    Self::autotuned_ingest_admission_budget_bytes(&self.app_config, self.num_cpus);
                info!(
                    "ingest WAL pressure (post-submit): outstanding_bytes={} admission_budget_bytes={}",
                    outstanding, budget
                );
            }

            // Return throughput metrics
            ThroughputMetrics {
                bytes_per_second: self.get_current_throughput(),
                active_cores: current_active_threads,
                queue_length: current_queue_length,
                optimal_chunk_size: self.optimal_chunk_size.load(Ordering::Acquire),
            }
        }
    }

    fn process_copy_batch(
        config: &Config,
        datas: &Arc<Vec<IngestBatch>>,
        offset_db_clone: &Arc<Offsets>,
        handle: runtime::Handle,
        submit_id: u64,
    ) {
        let profile = crate::metrics::copy_profile::enabled();
        let batch_started = profile.then(Instant::now);
        let format = match pipeline_input_format(config) {
            Ok(format) => format,
            Err(err) => {
                error!("copy input format: {err}");
                if submit_id != 0 {
                    crate::buffer::wal_writer::fail_request(submit_id, err);
                }
                return;
            }
        };
        let transform_snap = IngestTransformSnapshot::capture(config);
        let primary_sink_ref = config.get_pipeline_output_sink_ref();
        let pipeline_name = config.get_pipeline_name();
        let empty_schema: SchemaRef = Arc::new(arrow::datatypes::Schema::empty());
        let py_loads = py_loads_admitted(config, offset_db_clone);
        let fingerprint = match &py_loads {
            Ok(loads) => crate::compute::copy_wal_fingerprint(loads),
            Err(_) => crate::compute::COPY_PY_UNADMITTED.to_string(),
        };
        let allowed_values =
            cleaned_partition_allowed_values(config, &config.get_partition_allowed_values());
        let mut ns_cache = HashMap::new();
        let mut buf: HashMap<IngestPartitionKey, IngestBufferBatch> = HashMap::new();
        let mut records_by_key: HashMap<IngestPartitionKey, Vec<CopyWalRecord>> = HashMap::new();
        let mut dl_records: Vec<DeadletterRecord> = Vec::new();
        let mut dl_offsets: HashMap<OffsetKey, u64> = HashMap::new();
        let mut decode_ns = 0u64;
        let mut key_ns = 0u64;
        let mut ns_parse_ns_total = 0u64;
        let mut partition_parse_ns_total = 0u64;
        let mut time_parse_ns_total = 0u64;

        for ingest_batch in datas.iter() {
            let decode_started = profile.then(Instant::now);
            let records =
                match crate::serdes::copy::decode_copy_bytes(config, format, &ingest_batch.data) {
                    Ok(records) => records,
                    Err(err) => {
                        decode_ns += decode_started
                            .map(|started| started.elapsed().as_nanos() as u64)
                            .unwrap_or(0);
                        let decode_offset_pos = std::str::from_utf8(&ingest_batch.data)
                            .map(|text| text.lines().count().max(1) as u64)
                            .unwrap_or(1);
                        dl_records.push(DeadletterRecord {
                            namespace: pipeline_name.clone(),
                            record: String::from_utf8(ingest_batch.data.clone()).unwrap_or_else(
                                |_| {
                                    format!("{} {} bytes", format.as_str(), ingest_batch.data.len())
                                },
                            ),
                            error: err.to_string(),
                            failure_code: "INPUT_FORMAT".to_string(),
                            event_time: None,
                            source_uri: ingest_batch.source_uri.clone(),
                            offset_key: format!(
                                "{}:{}",
                                ingest_batch.offset_key.namespace,
                                ingest_batch.offset_key.partition
                            ),
                            offset_pos: 1,
                        });
                        dl_offsets
                            .entry(ingest_batch.offset_key.clone())
                            .and_modify(|pos| *pos = (*pos).max(decode_offset_pos))
                            .or_insert(decode_offset_pos);
                        continue;
                    }
                };
            decode_ns += decode_started
                .map(|started| started.elapsed().as_nanos() as u64)
                .unwrap_or(0);
            let records = match &py_loads {
                Err(err) => {
                    let decode_offset_pos = ingest_batch.offset_pos.unwrap_or(1);
                    dl_records.push(DeadletterRecord {
                        namespace: pipeline_name.clone(),
                        record: String::from_utf8(ingest_batch.data.clone()).unwrap_or_else(|_| {
                            format!("{} {} bytes", format.as_str(), ingest_batch.data.len())
                        }),
                        error: err.clone(),
                        failure_code: "PYTHON_COMPUTE".to_string(),
                        event_time: None,
                        source_uri: ingest_batch.source_uri.clone(),
                        offset_key: format!(
                            "{}:{}",
                            ingest_batch.offset_key.namespace, ingest_batch.offset_key.partition
                        ),
                        offset_pos: decode_offset_pos,
                    });
                    dl_offsets
                        .entry(ingest_batch.offset_key.clone())
                        .and_modify(|pos| *pos = (*pos).max(decode_offset_pos))
                        .or_insert(decode_offset_pos);
                    continue;
                }
                Ok(loads) if loads.is_empty() => records,
                Ok(loads) => match apply_copy_python(loads, records) {
                    Ok((ok, failed)) => {
                        for (record, err) in failed {
                            let decode_offset_pos = ingest_batch.offset_pos.unwrap_or(1);
                            dl_records.push(DeadletterRecord {
                                namespace: pipeline_name.clone(),
                                record: copy_record_text(&record),
                                error: err,
                                failure_code: "PYTHON_COMPUTE".to_string(),
                                event_time: None,
                                source_uri: ingest_batch.source_uri.clone(),
                                offset_key: format!(
                                    "{}:{}",
                                    ingest_batch.offset_key.namespace,
                                    ingest_batch.offset_key.partition
                                ),
                                offset_pos: decode_offset_pos,
                            });
                            dl_offsets
                                .entry(ingest_batch.offset_key.clone())
                                .and_modify(|pos| *pos = (*pos).max(decode_offset_pos))
                                .or_insert(decode_offset_pos);
                        }
                        ok
                    }
                    Err(err) => {
                        let decode_offset_pos = ingest_batch.offset_pos.unwrap_or(1);
                        dl_records.push(DeadletterRecord {
                            namespace: pipeline_name.clone(),
                            record: String::from_utf8(ingest_batch.data.clone()).unwrap_or_else(
                                |_| {
                                    format!("{} {} bytes", format.as_str(), ingest_batch.data.len())
                                },
                            ),
                            error: err,
                            failure_code: "PYTHON_COMPUTE".to_string(),
                            event_time: None,
                            source_uri: ingest_batch.source_uri.clone(),
                            offset_key: format!(
                                "{}:{}",
                                ingest_batch.offset_key.namespace,
                                ingest_batch.offset_key.partition
                            ),
                            offset_pos: decode_offset_pos,
                        });
                        dl_offsets
                            .entry(ingest_batch.offset_key.clone())
                            .and_modify(|pos| *pos = (*pos).max(decode_offset_pos))
                            .or_insert(decode_offset_pos);
                        continue;
                    }
                },
            };
            let offset_pos = ingest_batch
                .offset_pos
                .unwrap_or_else(|| records.len().max(1) as u64);
            let batch_namespace_override = ingest_batch
                .namespace
                .clone()
                .unwrap_or_else(|| pipeline_name.clone());
            let fixed_namespace = if transform_snap.skip_namespace_field_parse {
                // COPY with empty namespace_fields must not insert the pipeline
                // name as a hive folder (Firehose device is device_data/p_rmc=).
                match config.pipeline_type() {
                    Ok(crate::pipeline_type::PipelineType::Copy) => Some(String::new()),
                    _ => Some(storage_namespace(config, &batch_namespace_override)),
                }
            } else {
                None
            };
            let key_started = profile.then(Instant::now);
            let mut ns_parse_ns = 0u64;
            let mut partition_parse_ns = 0u64;
            let mut time_parse_ns = 0u64;
            if transform_snap.single_copy_wal_key() {
                if let Some(namespace) = fixed_namespace.as_ref() {
                    let key = (
                        primary_sink_ref.clone(),
                        namespace.clone(),
                        String::new(),
                        None,
                        fingerprint.clone(),
                    );
                    let entry =
                        ensure_partition_buffer_entry(&mut buf, &key, || IngestBufferBatch {
                            offsets: HashMap::new(),
                            sink_ref: primary_sink_ref.clone(),
                            _namespace: namespace.clone(),
                            _partition: String::new(),
                            _time: None,
                            _schema_fingerprint: fingerprint.clone(),
                            schema: empty_schema.clone(),
                            payload: WalPayload::Copy(CopyPart::default()),
                            cdc_rows: None,
                            checkpoint_update: None,
                        });
                    update_partition_offset(entry, &ingest_batch.offset_key, offset_pos);
                    records_by_key.entry(key).or_default().extend(records);
                    key_ns += key_started
                        .map(|started| started.elapsed().as_nanos() as u64)
                        .unwrap_or(0);
                    continue;
                }
            }
            for record in records {
                let routed_value;
                let value = if record.value.is_null() {
                    routed_value = record.decoded_value().unwrap_or(Value::Null);
                    &routed_value
                } else {
                    &record.value
                };
                let ns_started = profile.then(Instant::now);
                let namespace = if let Some(fixed) = fixed_namespace.as_ref() {
                    fixed.clone()
                } else {
                    storage_namespace(
                        config,
                        &Helpers::parse_namespace_field_with_fields(
                            config,
                            value,
                            batch_namespace_override.clone(),
                            &mut ns_cache,
                            &transform_snap.namespace_fields,
                        ),
                    )
                };
                ns_parse_ns += ns_started
                    .map(|started| started.elapsed().as_nanos() as u64)
                    .unwrap_or(0);
                let partition_started = profile.then(Instant::now);
                let partition = if transform_snap.skip_partition_parse {
                    String::new()
                } else {
                    Helpers::parse_partition_field_with_fields(
                        config,
                        value,
                        &allowed_values,
                        &transform_snap.partition_fields,
                    )
                };
                partition_parse_ns += partition_started
                    .map(|started| started.elapsed().as_nanos() as u64)
                    .unwrap_or(0);
                let time_started = profile.then(Instant::now);
                let time = if transform_snap.skip_time_parse {
                    None
                } else {
                    Helpers::parse_time_field_with_fields(value, &transform_snap.time_fields)
                        .map(|ts| BufferChunker::event_time_bucket(config, ts))
                };
                time_parse_ns += time_started
                    .map(|started| started.elapsed().as_nanos() as u64)
                    .unwrap_or(0);
                let key = (
                    primary_sink_ref.clone(),
                    namespace.clone(),
                    partition.clone(),
                    time,
                    fingerprint.clone(),
                );
                let entry = ensure_partition_buffer_entry(&mut buf, &key, || IngestBufferBatch {
                    offsets: HashMap::new(),
                    sink_ref: primary_sink_ref.clone(),
                    _namespace: namespace,
                    _partition: partition,
                    _time: time,
                    _schema_fingerprint: fingerprint.clone(),
                    schema: empty_schema.clone(),
                    payload: WalPayload::Copy(CopyPart::default()),
                    cdc_rows: None,
                    checkpoint_update: None,
                });
                update_partition_offset(entry, &ingest_batch.offset_key, offset_pos);
                records_by_key.entry(key).or_default().push(record);
            }
            key_ns += key_started
                .map(|started| started.elapsed().as_nanos() as u64)
                .unwrap_or(0);
            ns_parse_ns_total += ns_parse_ns;
            partition_parse_ns_total += partition_parse_ns;
            time_parse_ns_total += time_parse_ns;
            crate::metrics::copy_profile::add_ingest_ns_parse_ns(ns_parse_ns);
            crate::metrics::copy_profile::add_ingest_partition_parse_ns(partition_parse_ns);
            crate::metrics::copy_profile::add_ingest_time_parse_ns(time_parse_ns);
        }
        crate::metrics::copy_profile::add_ingest_decode_ns(decode_ns);
        crate::metrics::copy_profile::add_ingest_key_ns(key_ns);

        // Encode here, on the ingest worker, so the single WAL writer only appends bytes.
        let encode_started = profile.then(Instant::now);
        let mut encoded_records = 0u64;
        let key_count = records_by_key.len() as u64;
        for (key, records) in records_by_key {
            encoded_records += records.len() as u64;
            let part = match CopyPart::encode(&records) {
                Ok(part) => part,
                Err(err) => {
                    error!("Copy: WAL part encode failed: {err}");
                    if submit_id != 0 {
                        crate::buffer::wal_writer::fail_request(submit_id, err.to_string());
                    }
                    return;
                }
            };
            if let Some(entry) = buf.get_mut(&key) {
                entry.payload = WalPayload::Copy(part);
            }
        }
        let encode_ns = encode_started
            .map(|started| started.elapsed().as_nanos() as u64)
            .unwrap_or(0);
        crate::metrics::copy_profile::add_ingest_encode_ns(encode_ns);
        crate::metrics::copy_profile::add_ingest_records(encoded_records);
        crate::metrics::copy_profile::add_ingest_keys(key_count);

        if !commit_deadletters(
            config,
            offset_db_clone,
            submit_id,
            &mut buf,
            dl_records,
            dl_offsets,
        ) {
            return;
        }

        let all_batches: Vec<IngestBufferBatch> = buf.into_values().collect();
        if all_batches.is_empty() {
            if submit_id != 0 {
                crate::buffer::wal_writer::complete_request_without_wal(submit_id);
            }
            crate::metrics::copy_profile::add_ingest_batch_ns(
                batch_started
                    .map(|started| started.elapsed().as_nanos() as u64)
                    .unwrap_or(0),
            );
            return;
        }
        let arrow_bytes = all_batches
            .iter()
            .map(|batch| batch.payload.estimated_bytes() as usize)
            .sum::<usize>();
        let raw_bytes = datas.iter().map(|batch| batch.bytes).sum::<usize>();
        let (done_tx, _done_rx) = tokio::sync::oneshot::channel();
        let unit = crate::buffer::wal_writer::WalCommitUnit {
            submit_id,
            batches: all_batches,
            offsets_db: offset_db_clone.clone(),
            raw_bytes,
            arrow_bytes,
            done: done_tx,
        };
        let wal_started = Instant::now();
        let wal_submit_result = handle.block_on(crate::buffer::wal_writer::submit(unit));
        let wal_submit_ns = wal_started.elapsed().as_nanos() as u64;
        crate::metrics::copy_profile::add_ingest_wal_submit_ns(wal_submit_ns);
        let batch_ns = batch_started
            .map(|started| started.elapsed().as_nanos() as u64)
            .unwrap_or(0);
        crate::metrics::copy_profile::add_ingest_batch_ns(batch_ns);
        if profile {
            crate::helpers::perf::emit(
                "copy_ingest",
                serde_json::json!({
                    "elapsed_ms": batch_ns / 1_000_000,
                    "decode_ms": decode_ns / 1_000_000,
                    "key_ms": key_ns / 1_000_000,
                    "ns_ms": ns_parse_ns_total / 1_000_000,
                    "partition_ms": partition_parse_ns_total / 1_000_000,
                    "time_ms": time_parse_ns_total / 1_000_000,
                    "encode_ms": encode_ns / 1_000_000,
                    "wal_submit_ms": wal_submit_ns / 1_000_000,
                    "rows": encoded_records,
                    "keys": key_count,
                    "raw_bytes": raw_bytes,
                }),
            );
        }
        if let Err(err) = wal_submit_result {
            error!(
                elapsed_ms = wal_submit_ns / 1_000_000,
                "Copy: WAL writer enqueue failed: {err}"
            );
            if submit_id != 0 {
                crate::buffer::wal_writer::fail_request(submit_id, err.to_string());
            }
        } else if wal_submit_ns >= 1_000_000_000 {
            info!(
                elapsed_ms = wal_submit_ns / 1_000_000,
                raw_bytes, arrow_bytes, "Copy: WAL writer enqueue was slow"
            );
        }
    }

    fn process_batch(
        config: &Config,
        datas: &Arc<Vec<IngestBatch>>,
        offset_db_clone: &Arc<Offsets>,
        handle: runtime::Handle,
        _shared_output: Arc<Box<dyn DataSink + Send + Sync>>,
        submit_id: u64,
    ) {
        if !Self::wait_for_data_dir_capacity(config) {
            if submit_id != 0 {
                crate::buffer::wal_writer::fail_request(
                    submit_id,
                    "DATA_DIR capacity exhausted before ingest task could write WAL",
                );
            }
            return;
        }
        let _guard = handle.enter();
        let _admission = match crate::pipeline_backend::pipeline_key(config) {
            Ok(key) => crate::migration::gate::admit(&key),
            Err(err) => {
                if submit_id != 0 {
                    crate::buffer::wal_writer::fail_request(
                        submit_id,
                        format!("ingest needs a pipeline key: {err}"),
                    );
                }
                return;
            }
        };

        if offset_db_clone.is_remote() {
            panic!(
                "host ingest must use local offsets; runtime sources submit payloads through SourceSyncContext"
            );
        }

        match config.pipeline_type() {
            Ok(crate::pipeline_type::PipelineType::Copy) => {
                Self::process_copy_batch(config, datas, offset_db_clone, handle, submit_id);
                return;
            }
            Ok(_) => {}
            Err(err) => {
                error!("pipeline type: {err}");
                if submit_id != 0 {
                    crate::buffer::wal_writer::fail_request(submit_id, err);
                }
                return;
            }
        }

        let allowed_values = config.get_partition_allowed_values();

        PARTITION_ALLOWED_VALUES_CACHE.with(|cache| {
            let mut w = cache.write().unwrap();
            if w.is_empty() {
                w.extend(cleaned_partition_allowed_values(config, &allowed_values));
            }
        });

        let _default_schema_hash = format!("{:?}", md5::compute(Helpers::random_str(10)));

        let transform_snap = IngestTransformSnapshot::capture(config);
        let flatten = transform_snap.flatten;

        let data_dir = config.get_data_dir();
        let _output_dir = format!("{}/output", data_dir);

        let _aprox_now = SystemTime::now();

        if Config::debug_enabled() || Config::log_wal_enabled() {
            let input_bytes: usize = datas.iter().map(|batch| batch.bytes).sum();
            let input_sample: Vec<String> = datas
                .iter()
                .take(3)
                .map(|batch| {
                    format!(
                        "{}:{}@{}",
                        batch.offset_key.namespace, batch.offset_key.partition, batch.bytes
                    )
                })
                .collect();
            info!(
                "Ingest: process_batch start input_batches={} input_bytes={} sample_offsets={:?}",
                datas.len(),
                input_bytes,
                input_sample
            );
        }

        let mut bytes: u64 = 0;
        let mut latest_timestamp: i64 = 0;
        let mut i: u64 = 0;
        let mut _j = 0;
        let x = 0;

        let primary_sink_ref = config.get_pipeline_output_sink_ref();
        let deadletter_sink_ref = config.get_pipeline_deadletters_ref();
        if deadletter_sink_ref.is_some() {
            if let Err(err) = deadletter::ensure_namespace_registered(config) {
                error!("deadletter schema: {err}");
                if submit_id != 0 {
                    crate::buffer::wal_writer::fail_request(submit_id, err);
                }
                return;
            }
        }
        let mut dl_records: Vec<DeadletterRecord> = Vec::new();
        let mut dl_offsets: HashMap<OffsetKey, u64> = HashMap::new();

        let format = match pipeline_input_format(config) {
            Ok(format) => format,
            Err(err) => {
                error!("ingest input format: {err}");
                if submit_id != 0 {
                    crate::buffer::wal_writer::fail_request(submit_id, err);
                }
                return;
            }
        };

        let entity_field_dot = transform_snap.record_field_path.clone();

        let mut buf: HashMap<(String, String, String, Option<i64>, String), IngestBufferBatch> =
            HashMap::with_capacity(32);
        // Temporary storage for raw JSON records prior to Arrow batch building
        let mut raw_values: HashMap<
            (String, String, String, Option<i64>, String),
            Vec<IngestRecord>,
        > = HashMap::with_capacity(32);
        // Per-partition CDC row metadata accumulated alongside raw_values
        let mut cdc_row_buf: HashMap<
            (String, String, String, Option<i64>, String),
            Vec<crate::plugins::cdc::WalRowMeta>,
        > = HashMap::new();
        let mut exact_partitions: HashMap<IngestPartitionKey, ExactArrowPartition> =
            HashMap::with_capacity(32);
        let mut exact_plan_cache: HashMap<(String, String), Arc<ExactArrowPlan>> =
            HashMap::with_capacity(8);
        #[cfg(test)]
        let use_exact_arrow = !crate::metrics::ingest_profile::FORCE_LEGACY_INGEST_FOR_BENCHMARK
            .load(std::sync::atomic::Ordering::Relaxed);
        #[cfg(not(test))]
        let use_exact_arrow = true;

        let pipeline_name_cached = config.get_pipeline_name();
        let ingest_pipeline_key = crate::pipeline_backend::pipeline_key(config).ok();
        let mut schema_hash_cache: HashMap<String, SchemaHash> = HashMap::new();
        for ingest_batch in datas.iter() {
            bytes += ingest_batch.data.len() as u64;

            let batch_namespace_override: String = ingest_batch
                .namespace
                .clone()
                .unwrap_or_else(|| pipeline_name_cached.clone());

            let offset_snapshot = match offset_db_clone.snapshot_value(&ingest_batch.offset_key) {
                Ok(snap) => snap,
                Err(err) => {
                    error!(
                        "Offset store read failed for {}:{}: {err}",
                        ingest_batch.offset_key.namespace, ingest_batch.offset_key.partition
                    );
                    if submit_id != 0 {
                        crate::buffer::wal_writer::fail_request(submit_id, err.to_string());
                    }
                    return;
                }
            };
            let is_cdc_batch = cdc_log_batch(ingest_batch.cdc_rows());
            if let Some(key) = ingest_pipeline_key.as_ref() {
                let mutations: Vec<_> = ingest_batch
                    .cdc_rows()
                    .unwrap_or(&[])
                    .iter()
                    .map(|row| row.mutation)
                    .collect();
                let _ =
                    crate::plugins::cdc::observe_pipeline_ingest_mutations(key.clone(), &mutations);
            }
            let track_position = track_offset_position(is_cdc_batch, ingest_batch.offset_pos);

            let payload_text = std::str::from_utf8(&ingest_batch.data).ok();
            let use_ndjson_stream = payload_text
                .map(|text| {
                    ndjson_object_stream_eligible(
                        config,
                        format,
                        text,
                        &entity_field_dot,
                        is_cdc_batch,
                    )
                })
                .unwrap_or(false);

            let flatten_started = Instant::now();
            let flatten_iter = if use_ndjson_stream {
                IngestFlattenIter::from_ndjson(payload_text.unwrap_or(""))
            } else {
                let decode_started = Instant::now();
                let mut records: Vec<Value> =
                    match decode_ingest(config, format, &ingest_batch.data) {
                        Ok(DecodedIngest::Rows(records)) => records,
                        Ok(DecodedIngest::Arrow(batches)) => {
                            ingest_profile::add_decode_ns(
                                decode_started.elapsed().as_nanos() as u64
                            );
                            if flatten {
                                match crate::ingest::schema_arrow::coerced_batches_to_json_values(
                                    &batches,
                                ) {
                                    Ok(records) => records,
                                    Err(err) => {
                                        dl_records.push(DeadletterRecord {
                                            namespace: config.get_pipeline_name(),
                                            record: format!(
                                                "{} {} bytes",
                                                format.as_str(),
                                                ingest_batch.data.len()
                                            ),
                                            error: err.to_string(),
                                            failure_code: "INPUT_FORMAT".to_string(),
                                            event_time: None,
                                            source_uri: ingest_batch.source_uri.clone(),
                                            offset_key: format!(
                                                "{}:{}",
                                                ingest_batch.offset_key.namespace,
                                                ingest_batch.offset_key.partition
                                            ),
                                            offset_pos: 1,
                                        });
                                        continue;
                                    }
                                }
                            } else {
                                if crate::compute::blocks_unflattened_arrow(
                                    crate::compute::has_py(config),
                                    flatten,
                                ) {
                                    dl_records.push(DeadletterRecord {
                                        namespace: config.get_pipeline_name(),
                                        record: format!(
                                            "{} {} bytes",
                                            format.as_str(),
                                            ingest_batch.data.len()
                                        ),
                                        error: crate::compute::PY_UNFLATTENED_ARROW.into(),
                                        failure_code: "PYTHON_COMPUTE".to_string(),
                                        event_time: None,
                                        source_uri: ingest_batch.source_uri.clone(),
                                        offset_key: format!(
                                            "{}:{}",
                                            ingest_batch.offset_key.namespace,
                                            ingest_batch.offset_key.partition
                                        ),
                                        offset_pos: 1,
                                    });
                                    continue;
                                }
                                if let Err(err) = ingest_schema_arrow_batches(
                                    config,
                                    &transform_snap,
                                    &primary_sink_ref,
                                    ingest_batch,
                                    batches,
                                    offset_snapshot.as_ref(),
                                    is_cdc_batch,
                                    track_position,
                                    &mut buf,
                                    &mut schema_hash_cache,
                                    &mut i,
                                    &mut _j,
                                    &mut latest_timestamp,
                                ) {
                                    dl_records.push(DeadletterRecord {
                                        namespace: config.get_pipeline_name(),
                                        record: format!(
                                            "{} {} bytes",
                                            format.as_str(),
                                            ingest_batch.data.len()
                                        ),
                                        error: err,
                                        failure_code: "INPUT_FORMAT".to_string(),
                                        event_time: None,
                                        source_uri: ingest_batch.source_uri.clone(),
                                        offset_key: format!(
                                            "{}:{}",
                                            ingest_batch.offset_key.namespace,
                                            ingest_batch.offset_key.partition
                                        ),
                                        offset_pos: 1,
                                    });
                                }
                                continue;
                            }
                        }
                        Err(err) => {
                            ingest_profile::add_decode_ns(
                                decode_started.elapsed().as_nanos() as u64
                            );
                            let decode_offset_pos = payload_text
                                .map(|text| text.lines().count().max(1) as u64)
                                .unwrap_or(1);
                            dl_records.push(DeadletterRecord {
                                namespace: config.get_pipeline_name(),
                                record: if format.is_text() {
                                    payload_text.unwrap_or("").to_string()
                                } else {
                                    format!("{} {} bytes", format.as_str(), ingest_batch.data.len())
                                },
                                error: err.to_string(),
                                failure_code: "INPUT_FORMAT".to_string(),
                                event_time: None,
                                source_uri: ingest_batch.source_uri.clone(),
                                offset_key: format!(
                                    "{}:{}",
                                    ingest_batch.offset_key.namespace,
                                    ingest_batch.offset_key.partition
                                ),
                                offset_pos: 1,
                            });
                            dl_offsets
                                .entry(ingest_batch.offset_key.clone())
                                .and_modify(|pos| *pos = (*pos).max(decode_offset_pos))
                                .or_insert(decode_offset_pos);
                            continue;
                        }
                    };
                ingest_profile::add_decode_ns(decode_started.elapsed().as_nanos() as u64);
                if Config::debug_enabled() {
                    debug!(
                        "Ingest: decoded {} records for namespace={} format={}",
                        records.len(),
                        batch_namespace_override,
                        format.as_str()
                    );
                }

                if !entity_field_dot.is_empty() {
                    records = match Helpers::process_values(&records, &entity_field_dot) {
                        Some(records) => records,
                        None => Vec::new(),
                    };
                }

                if let Some(cdc_rows) = ingest_batch.cdc_rows() {
                    let logical_count = count_logical_ingest_records(&records);
                    if cdc_rows.len() != logical_count {
                        panic!(
                            "CDC row metadata for {}:{} has {} entries but decoded {} logical records",
                            ingest_batch.offset_key.namespace,
                            ingest_batch.offset_key.partition,
                            cdc_rows.len(),
                            logical_count
                        );
                    }
                }

                IngestFlattenIter::from_decoded(records)
            };
            ingest_profile::add_unwrap_ns(flatten_started.elapsed().as_nanos() as u64);

            let mut cdc_row_idx: usize = 0;

            let mut metadata_snapshot = METADATA.load().clone();
            let mut metadata_versions: HashMap<String, u64> = HashMap::new();
            let fixed_batch_namespace = ingest_batch.namespace.is_some();
            let mut cached_exact_partition_key: Option<IngestPartitionKey> = None;

            let flatten_items: Vec<IngestFlattenItem> = flatten_iter.collect();
            let py_loads = py_loads_admitted(config, offset_db_clone);
            let mut py_out: Option<std::vec::IntoIter<Result<Value, String>>> = None;
            match &py_loads {
                Err(err) => {
                    let decode_offset_pos = ingest_batch.offset_pos.unwrap_or(1);
                    dl_records.push(DeadletterRecord {
                        namespace: config.get_pipeline_name(),
                        record: payload_text.unwrap_or("").to_string(),
                        error: err.clone(),
                        failure_code: "PYTHON_COMPUTE".to_string(),
                        event_time: None,
                        source_uri: ingest_batch.source_uri.clone(),
                        offset_key: format!(
                            "{}:{}",
                            ingest_batch.offset_key.namespace, ingest_batch.offset_key.partition
                        ),
                        offset_pos: decode_offset_pos,
                    });
                    merge_dl_offset_for_key(
                        &mut dl_offsets,
                        &ingest_batch.offset_key,
                        decode_offset_pos,
                    );
                    continue;
                }
                Ok(loads) if loads.is_empty() => {}
                Ok(loads) => {
                    let rows: Vec<Value> = flatten_items
                        .iter()
                        .filter_map(|item| match item {
                            IngestFlattenItem::Row { value, .. } => Some(value.clone()),
                            _ => None,
                        })
                        .collect();
                    match crate::compute::apply_py_records(loads, rows) {
                        Ok(results) => py_out = Some(results.into_iter()),
                        Err(err) => {
                            let decode_offset_pos = ingest_batch.offset_pos.unwrap_or(1);
                            dl_records.push(DeadletterRecord {
                                namespace: config.get_pipeline_name(),
                                record: payload_text.unwrap_or("").to_string(),
                                error: err,
                                failure_code: "PYTHON_COMPUTE".to_string(),
                                event_time: None,
                                source_uri: ingest_batch.source_uri.clone(),
                                offset_key: format!(
                                    "{}:{}",
                                    ingest_batch.offset_key.namespace,
                                    ingest_batch.offset_key.partition
                                ),
                                offset_pos: decode_offset_pos,
                            });
                            merge_dl_offset_for_key(
                                &mut dl_offsets,
                                &ingest_batch.offset_key,
                                decode_offset_pos,
                            );
                            continue;
                        }
                    }
                }
            }

            for item in flatten_items {
                match item {
                    IngestFlattenItem::NotObject { line, offset_pos } => {
                        dl_records.push(DeadletterRecord {
                            namespace: config.get_pipeline_name(),
                            record: line,
                            error: "Source data is not an object or array".to_string(),
                            failure_code: "INPUT_FORMAT".to_string(),
                            event_time: None,
                            source_uri: ingest_batch.source_uri.clone(),
                            offset_key: format!(
                                "{}:{}",
                                ingest_batch.offset_key.namespace,
                                ingest_batch.offset_key.partition
                            ),
                            offset_pos,
                        });
                        merge_dl_offset_for_key(
                            &mut dl_offsets,
                            &ingest_batch.offset_key,
                            offset_pos,
                        );
                        continue;
                    }
                    IngestFlattenItem::ParseError {
                        line,
                        offset_pos,
                        error,
                    } => {
                        dl_records.push(DeadletterRecord {
                            namespace: config.get_pipeline_name(),
                            record: line,
                            error,
                            failure_code: "INPUT_FORMAT".to_string(),
                            event_time: None,
                            source_uri: ingest_batch.source_uri.clone(),
                            offset_key: format!(
                                "{}:{}",
                                ingest_batch.offset_key.namespace,
                                ingest_batch.offset_key.partition
                            ),
                            offset_pos,
                        });
                        merge_dl_offset_for_key(
                            &mut dl_offsets,
                            &ingest_batch.offset_key,
                            offset_pos,
                        );
                        continue;
                    }
                    IngestFlattenItem::Row {
                        line,
                        value: mut record,
                    } => {
                        cdc_row_idx += 1;

                        if let Some(iter) = py_out.as_mut() {
                            match iter.next() {
                                Some(Ok(value)) => record = value,
                                Some(Err(err)) => {
                                    let line_str = match payload_text
                                        .unwrap_or("")
                                        .lines()
                                        .nth(line as usize - 1)
                                    {
                                        Some(line) => line,
                                        None => "",
                                    };
                                    let offset_pos = ingest_batch.offset_pos_for_line(line);
                                    dl_records.push(DeadletterRecord {
                                        namespace: config.get_pipeline_name(),
                                        record: line_str.to_string(),
                                        error: err,
                                        failure_code: "PYTHON_COMPUTE".to_string(),
                                        event_time: None,
                                        source_uri: ingest_batch.source_uri.clone(),
                                        offset_key: format!(
                                            "{}:{}",
                                            ingest_batch.offset_key.namespace,
                                            ingest_batch.offset_key.partition
                                        ),
                                        offset_pos,
                                    });
                                    merge_dl_offset_for_key(
                                        &mut dl_offsets,
                                        &ingest_batch.offset_key,
                                        offset_pos,
                                    );
                                    continue;
                                }
                                None => panic!(
                                    "python compute result count shorter than JSON object rows"
                                ),
                            }
                        }

                        if record.is_null()
                            || (record.is_object() && record.as_object().unwrap().is_empty())
                            || (record.is_array() && record.as_array().unwrap().is_empty())
                        {
                            let line_str =
                                match payload_text.unwrap_or("").lines().nth(line as usize - 1) {
                                    Some(line) => line,
                                    None => "",
                                };

                            let empty_offset_pos = ingest_batch.offset_pos_for_line(line);
                            dl_records.push(DeadletterRecord {
                                namespace: config.get_pipeline_name(),
                                record: line_str.to_string(),
                                error: "Source data is empty".to_string(),
                                failure_code: "EMPTY_RECORD".to_string(),
                                event_time: None,
                                source_uri: ingest_batch.source_uri.clone(),
                                offset_key: format!(
                                    "{}:{}",
                                    ingest_batch.offset_key.namespace,
                                    ingest_batch.offset_key.partition
                                ),
                                offset_pos: empty_offset_pos,
                            });
                            merge_dl_offset_for_key(
                                &mut dl_offsets,
                                &ingest_batch.offset_key,
                                empty_offset_pos,
                            );

                            continue;
                        }

                        let offset_pos = ingest_batch.offset_pos_for_line(line);
                        let inject = config.get_transform_inject_fields();
                        let skpr_time = json_record_event_time(
                            &mut record,
                            &inject,
                            &transform_snap.time_fields,
                            transform_snap.skip_time_parse,
                        );

                        if should_ingest_at_offset(
                            offset_snapshot.as_ref(),
                            is_cdc_batch,
                            track_position,
                            offset_pos,
                        ) {
                            i += 1;

                            let partition_started = Instant::now();
                            let namespace_scratch;
                            let skpr_partition_owned;
                            let skpr_namespace: &str = if fixed_batch_namespace
                                || transform_snap.skip_namespace_field_parse
                            {
                                &batch_namespace_override
                            } else {
                                namespace_scratch = storage_namespace(
                                    config,
                                    &PARSE_NAMESPACE_CACHE.with(|cache| {
                                        let mut namespace_cache = cache.write().unwrap();
                                        Helpers::parse_namespace_field_with_fields(
                                            config,
                                            &record,
                                            batch_namespace_override.clone(),
                                            &mut namespace_cache,
                                            &transform_snap.namespace_fields,
                                        )
                                    }),
                                );
                                &namespace_scratch
                            };

                            let skpr_partition: &str = if transform_snap.skip_partition_parse {
                                EMPTY_PARTITION
                            } else {
                                skpr_partition_owned =
                                    PARTITION_ALLOWED_VALUES_CACHE.with(|cache| {
                                        Helpers::parse_partition_field_with_fields(
                                            config,
                                            &record,
                                            &cache.read().unwrap(),
                                            &transform_snap.partition_fields,
                                        )
                                    });
                                &skpr_partition_owned
                            };

                            let mut skpr_time_bucket: Option<i64> = None;

                            if let Some(event_time) = skpr_time {
                                skpr_time_bucket =
                                    Some(BufferChunker::event_time_bucket(config, event_time));

                                if event_time > latest_timestamp {
                                    latest_timestamp = event_time;
                                }
                            }
                            ingest_profile::add_partition_ns(
                                partition_started.elapsed().as_nanos() as u64,
                            );

                            refresh_metadata_snapshot_for_namespace(
                                skpr_namespace,
                                &mut metadata_snapshot,
                                &mut metadata_versions,
                            );

                            let mut used_exact_arrow = false;
                            if use_exact_arrow {
                                if let Some(ns_metadata) =
                                    metadata_snapshot.metadata.get(skpr_namespace)
                                {
                                    let schema_hash = resolve_partition_schema(
                                        config,
                                        skpr_namespace,
                                        &mut schema_hash_cache,
                                    );
                                    if let Some(plan) = resolve_cached_exact_plan(
                                        &mut exact_plan_cache,
                                        skpr_namespace,
                                        &schema_hash.hash,
                                        ns_metadata.fields.as_ref(),
                                        flatten,
                                        schema_hash.schema.clone(),
                                    ) {
                                        let needs_new_key = cached_exact_partition_key
                                            .as_ref()
                                            .map(|cached| {
                                                cached.0 != primary_sink_ref
                                                    || cached.1 != skpr_namespace
                                                    || cached.2 != skpr_partition
                                                    || cached.3 != skpr_time_bucket
                                                    || cached.4 != schema_hash.hash
                                            })
                                            .unwrap_or(true);
                                        if needs_new_key {
                                            cached_exact_partition_key = Some((
                                                primary_sink_ref.clone(),
                                                skpr_namespace.to_string(),
                                                skpr_partition.to_string(),
                                                skpr_time_bucket.clone(),
                                                schema_hash.hash.clone(),
                                            ));
                                        }
                                        let partition_key = cached_exact_partition_key
                                            .as_ref()
                                            .expect("partition key");
                                        let append_started = Instant::now();
                                        let append_result = append_row_to_exact_partition(
                                            &mut exact_partitions,
                                            partition_key,
                                            plan,
                                            &record,
                                            ns_metadata.fields.as_ref(),
                                            1024,
                                        );
                                        ingest_profile::add_exact_append_ns(
                                            append_started.elapsed().as_nanos() as u64,
                                        );
                                        match append_result {
                                            Ok(()) => {
                                                ingest_profile::add_exact_arrow_rows(1);
                                                let row_cdc_meta =
                                                    ingest_batch.cdc_rows.as_ref().and_then(
                                                        |rows| rows.get(cdc_row_idx - 1).cloned(),
                                                    );
                                                track_partition_offset_with_key(
                                                    &mut buf,
                                                    &primary_sink_ref,
                                                    partition_key,
                                                    &schema_hash,
                                                    skpr_namespace,
                                                    skpr_partition,
                                                    &skpr_time_bucket,
                                                    &ingest_batch.offset_key,
                                                    offset_pos,
                                                    row_cdc_meta,
                                                    &mut cdc_row_buf,
                                                );
                                                used_exact_arrow = true;
                                                _j += 1;
                                            }
                                            Err(_) => {
                                                ingest_profile::add_exact_arrow_fallback_rows(1);
                                            }
                                        }
                                    }
                                }
                            }

                            if used_exact_arrow {
                                continue;
                            }

                            let source = SourceRecord::new(record);
                            let fast_started = Instant::now();
                            let msg = match metadata_snapshot.metadata.get(skpr_namespace) {
                                Some(metadata) => match metadata_snapshot.output(skpr_namespace) {
                                    Ok(output) => fast_path_ingest(
                                        config,
                                        source.inner(),
                                        metadata.fields.as_ref(),
                                        &skpr_namespace,
                                        flatten,
                                        &output,
                                    ),
                                    Err(err) => Err(err.into()),
                                },
                                None => Err(format!(
                                    "Failed to find metadata for namespace: {}",
                                    skpr_namespace
                                )
                                .into()),
                            };
                            ingest_profile::add_fast_path_ns(
                                fast_started.elapsed().as_nanos() as u64
                            );

                            let record_value = match msg {
                                Ok(msg) => msg,
                                Err(_err) => {
                                    let slow_started = Instant::now();
                                    // Simple fallback: single-record slow path
                                    let slow_result = slow_ingest_blocking(
                                        config,
                                        &skpr_namespace,
                                        &source,
                                        flatten,
                                    );
                                    ingest_profile::add_slow_path_ns(
                                        slow_started.elapsed().as_nanos() as u64,
                                    );
                                    match slow_result {
                                        Ok(v) => v,
                                        Err(e) => {
                                            if Config::debug_enabled() {
                                                debug!(
                                                    "Ingest: slow-path failed ns={} err={}",
                                                    skpr_namespace, e
                                                );
                                            }
                                            dl_records.push(DeadletterRecord {
                                                namespace: skpr_namespace.to_string(),
                                                record: source.inner().to_string(),
                                                error: e.message.clone(),
                                                failure_code: e.code.clone(),
                                                event_time: skpr_time,
                                                source_uri: ingest_batch.source_uri.clone(),
                                                offset_key: format!(
                                                    "{}:{}",
                                                    ingest_batch.offset_key.namespace,
                                                    ingest_batch.offset_key.partition
                                                ),
                                                offset_pos,
                                            });
                                            merge_dl_offset_for_key(
                                                &mut dl_offsets,
                                                &ingest_batch.offset_key,
                                                offset_pos,
                                            );
                                            Value::Null
                                        }
                                    }
                                }
                            };

                            // Skip records that failed both fast-path and slow-path evolution
                            if record_value.is_null() {
                                if Config::debug_enabled() {
                                    debug!(
                                        "Ingest: record dropped after evolution ns={} (null)",
                                        skpr_namespace
                                    );
                                }
                                continue;
                            }

                            let normalized = NormalizedRecord::new(record_value);
                            ingest_profile::add_legacy_normalized_rows(1);
                            let row_cdc_meta = ingest_batch
                                .cdc_rows
                                .as_ref()
                                .and_then(|rows| rows.get(cdc_row_idx - 1).cloned());
                            enqueue_legacy_record(
                                config,
                                &mut buf,
                                &mut raw_values,
                                &mut cdc_row_buf,
                                &mut schema_hash_cache,
                                &primary_sink_ref,
                                &skpr_namespace,
                                &skpr_partition,
                                &skpr_time_bucket,
                                source,
                                normalized,
                                &ingest_batch.offset_key,
                                offset_pos,
                                row_cdc_meta,
                            );

                            _j += 1;

                            // Stats tailer removed; no per-record stats emission
                        }
                    }
                }
            }
            if Config::debug_enabled() {
                debug!("Ingest: buffered {} records so far", i);
            }
        }

        // Update metrics early to reflect decode throughput before WAL flush
        let update_result = std::panic::catch_unwind(|| {
            metrics_hot::add_ingested_slow(x);
            metrics_hot::add_messages(i);
            metrics_hot::add_source_bytes(bytes);
            metrics_hot::update_latest_timestamp_max(latest_timestamp as u64);
        });

        if let Err(e) = update_result {
            warn!("Warning: Could not update metrics - {:?}", e);
        }

        // Serialize each entry's normalized JSON into Arrow RecordBatches eagerly
        // (all-or-nothing per batch).
        //
        // Critical invariant: schema discovery/evolution is an ingest-time
        // operation, serialized per namespace by the slow-ingest worker. By the
        // time records reach this point they must already be normalized against
        // a monotonic, backward-compatible schema published from the evolved
        // metadata. This path must not discover schema; a serialization failure
        // here means ingest-time normalization/schema publication missed that
        // invariant and should be handled as data-plane failure, not compaction
        // recovery.
        let arrow_started = Instant::now();
        for (k, entry) in buf.iter_mut() {
            let mut batches: Vec<RecordBatch> = Vec::new();
            if let crate::buffer::segment_file::WalPayload::Arrow(existing) = std::mem::replace(
                &mut entry.payload,
                crate::buffer::segment_file::WalPayload::Arrow(Vec::new()),
            ) {
                batches.extend(existing);
            }
            if let Some(exact) = exact_partitions.remove(k) {
                if !exact.builders.is_empty() {
                    let finish_started = Instant::now();
                    match exact.builders.finish() {
                        Ok(batch) => batches.push(batch),
                        Err(err) => {
                            warn!(
                                "Exact Arrow finish failed for ns={}: {}",
                                entry._namespace, err
                            );
                        }
                    }
                    ingest_profile::add_exact_finish_ns(finish_started.elapsed().as_nanos() as u64);
                }
            }

            let records_vec = raw_values.remove(k).unwrap_or_default();
            if !records_vec.is_empty() {
                let all_indices: Vec<usize> = (0..records_vec.len()).collect();
                let (legacy_batches, failed_indices) =
                    bisect_serialize_indices(entry.schema.clone(), &records_vec, &all_indices);

                if failed_indices.is_empty() {
                    batches.extend(legacy_batches);
                    if let Some(rows) = cdc_row_buf.remove(k) {
                        if !rows.is_empty() {
                            entry.cdc_rows = Some(rows);
                        }
                    }
                } else {
                    let failed_set: std::collections::HashSet<usize> =
                        failed_indices.iter().copied().collect();
                    let success_indices: Vec<usize> = all_indices
                        .into_iter()
                        .filter(|i| !failed_set.contains(i))
                        .collect();

                    batches.extend(legacy_batches);

                    if !batches.is_empty() {
                        if let Some(max_pos) = max_offset_pos_among(&records_vec, &success_indices)
                        {
                            set_entry_offsets_max(entry, max_pos);
                        }
                        if let Some(all_cdc) = cdc_row_buf.remove(k) {
                            if all_cdc.len() == records_vec.len() {
                                let filtered: Vec<_> = success_indices
                                    .iter()
                                    .map(|&i| all_cdc[i].clone())
                                    .collect();
                                if !filtered.is_empty() {
                                    entry.cdc_rows = Some(filtered);
                                }
                            }
                        }
                    } else {
                        cdc_row_buf.remove(k);
                    }

                    let skpr_namespace = entry._namespace.clone();
                    let off_key_str = match entry.offsets.iter().next() {
                        Some((ok, _)) => format!("{}:{}", ok.namespace, ok.partition),
                        None => String::new(),
                    };
                    let arrow_err_msg =
                        "Arrow serialization invariant failed after ingest-time evolution"
                            .to_string();
                    warn!(
                        "{} (ns={}, failed={}, total={})",
                        arrow_err_msg,
                        skpr_namespace,
                        failed_indices.len(),
                        records_vec.len()
                    );
                    for &idx in &failed_indices {
                        let rec = &records_vec[idx];
                        dl_records.push(DeadletterRecord {
                            namespace: skpr_namespace.clone(),
                            record: rec.source.inner().to_string(),
                            error: arrow_err_msg.clone(),
                            failure_code: "ARROW_SERIALIZE".to_string(),
                            event_time: rec._time,
                            source_uri: String::new(),
                            offset_key: off_key_str.clone(),
                            offset_pos: rec._offset_pos,
                        });
                    }
                    merge_dl_offsets_for_records(
                        &mut dl_offsets,
                        entry,
                        &records_vec,
                        &failed_indices,
                    );
                    if Config::debug_enabled() {
                        debug!(
                            "Serialize bisect: ns={} deadlettered={} succeeded={}",
                            entry._namespace,
                            failed_indices.len(),
                            success_indices.len()
                        );
                    }
                }
            }

            if batches.is_empty() {
                if let Some(rows) = cdc_row_buf.remove(k) {
                    if !rows.is_empty() {
                        entry.cdc_rows = Some(rows);
                    }
                }
                continue;
            }

            match merge_record_batches(entry.schema.clone(), batches) {
                Ok(merged) => {
                    let snapshot = METADATA.load();
                    let empty = Vec::new();
                    let log = snapshot
                        .alters
                        .get(&entry._namespace)
                        .map(Vec::as_slice)
                        .unwrap_or(&empty);
                    let select = match crate::helpers::offsets::live_kv_for(
                        &config.skippr_store_dir(),
                    ) {
                        Some((kv, _)) => {
                            match crate::compute::stateless_for_namespace(
                                kv.as_ref(),
                                &config.get_workspace_name(),
                                &config.get_pipeline_name(),
                                &entry._namespace,
                            ) {
                                Ok(select) => select,
                                Err(err) => {
                                    warn!(
                                        "compute journal load failed for ns={}: {err}; skipping batch",
                                        entry._namespace
                                    );
                                    continue;
                                }
                            }
                        }
                        None => None,
                    };
                    let cdc = take_cdc_sidecar(entry.cdc_rows.take(), cdc_row_buf.remove(k));
                    let merged = if merged.len() == 1 {
                        merged.into_iter().next().unwrap()
                    } else {
                        match arrow::compute::concat_batches(&entry.schema, &merged) {
                            Ok(batch) => batch,
                            Err(err) => {
                                warn!(
                                    "Failed to concat record batches for ns={}: {}",
                                    entry._namespace, err
                                );
                                continue;
                            }
                        }
                    };
                    let event_time = config.get_transform_event_time();
                    let (merged, cdc) = if event_time.trim().is_empty() {
                        (merged, cdc)
                    } else {
                        let col = event_time.split(',').next().unwrap_or("").trim();
                        match crate::compute::drop_invalid_event_times(merged, cdc, col) {
                            Ok((aligned, dropped)) => {
                                if dropped > 0 {
                                    dl_records.push(DeadletterRecord {
                                        namespace: entry._namespace.clone(),
                                        record: format!("{dropped} rows"),
                                        error: "null or unparsable event_time".into(),
                                        failure_code: "EVENT_TIME".into(),
                                        event_time: None,
                                        source_uri: String::new(),
                                        offset_key: String::new(),
                                        offset_pos: 0,
                                    });
                                }
                                (aligned.batch, aligned.cdc)
                            }
                            Err(err) => {
                                warn!(
                                    "event_time filter failed for ns={}: {}",
                                    entry._namespace, err
                                );
                                continue;
                            }
                        }
                    };
                    let input_rows = merged.num_rows();
                    let transform_started = Instant::now();
                    match crate::compute::apply_stateless(log, select.as_ref(), merged, cdc) {
                        Ok(aligned) => {
                            let rows = aligned.batch.num_rows();
                            crate::metrics::counters::add_stream_transform_records(rows as u64);
                            crate::helpers::perf::emit(
                                "stream_transform",
                                serde_json::json!({
                                    "elapsed_ms": transform_started.elapsed().as_millis() as u64,
                                    "rows": rows,
                                    "input_rows": input_rows,
                                }),
                            );
                            entry.schema = aligned.batch.schema();
                            entry._schema_fingerprint =
                                crate::converters::skippr_arrow::stable_schema_fingerprint(
                                    &entry.schema,
                                );
                            entry.payload =
                                crate::buffer::segment_file::WalPayload::Arrow(vec![aligned.batch]);
                            entry.cdc_rows = aligned.cdc;
                        }
                        Err(err) => {
                            crate::metrics::counters::add_stream_transform_failure(1);
                            warn!(
                                "stateless compute failed for ns={}: {}",
                                entry._namespace, err
                            );
                            if submit_id != 0 {
                                crate::buffer::wal_writer::fail_request(
                                    submit_id,
                                    format!(
                                        "stateless compute failed for namespace {}: {}",
                                        entry._namespace, err
                                    ),
                                );
                            }
                            return;
                        }
                    }
                }
                Err(err) => {
                    warn!(
                        "Failed to merge record batches for ns={}: {}",
                        entry._namespace, err
                    );
                }
            }
        }
        ingest_profile::add_arrow_json_ns(arrow_started.elapsed().as_nanos() as u64);

        for (k, entry) in buf.iter_mut() {
            if !entry.payload.is_empty() {
                continue;
            }
            if let Some(rows) = cdc_row_buf.remove(k) {
                if !rows.is_empty() {
                    entry.cdc_rows = Some(rows);
                }
            }
        }

        if !commit_deadletters(
            config,
            offset_db_clone,
            submit_id,
            &mut buf,
            dl_records,
            dl_offsets,
        ) {
            return;
        }

        // Batch write: aggregate all partition batches and enqueue once for the WAL writer.
        let all_batches: Vec<IngestBufferBatch> = buf.into_values().collect();
        if Config::debug_enabled() {
            debug!(
                "Ingest: final buffered partition count before WAL flush = {}",
                all_batches.len()
            );
        }
        if !all_batches.is_empty() {
            if Config::debug_enabled() || Config::log_wal_enabled() {
                let total_batches: usize = all_batches
                    .iter()
                    .map(|e| match &e.payload {
                        crate::buffer::segment_file::WalPayload::Arrow(batches) => batches.len(),
                        WalPayload::Copy(part) => part.rows() as usize,
                    })
                    .sum();
                let total_offsets: usize =
                    all_batches.iter().map(|batch| batch.offsets.len()).sum();
                let partition_sample: Vec<String> = all_batches
                    .iter()
                    .take(3)
                    .map(|batch| {
                        format!(
                            "{}/{}/offsets={}",
                            batch._namespace,
                            batch._partition,
                            batch.offsets.len()
                        )
                    })
                    .collect();
                info!(
                    "Ingest: enqueueing {} record batches across {} partitions with {} offsets sample_partitions={:?}",
                    total_batches,
                    all_batches.len(),
                    total_offsets,
                    partition_sample
                );
            }
            let arrow_bytes = all_batches
                .iter()
                .map(|batch| batch.payload.estimated_bytes() as usize)
                .sum::<usize>();
            let raw_bytes = datas.iter().map(|batch| batch.bytes).sum::<usize>();
            let (done_tx, _done_rx) = tokio::sync::oneshot::channel();
            let unit = crate::buffer::wal_writer::WalCommitUnit {
                submit_id,
                batches: all_batches,
                offsets_db: offset_db_clone.clone(),
                raw_bytes,
                arrow_bytes,
                done: done_tx,
            };
            let wal_started = Instant::now();
            if let Err(err) = handle.block_on(crate::buffer::wal_writer::submit(unit)) {
                error!("Ingest: WAL writer enqueue failed: {}", err);
                panic!("WAL writer enqueue failed: {err}");
            }
            ingest_profile::add_wal_enqueue_ns(wal_started.elapsed().as_nanos() as u64);
        } else if submit_id != 0 {
            crate::buffer::wal_writer::complete_request_without_wal(submit_id);
        }
    }

    /// Benchmark/test entrypoint for local ingest profiling.
    #[cfg(test)]
    pub fn run_process_batch_for_benchmark(
        config: &Config,
        datas: &[IngestBatch],
        offset_db: &Arc<Offsets>,
        shared_output: Arc<Box<dyn DataSink + Send + Sync>>,
        submit_id: u64,
    ) {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("benchmark runtime");
        crate::buffer::wal_writer::start(config, 1);
        let handle = rt.handle().clone();
        Self::process_batch(
            config,
            &Arc::new(datas.to_vec()),
            offset_db,
            handle,
            shared_output,
            submit_id,
        );
        rt.block_on(async {
            let _ = crate::buffer::wal_writer::flush_and_drain(config, offset_db.clone()).await;
        });
    }

    fn published_arrow_schema(
        config: &Config,
        pipeline: &PipelineMetadata,
        skpr_namespace: &str,
    ) -> Result<Arc<arrow::datatypes::Schema>, ArrowError> {
        let output_metadata = crate::runtime_plugins::schema_state::published_output_metadata(
            config,
            pipeline,
            skpr_namespace,
        )
        .map_err(|err| ArrowError::ExternalError(Box::new(std::io::Error::other(err))))?
        .ok_or_else(|| {
            ArrowError::ExternalError(Box::new(std::io::Error::other(format!(
                "published dest schema is missing namespace '{skpr_namespace}'"
            ))))
        })?;
        convert_skippr_to_arrow(output_metadata.fields).map(Arc::new)
    }

    /// Dest Arrow from `output()` is the published schema. ALTER rename/drop/merge
    /// is not a field-name superset of source; the cache always takes the fold.
    fn install_dest_arrow_schema(
        skpr_namespace: &str,
        dest: &Arc<arrow::datatypes::Schema>,
        pipeline: &PipelineMetadata,
    ) -> bool {
        use dashmap::mapref::entry::Entry;
        let new_hash = crate::converters::skippr_arrow::stable_schema_fingerprint(dest);
        let mut did_update_schema = false;
        match ARROW_SCHEMA.entry(skpr_namespace.to_string()) {
            Entry::Occupied(o) => {
                let prev = o.get().load();
                let prev_hash = crate::converters::skippr_arrow::stable_schema_fingerprint(&prev);
                if prev_hash != new_hash {
                    o.get().store(dest.clone());
                    did_update_schema = true;
                }
            }
            Entry::Vacant(v) => {
                v.insert(arc_swap::ArcSwap::from(dest.clone()));
                did_update_schema = true;
            }
        }
        if did_update_schema {
            // Fast ingest fills source JSON keys (`IngestKeys` maps dest names
            // back to source). `apply_log` is the dest fold after serialize.
            if let Some(ns_meta) = pipeline.metadata.get(skpr_namespace) {
                let template = create_default_nested_message(&ns_meta.fields);
                DEFAULT_NESTED_MESSAGE.insert(skpr_namespace.to_string(), Arc::new(template));
            }
            let entry = ARROW_SCHEMA_VERSION
                .entry(skpr_namespace.to_string())
                .or_insert_with(|| AtomicU64::new(0));
            entry.fetch_add(1, Ordering::Release);
            bump_pipeline_schema_version();
        }
        did_update_schema
    }

    pub fn prepare_arrow_schema_with_metadata(
        config: &Config,
        skpr_namespace: &str,
        pipeline: &PipelineMetadata,
    ) -> Result<Arc<arrow::datatypes::Schema>, ArrowError> {
        let dest = Self::published_arrow_schema(config, pipeline, skpr_namespace)?;
        Self::install_dest_arrow_schema(skpr_namespace, &dest, pipeline);
        SCHEMA_READY
            .entry(skpr_namespace.to_string())
            .or_insert_with(|| AtomicBool::new(true))
            .store(true, Ordering::Relaxed);
        Ok(dest)
    }
}

#[cfg(test)]
mod cdc_sidecar_tests {
    use super::*;
    use crate::plugins::cdc::{MutationKind, WalRowMeta};

    fn update_meta() -> WalRowMeta {
        WalRowMeta::new(MutationKind::Update, b"e1".to_vec(), b"e1".to_vec())
    }

    #[test]
    fn take_cdc_sidecar_keeps_rows_already_moved_onto_the_entry() {
        let attached = Some(vec![update_meta()]);
        let got = take_cdc_sidecar(attached, None).expect("sidecar");
        assert_eq!(got[0].mutation, MutationKind::Update);
    }

    #[test]
    fn take_cdc_sidecar_falls_back_to_the_partition_buffer() {
        let leftover = Some(vec![update_meta()]);
        let got = take_cdc_sidecar(None, leftover).expect("sidecar");
        assert_eq!(got[0].mutation, MutationKind::Update);
    }

    #[test]
    fn exact_arrow_success_still_tracks_cdc_sidecar() {
        use arrow::datatypes::{DataType, Field, Schema};
        use std::collections::HashMap;
        use std::sync::Arc;

        let mut buf = HashMap::new();
        let mut cdc_row_buf = HashMap::new();
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Utf8, true)]));
        let schema_hash = SchemaHash {
            schema,
            hash: "1".into(),
        };
        let key = (
            "sink".to_string(),
            "ns".to_string(),
            "p".to_string(),
            None,
            "1".to_string(),
        );
        track_partition_offset_with_key(
            &mut buf,
            "sink",
            &key,
            &schema_hash,
            "ns",
            "p",
            &None,
            &OffsetKey::new("ns", "p"),
            1,
            Some(update_meta()),
            &mut cdc_row_buf,
        );
        assert_eq!(cdc_row_buf[&key][0].mutation, MutationKind::Update);
        assert!(buf.contains_key(&key));
    }
}

#[cfg(test)]
mod warm_output_schemas_tests {
    use super::*;
    use crate::discover::{Metadata, PipelineMetadata, SkipprDataType};
    use crate::helpers::configuration::{Pipeline, Skippr};
    use crate::helpers::wal_storage::ElStorageMode;
    use serial_test::serial;
    use std::path::Path;
    use std::sync::Arc;

    struct RestoreMetadata(Arc<PipelineMetadata>);

    impl Drop for RestoreMetadata {
        fn drop(&mut self) {
            METADATA.store(Arc::clone(&self.0));
        }
    }

    fn evolution_config(dir: &Path) -> Config {
        std::fs::create_dir_all(dir).unwrap();
        let mut config = Config::new();
        config.skippr = Some(Skippr {
            workspace: Some("evolve".into()),
            skipprd_el_storage_mode: Some(ElStorageMode::Local),
            ..Skippr::default()
        });
        config.pipelines.insert(
            "orders".into(),
            Pipeline {
                data_dir: Some(dir.display().to_string()),
                ..Pipeline::default()
            },
        );
        config.bind_pipeline("orders")
    }

    fn evolved_rides(config: &Config, namespace: &str) -> PipelineMetadata {
        let mut pipeline = PipelineMetadata::new(config);
        let mut root = Metadata::new_with_type(SkipprDataType::Record, namespace);
        root.set_field(
            "price",
            Metadata::new_with_type(SkipprDataType::Double, "price"),
        );
        root.set_field(
            "price_string",
            Metadata::new_with_type(SkipprDataType::String, "price_string"),
        );
        pipeline.metadata.insert(namespace.to_string(), root);
        pipeline
            .normalize_namespace(namespace)
            .expect("field identity");
        pipeline
    }

    fn hub_namespace_metadata(ns: &str) -> Metadata {
        let mut meta = Metadata::new_with_type(SkipprDataType::Record, ns);
        meta.set_field(
            "keyword",
            Metadata::new_with_type(SkipprDataType::String, "keyword"),
        );
        meta.set_field(
            "search_volume",
            Metadata::new_with_type(SkipprDataType::Integer, "search_volume"),
        );
        meta
    }

    #[tokio::test]
    async fn warm_from_tokio_runtime_does_not_panic_with_multiple_namespaces() {
        let mut pipeline = PipelineMetadata::new(&Config::new());
        for ns in ["stripe_charges", "stripe_customers"] {
            pipeline
                .metadata
                .insert(ns.to_string(), hub_namespace_metadata(ns));
        }
        METADATA.store(Arc::new(pipeline));

        warm_output_schemas_for_metadata(&Config::new(), &METADATA.load())
            .await
            .unwrap();
    }

    #[test]
    fn prepare_arrow_schema_publishes_folded_alter_names() {
        use crate::discover::schema_alter::{
            AlterColumn, AlterOrigin, CanonicalAlter, CommittedAlter, FlattenMode,
            MigrationDirection, MigrationId, OutputName,
        };

        let mut root = Metadata::new().unwrap();
        let mut region = Metadata::new_with_type(SkipprDataType::String, "region");
        region.field_id = 1;
        root.fields.insert("region".into(), region);
        let nested = OutputName::parse_sql(FlattenMode::Nested, "region").unwrap();
        let mut pipeline = PipelineMetadata::new(&Config::new());
        pipeline.flattened = false;
        pipeline.metadata.insert("orders".into(), root);
        pipeline.alters.insert(
            "orders".into(),
            vec![CommittedAlter {
                origin: AlterOrigin {
                    migration: MigrationId::new("m"),
                    direction: MigrationDirection::Up,
                },
                seq: 0,
                alter: CanonicalAlter::Rename {
                    column: AlterColumn {
                        name: nested,
                        id: 1,
                        ty: SkipprDataType::String,
                    },
                    to_leaf: "region_code".into(),
                },
            }],
        );
        let schema =
            Ingest::prepare_arrow_schema_with_metadata(&Config::new(), "orders", &pipeline)
                .expect("schema");
        let names: Vec<_> = schema.fields().iter().map(|f| f.name().as_str()).collect();
        assert!(names.contains(&"region_code"), "{names:?}");
        assert!(!names.contains(&"region"), "{names:?}");
    }

    #[test]
    fn prepare_arrow_schema_replaces_cached_source_after_rename() {
        use crate::discover::schema_alter::{
            AlterColumn, AlterOrigin, CanonicalAlter, CommittedAlter, FlattenMode,
            MigrationDirection, MigrationId, OutputName,
        };

        ARROW_SCHEMA.remove("orders");
        DEFAULT_NESTED_MESSAGE.remove("orders");
        let mut root = Metadata::new().unwrap();
        let mut region = Metadata::new_with_type(SkipprDataType::String, "region");
        region.field_id = 1;
        root.fields.insert("region".into(), region);
        let mut source = PipelineMetadata::new(&Config::new());
        source.flattened = false;
        source.metadata.insert("orders".into(), root.clone());
        let before = Ingest::prepare_arrow_schema_with_metadata(&Config::new(), "orders", &source)
            .expect("source schema");
        let before_names: Vec<_> = before.fields().iter().map(|f| f.name().as_str()).collect();
        assert_eq!(before_names, vec!["region"]);

        let nested = OutputName::parse_sql(FlattenMode::Nested, "region").unwrap();
        source.alters.insert(
            "orders".into(),
            vec![CommittedAlter {
                origin: AlterOrigin {
                    migration: MigrationId::new("m"),
                    direction: MigrationDirection::Up,
                },
                seq: 0,
                alter: CanonicalAlter::Rename {
                    column: AlterColumn {
                        name: nested,
                        id: 1,
                        ty: SkipprDataType::String,
                    },
                    to_leaf: "region_code".into(),
                },
            }],
        );
        let after = Ingest::prepare_arrow_schema_with_metadata(&Config::new(), "orders", &source)
            .expect("dest schema");
        let after_names: Vec<_> = after.fields().iter().map(|f| f.name().as_str()).collect();
        assert_eq!(after_names, vec!["region_code"]);
        let cached = ARROW_SCHEMA.get("orders").expect("cached dest").load();
        let cached_names: Vec<_> = cached.fields().iter().map(|f| f.name().as_str()).collect();
        assert_eq!(cached_names, vec!["region_code"]);
        let template = DEFAULT_NESTED_MESSAGE
            .get("orders")
            .expect("source ingest template");
        let obj = template.as_object().expect("object template");
        assert!(obj.contains_key("region"), "{obj:?}");
        assert!(!obj.contains_key("region_code"), "{obj:?}");
    }

    #[test]
    fn prepare_arrow_schema_fails_when_published_dest_is_missing() {
        crate::runtime_plugins::schema_state::clear_runtime_source_schema_state();
        let pipeline = PipelineMetadata::new(&Config::new());
        let err =
            Ingest::prepare_arrow_schema_with_metadata(&Config::new(), "no_such_ns", &pipeline)
                .expect_err("missing dest");
        let msg = err.to_string();
        assert!(
            msg.contains("missing namespace") || msg.contains("no_such_ns"),
            "{msg}"
        );
    }

    #[test]
    fn dest_arrow_prepare_errors_are_not_discarded() {
        let src = include_str!("ingest_work.rs");
        let prod = src
            .split("#[cfg(test)]\nmod cdc_sidecar_tests")
            .next()
            .expect("production ingest_work");
        let discarded = format!("let _ = {}", "Ingest::prepare_arrow_schema_with_metadata");
        assert!(
            !prod.contains(&discarded),
            "dest fold Result must not be discarded"
        );
        assert!(
            !prod.contains("is_schema_superset"),
            "ALTER dest Arrow is not a source-name superset; install the fold"
        );
        let arrow = include_str!("converters/skippr_arrow.rs");
        assert!(
            !arrow.contains("fn is_schema_superset"),
            "superset gate is deleted; dest publish always installs the fold"
        );
        let warm = src
            .split("pub(crate) async fn warm_output_schemas_for_metadata")
            .nth(1)
            .expect("warm");
        let body = &warm[..warm.find("#[cfg(test)]").unwrap_or(warm.len())];
        assert!(
            body.contains("-> Result<(), String>"),
            "warm must fail closed"
        );
        assert!(
            body.contains("map_err(|err| err.to_string())?"),
            "warm must surface dest fold errors"
        );
        assert!(
            !body.contains("sync_output_schema"),
            "warm must not publish dest schema; compact creates tables"
        );
        assert!(
            !body.contains("warn!"),
            "must not warn-and-continue past dest fold errors"
        );
    }

    #[test]
    fn evolved_schema_persists_before_dest_arrow_install() {
        let src = include_str!("ingest_work.rs");
        let body = src
            .split("pub(crate) async fn publish_evolved_namespace")
            .nth(1)
            .expect("publish_evolved_namespace");
        let body = &body[..body
            .find("fn ensure_slow_ingest_worker")
            .unwrap_or(body.len())];
        let persist = body.find("set_metadata").expect("persist");
        let memory = body.find("METADATA.store").expect("memory install");
        let arrow = body
            .find("prepare_arrow_schema_with_metadata")
            .expect("arrow install");
        let validate = body.find("published_arrow_schema").expect("validate");
        assert!(validate < persist, "dest must be publishable before commit");
        assert!(persist < memory, "Fjall commit precedes memory dest");
        assert!(memory < arrow, "Arrow install follows the committed schema");
        let worker = src
            .split("if updated.is_evolved()")
            .nth(1)
            .expect("evolved branch");
        let worker = &worker[..worker.find("} else {").unwrap_or(worker.len())];
        assert!(
            worker.contains("publish_evolved_namespace"),
            "the evolved branch must publish through the committed schema"
        );
    }

    #[tokio::test]
    #[serial]
    async fn evolved_publish_commits_the_sibling_then_installs_matching_arrow() {
        let _restore = RestoreMetadata(Arc::clone(&METADATA.load()));
        let dir = tempfile::tempdir().expect("temp data dir");
        let config = evolution_config(dir.path());
        let pipeline = evolved_rides(&config, "rides");
        publish_evolved_namespace(&config, "rides", &pipeline)
            .await
            .expect("evolved schema publishes");

        let (store, _) = crate::helpers::offsets::store_for_config(&config).expect("store");
        let loaded = crate::helpers::schema_store::load_pipeline_schema(
            store.as_ref(),
            &config.get_pipeline_name(),
        )
        .expect("load")
        .expect("schema family");
        assert!(
            loaded
                .metadata
                .get("rides")
                .expect("rides")
                .fields
                .contains_key("price_string"),
            "type-split sibling must be in the Skippr Store before dest Arrow is used"
        );
        let installed = ARROW_SCHEMA.get("rides").expect("dest arrow").load();
        assert!(
            installed.field_with_name("price_string").is_ok(),
            "dest arrow fields: {:?}",
            installed.fields()
        );
        let from_store =
            Ingest::published_arrow_schema(&config, &loaded, "rides").expect("store dest arrow");
        assert_eq!(
            crate::converters::skippr_arrow::stable_schema_fingerprint(&installed),
            crate::converters::skippr_arrow::stable_schema_fingerprint(&from_store),
            "installed dest Arrow must be the schema that was committed"
        );
    }

    #[tokio::test]
    #[serial]
    async fn failed_schema_commit_does_not_install_dest_arrow() {
        let _restore = RestoreMetadata(Arc::clone(&METADATA.load()));
        let dir = tempfile::tempdir().expect("temp data dir");
        let config = evolution_config(dir.path());
        let data_dir = config.try_data_dir().expect("data dir");
        std::fs::write(format!("{data_dir}/skippr-store"), b"not a fjall store")
            .expect("block the store path");
        let pipeline = evolved_rides(&config, "rides_blocked");
        let before = namespace_schema_version("rides_blocked");
        let err = publish_evolved_namespace(&config, "rides_blocked", &pipeline)
            .await
            .expect_err("store commit must fail");
        assert!(!err.is_empty(), "{err}");
        assert_eq!(namespace_schema_version("rides_blocked"), before);
        assert!(
            ARROW_SCHEMA.get("rides_blocked").is_none(),
            "a failed commit must not publish dest Arrow"
        );
        assert!(
            METADATA.load().metadata.get("rides_blocked").is_none(),
            "a failed commit must not publish in-memory metadata"
        );
    }

    #[tokio::test]
    async fn warm_output_schemas_fails_closed_on_flatten_mismatch() {
        use crate::discover::schema_alter::{
            AlterColumn, AlterOrigin, CanonicalAlter, CommittedAlter, FlattenMode,
            MigrationDirection, MigrationId, OutputName,
        };

        let mut root = Metadata::new().unwrap();
        let mut region = Metadata::new_with_type(SkipprDataType::String, "region");
        region.field_id = 1;
        root.fields.insert("region".into(), region);
        let nested = OutputName::parse_sql(FlattenMode::Nested, "region").unwrap();
        let mut pipeline = PipelineMetadata::new(&Config::new());
        pipeline.flattened = true;
        pipeline.metadata.insert("orders".into(), root);
        pipeline.alters.insert(
            "orders".into(),
            vec![CommittedAlter {
                origin: AlterOrigin {
                    migration: MigrationId::new("m"),
                    direction: MigrationDirection::Up,
                },
                seq: 0,
                alter: CanonicalAlter::Rename {
                    column: AlterColumn {
                        name: nested,
                        id: 1,
                        ty: SkipprDataType::String,
                    },
                    to_leaf: "region_code".into(),
                },
            }],
        );
        let err = warm_output_schemas_for_metadata(&Config::new(), &pipeline)
            .await
            .unwrap_err();
        assert!(
            err.to_lowercase().contains("flatten") || err.contains("Flatten"),
            "{err}"
        );
    }
}

#[cfg(test)]
mod ndjson_flatten_iter_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ndjson_flatten_iter_yields_object_rows() {
        let payload = format!("{}\n", json!({"id": "row-1", "value": 1}));
        let mut iter = IngestFlattenIter::from_ndjson(&payload);
        let item = iter.next().expect("one row");
        assert!(matches!(item, IngestFlattenItem::Row { .. }));
        assert!(iter.next().is_none());
    }
}

#[cfg(test)]
mod empty_ingest_tasks_tests {
    use super::*;

    fn file_json_discover_config(dir: &std::path::Path, pipeline: &str) -> Config {
        let config: Config = serde_json::from_value(serde_json::json!({
            "skippr": { "workspace": "ws", "store": { "type": "fjall" } },
            "pipelines": {
                pipeline: {
                    "data_source": "data_sources.sample",
                    "data_dir": dir.to_str().unwrap()
                }
            },
            "data_sources": {
                "sample": { "File": { "path": dir.join("source").to_str().unwrap(), "format": "json" } }
            }
        }))
        .unwrap();
        config.bind_pipeline(pipeline)
    }

    fn json_file_discover_batch(
        path: &str,
        payload: &str,
        namespace: Option<String>,
    ) -> IngestBatch {
        let data = payload.as_bytes().to_vec();
        IngestBatch {
            offset_key: OffsetKey::new("source", path),
            bytes: data.len(),
            data,
            offset_pos: None,
            source_uri: String::new(),
            namespace,
            cdc_rows: None,
        }
    }

    fn discover_json_file(config: &Config, batch: IngestBatch) {
        Ingest::reset_discovery_progress();
        let ingest = Ingest::new_for_execution(config, RuntimeExecutionMode::Discover);
        let mut tasks = IngestTasks::new();
        let offsets =
            Arc::new(crate::helpers::offsets::Offsets::init(config).expect("offset DB init"));
        let noop: Box<dyn crate::plugins::DataSink + Send + Sync> =
            Box::new(crate::plugins::NoopOutputPlugin);
        let output = Arc::new(noop);
        tasks.add(IngestTask::new(
            vec![batch],
            offsets.clone(),
            output.clone(),
        ));
        ingest.ingest_file(config, &Arc::new(tasks), &offsets, output);
    }

    #[test]
    fn file_json_discover_pins_dest_namespace_not_file_extension() {
        let _guard = crate::metadata_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let config = file_json_discover_config(dir.path(), "perf_cell");
        METADATA.store(Arc::new(PipelineMetadata::new(&config)));
        discover_json_file(
            &config,
            json_file_discover_batch(
                "/tmp/work/source/events.json",
                "{\"id\":1,\"name\":\"a\",\"amount\":10}\n",
                None,
            ),
        );
        let metadata = METADATA.load();
        assert!(
            metadata.metadata.contains_key("perf_cell"),
            "File discover dest namespace must match sync (pipeline when batch.namespace is None); keys={:?}",
            metadata.metadata.keys().collect::<Vec<_>>()
        );
        assert!(
            !metadata.metadata.contains_key("json"),
            "File discover must not treat the file extension as a namespace; keys={:?}",
            metadata.metadata.keys().collect::<Vec<_>>()
        );
        let ns = metadata.metadata.get("perf_cell").unwrap();
        let mut names: Vec<String> = ns.fields.keys().cloned().collect();
        names.sort();
        assert_eq!(
            names,
            vec!["amount", "id", "name"],
            "File JSON discover must persist the dest columns sync uses; fields={:?}",
            ns.fields
                .iter()
                .map(|(k, f)| (k.clone(), f.out_field_name.clone(), f.field_id))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn file_json_discover_keeps_plugin_namespace_override() {
        let _guard = crate::metadata_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let config = file_json_discover_config(dir.path(), "perf_cell");
        METADATA.store(Arc::new(PipelineMetadata::new(&config)));
        discover_json_file(
            &config,
            json_file_discover_batch(
                "/tmp/work/source/events.json",
                "{\"id\":1}\n",
                Some("orders".into()),
            ),
        );
        let metadata = METADATA.load();
        assert!(
            metadata.metadata.contains_key("orders"),
            "explicit IngestBatch.namespace is dest identity; keys={:?}",
            metadata.metadata.keys().collect::<Vec<_>>()
        );
        assert!(!metadata.metadata.contains_key("json"));
        assert!(!metadata.metadata.contains_key("perf_cell"));
    }

    #[test]
    fn file_json_discover_acks_sample_batches_without_wal() {
        let _guard = crate::metadata_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let config = file_json_discover_config(dir.path(), "perf_cell");
        METADATA.store(Arc::new(PipelineMetadata::new(&config)));
        Ingest::reset_discovery_progress();
        let ingest = Ingest::new_for_execution(&config, RuntimeExecutionMode::Discover);
        let mut tasks = IngestTasks::new();
        let offsets =
            Arc::new(crate::helpers::offsets::Offsets::init(&config).expect("offset DB init"));
        let noop: Box<dyn crate::plugins::DataSink + Send + Sync> =
            Box::new(crate::plugins::NoopOutputPlugin);
        let output = Arc::new(noop);
        let submit_id = 9_100_001;
        let mut rx = crate::buffer::wal_writer::register_request_ack(submit_id, 1);
        tasks.add(
            IngestTask::new(
                vec![json_file_discover_batch(
                    "/tmp/work/source/events.json",
                    "{\"id\":1}\n",
                    None,
                )],
                offsets.clone(),
                output.clone(),
            )
            .with_submit_id(submit_id),
        );
        ingest.ingest_file(&config, &Arc::new(tasks), &offsets, output);
        assert_eq!(
            rx.try_recv()
                .expect("Discover must ack File sample batches without WAL"),
            Ok(())
        );
    }

    #[test]
    fn ingest_file_empty_tasks_in_discover_mode_does_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let config: Config = serde_json::from_value(serde_json::json!({
            "skippr": { "workspace": "ws", "store": { "type": "fjall" } },
            "pipelines": {
                "orders": {
                    "data_source": "data_sources.sample",
                    "data_dir": dir.path().to_str().unwrap()
                }
            },
            "data_sources": {
                "sample": { "S3": { "s3_bucket": "b", "s3_prefix": "p" } }
            }
        }))
        .unwrap();
        let config = config.bind_pipeline("orders");
        let ingest = Ingest::new_for_execution(&config, RuntimeExecutionMode::Discover);
        let empty_tasks = Arc::new(IngestTasks::new());

        let offsets =
            Arc::new(crate::helpers::offsets::Offsets::init(&config).expect("offset DB init"));
        let noop: Box<dyn crate::plugins::DataSink + Send + Sync> =
            Box::new(crate::plugins::NoopOutputPlugin);
        let output = Arc::new(noop);

        ingest.ingest_file(&config, &empty_tasks, &offsets, output);
    }
}

#[cfg(test)]
mod ingest_shutdown_tests {
    use super::*;
    use std::sync::atomic::Ordering;

    fn shutdown_test_config(dir: &std::path::Path) -> Config {
        let config: Config = serde_json::from_value(serde_json::json!({
            "skippr": { "workspace": "ws", "store": { "type": "fjall" } },
            "pipelines": {
                "p": {
                    "data_source": "data_sources.sample",
                    "data_dir": dir.to_str().unwrap()
                }
            },
            "data_sources": {
                "sample": { "File": { "path": dir.join("source").to_str().unwrap(), "format": "json" } }
            }
        }))
        .unwrap();
        config.bind_pipeline("p")
    }

    fn idle_ingest(dir: &std::path::Path) -> Ingest {
        let config = shutdown_test_config(dir);
        Ingest::new_for_execution(&config, RuntimeExecutionMode::Discover)
    }

    #[cfg(target_os = "linux")]
    fn comm_equals(comm: &str, name: &str) -> bool {
        let comm = comm.trim();
        comm == name || (comm.len() == 15 && name.starts_with(comm))
    }

    #[cfg(target_os = "linux")]
    fn named_thread_count(name: &str) -> usize {
        let Ok(entries) = std::fs::read_dir("/proc/self/task") else {
            return 0;
        };
        entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                std::fs::read_to_string(entry.path().join("comm"))
                    .ok()
                    .is_some_and(|comm| comm_equals(&comm, name))
            })
            .count()
    }

    #[cfg(target_os = "linux")]
    fn wait_named_thread_count_at_most(name: &str, max: usize) {
        for _ in 0..100_000 {
            if named_thread_count(name) <= max {
                return;
            }
            std::thread::yield_now();
        }
        panic!(
            "{name} threads still {} after ingest drop (max {max})",
            named_thread_count(name)
        );
    }

    #[test]
    fn idle_drop_joins_the_monitor() {
        let dir = tempfile::tempdir().unwrap();
        let ingest = idle_ingest(dir.path());
        let flag = ingest.monitor_exit_flag();
        assert!(!flag.load(Ordering::Acquire));
        drop(ingest);
        assert!(flag.load(Ordering::Acquire));
    }

    #[test]
    fn second_ingest_does_not_keep_the_first_monitor() {
        let dir = tempfile::tempdir().unwrap();
        let first = idle_ingest(dir.path());
        let first_flag = first.monitor_exit_flag();
        drop(first);
        assert!(first_flag.load(Ordering::Acquire));

        let second = idle_ingest(dir.path());
        let second_flag = second.monitor_exit_flag();
        assert!(first_flag.load(Ordering::Acquire));
        assert!(!second_flag.load(Ordering::Acquire));
        drop(second);
        assert!(first_flag.load(Ordering::Acquire));
        assert!(second_flag.load(Ordering::Acquire));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn idle_drop_releases_named_pool_threads() {
        let dir = tempfile::tempdir().unwrap();
        let baseline_pool = named_thread_count("skipprd-ingest");
        let baseline_monitor = named_thread_count("skipprd-ingest-monitor");
        let ingest = idle_ingest(dir.path());
        drop(ingest);
        wait_named_thread_count_at_most("skipprd-ingest", baseline_pool);
        wait_named_thread_count_at_most("skipprd-ingest-monitor", baseline_monitor);
    }
}

#[cfg(test)]
mod offset_gate_tests {
    use super::*;
    use zerocopy::U64;

    fn snap(line: u64, closed: u64) -> OffsetValue {
        OffsetValue {
            filesize: U64::new(0),
            line: U64::new(line),
            closed: U64::new(closed),
        }
    }

    #[test]
    fn closed_partition_skips_non_cdc() {
        let snap = snap(0, 1);
        assert!(!should_ingest_at_offset(Some(&snap), false, false, 1));
    }

    #[test]
    fn cdc_ignores_closed_gate() {
        let snap = snap(0, 1);
        assert!(should_ingest_at_offset(Some(&snap), true, true, 1));
    }

    #[test]
    fn snapshot_sidecars_are_not_log_cdc() {
        use crate::plugins::cdc::{MutationKind, WalRowMeta};
        let snapshot_meta = WalRowMeta::new(MutationKind::Snapshot, vec![1], vec![1]);
        let insert = WalRowMeta::new(MutationKind::Insert, vec![2], vec![2]);
        assert!(!cdc_log_batch(Some(&[snapshot_meta.clone()])));
        assert!(cdc_log_batch(Some(&[insert])));
        assert!(!cdc_log_batch(None));
        let closed = snap(0, 1);
        assert!(!should_ingest_at_offset(
            Some(&closed),
            cdc_log_batch(Some(&[snapshot_meta.clone()])),
            track_offset_position(cdc_log_batch(Some(&[snapshot_meta.clone()])), None),
            1
        ));
        let open = snap(10, 0);
        assert!(should_ingest_at_offset(
            Some(&open),
            cdc_log_batch(Some(&[snapshot_meta.clone()])),
            track_offset_position(cdc_log_batch(Some(&[snapshot_meta])), None),
            1
        ));
    }

    #[test]
    fn snapshot_sidecars_do_not_track_line_position() {
        use crate::plugins::cdc::{MutationKind, WalRowMeta};
        let snapshot_meta = WalRowMeta::new(MutationKind::Snapshot, vec![1], vec![1]);
        assert!(!track_offset_position(
            cdc_log_batch(Some(&[snapshot_meta])),
            None
        ));
        assert!(track_offset_position(false, Some(3)));
        assert!(track_offset_position(true, None));
    }

    #[test]
    fn position_tracked_when_explicit_offset_pos() {
        let snap = snap(10, 0);
        assert!(!should_ingest_at_offset(Some(&snap), false, true, 5));
        assert!(should_ingest_at_offset(Some(&snap), false, true, 11));
    }

    #[test]
    fn immutable_sources_ignore_line_without_track_position() {
        let snap = snap(10, 0);
        assert!(should_ingest_at_offset(Some(&snap), false, false, 1));
    }

    #[test]
    fn closed_partition_does_not_skip_a_distinct_chunk_key() {
        use crate::helpers::snapshot_chunk::SnapshotChunkId;
        let first = SnapshotChunkId::new(0, 0);
        let second = SnapshotChunkId::new(0, 1);
        assert_ne!(first.partition_token(), second.partition_token());
        let closed = snap(0, 1);
        assert!(!should_ingest_at_offset(Some(&closed), false, false, 1));
        assert!(should_ingest_at_offset(None, false, false, 1));
    }

    #[test]
    fn schema_arrow_cdc_sidecars_align_or_reject() {
        use crate::plugins::cdc::{MutationKind, WalRowMeta};
        let meta = WalRowMeta::new(MutationKind::Snapshot, vec![1], vec![1]);
        assert!(schema_arrow_cdc_sidecars(None, 2).unwrap().is_none());
        let rows = vec![meta.clone(), meta];
        assert_eq!(
            schema_arrow_cdc_sidecars(Some(&rows), 2)
                .unwrap()
                .unwrap()
                .len(),
            2
        );
        assert!(schema_arrow_cdc_sidecars(Some(&rows), 1).is_err());
    }

    #[test]
    fn pipeline_input_format_does_not_default_to_json() {
        let config = Config::new();
        assert!(pipeline_input_format(&config).is_err());
    }

    #[test]
    fn snapshot_chunk_tokens_survive_storage_partition() {
        use crate::helpers::snapshot_chunk::SnapshotChunkId;
        let config = Config::new();
        let a = SnapshotChunkId::new(0, 0).partition_token();
        let b = SnapshotChunkId::new(0, 1).partition_token();
        assert_eq!(storage_partition(&config, &a), a);
        assert_eq!(storage_partition(&config, &b), b);
        assert_ne!(
            storage_partition(&config, &a),
            storage_partition(&config, &b)
        );
    }
}

#[cfg(test)]
mod transform_inject_fields_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn inject_fields_into_record_batch_adds_missing_utf8_column() {
        use arrow::array::{Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        let schema =
            std::sync::Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, true)]));
        let batch = arrow::record_batch::RecordBatch::try_new(
            schema,
            vec![std::sync::Arc::new(Int64Array::from(vec![1i64, 2]))],
        )
        .unwrap();
        let fields = std::collections::BTreeMap::from([("tenant_id".to_string(), json!("acme"))]);
        let out = inject_fields_into_record_batch(batch, &fields).unwrap();
        assert_eq!(out.schema().index_of("tenant_id").unwrap(), 1);
        let col = out
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(col.value(0), "acme");
        assert_eq!(col.value(1), "acme");
    }

    #[test]
    fn inject_fields_into_record_batch_uses_published_dest_types() {
        use arrow::array::{BooleanArray, Float64Array};
        use arrow::datatypes::{DataType, Field, Schema};
        let schema =
            std::sync::Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, true)]));
        let batch = arrow::record_batch::RecordBatch::try_new(
            schema,
            vec![std::sync::Arc::new(arrow::array::Int64Array::from(vec![
                1i64,
            ]))],
        )
        .unwrap();
        let fields = std::collections::BTreeMap::from([
            ("score".to_string(), json!(1.5)),
            ("ok".to_string(), json!(true)),
        ]);
        let out = inject_fields_into_record_batch(batch, &fields).unwrap();
        let score = out
            .column(out.schema().index_of("score").unwrap())
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        assert_eq!(score.value(0), 1.5);
        let ok = out
            .column(out.schema().index_of("ok").unwrap())
            .as_any()
            .downcast_ref::<BooleanArray>()
            .unwrap();
        assert!(ok.value(0));
        let err = inject_fields_into_record_batch(
            out,
            &std::collections::BTreeMap::from([("bad".to_string(), json!({"a": 1}))]),
        )
        .unwrap_err();
        assert!(err.contains("inject field 'bad'"), "{err}");
    }

    #[test]
    fn inject_fields_into_record_batch_preserves_existing_column() {
        use arrow::array::StringArray;
        use arrow::datatypes::{DataType, Field, Schema};
        let schema = std::sync::Arc::new(Schema::new(vec![Field::new(
            "tenant_id",
            DataType::Utf8,
            true,
        )]));
        let batch = arrow::record_batch::RecordBatch::try_new(
            schema,
            vec![std::sync::Arc::new(StringArray::from(vec!["existing"]))],
        )
        .unwrap();
        let fields = std::collections::BTreeMap::from([("tenant_id".to_string(), json!("acme"))]);
        let out = inject_fields_into_record_batch(batch, &fields).unwrap();
        let col = out
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(col.value(0), "existing");
    }

    #[test]
    fn merge_inject_fields_adds_configured_values() {
        let fields = std::collections::BTreeMap::from([
            ("workspace_id".to_string(), json!("ws-1")),
            ("domain_id".to_string(), json!("dom-1")),
        ]);
        let mut record = json!({"event": "click"});
        merge_inject_fields(&mut record, &fields);
        assert_eq!(record["workspace_id"], "ws-1");
        assert_eq!(record["domain_id"], "dom-1");
        assert_eq!(record["event"], "click");
    }

    #[test]
    fn merge_inject_fields_preserves_existing_non_empty_values() {
        let fields = std::collections::BTreeMap::from([("workspace_id".to_string(), json!("new"))]);
        let mut record = json!({"workspace_id": "old", "event": "click"});
        merge_inject_fields(&mut record, &fields);
        assert_eq!(record["workspace_id"], "old");
    }

    #[test]
    fn json_record_event_time_sees_injected_time_field() {
        let mut record = json!({"id": 1});
        let inject =
            std::collections::BTreeMap::from([("time".to_string(), json!(1_700_000_000i64))]);
        let got = json_record_event_time(&mut record, &inject, "time", false);
        assert_eq!(got, Some(1_700_000_000));
        assert_eq!(record["time"], 1_700_000_000);
    }

    #[test]
    fn json_record_event_time_honours_explicit_posix_zero() {
        let mut record = json!({"id": 1});
        let inject = std::collections::BTreeMap::from([("time".to_string(), json!(0i64))]);
        let got = json_record_event_time(&mut record, &inject, "time", false);
        assert_eq!(got, Some(0), "explicit 0 is a time, not missing");
    }

    #[test]
    fn json_record_event_time_skips_parse_when_unconfigured() {
        let mut record = json!({"id": 1});
        let inject =
            std::collections::BTreeMap::from([("time".to_string(), json!(1_700_000_000i64))]);
        assert_eq!(
            json_record_event_time(&mut record, &inject, "time", true),
            None
        );
    }

    #[test]
    fn merge_inject_fields_fills_missing_domain() {
        let fields = std::collections::BTreeMap::from([("domain".to_string(), json!("skippr.io"))]);
        let mut record = json!({"event": "click"});
        merge_inject_fields(&mut record, &fields);
        assert_eq!(record["domain"], "skippr.io");
    }

    #[test]
    fn merge_inject_fields_preserves_organic_serp_domain() {
        let fields = std::collections::BTreeMap::from([
            ("workspace_id".to_string(), json!("ws-1")),
            ("domain_id".to_string(), json!("skippr.io")),
            ("domain".to_string(), json!("skippr.io")),
        ]);
        let mut record = json!({
            "keyword": "data pipeline",
            "domain": "snowflake.com",
            "url": "https://www.snowflake.com/en/data-cloud/"
        });
        merge_inject_fields(&mut record, &fields);
        assert_eq!(record["domain"], "snowflake.com");
        assert_eq!(record["domain_id"], "skippr.io");
        assert_eq!(record["workspace_id"], "ws-1");
    }

    #[test]
    fn slow_ingest_errors_name_namespace_and_cause() {
        let closed = slow_ingest_channel_closed_error("cloudcycle_docket");
        assert!(closed.message.contains("ns=cloudcycle_docket"));
        assert!(closed.message.contains("channel closed"));
        assert!(!closed.message.contains("unavailable"));
        let dropped = slow_ingest_response_dropped_error("cloudcycle_docket");
        assert!(dropped.message.contains("ns=cloudcycle_docket"));
        assert!(dropped.message.contains("dropped response"));
        let panicked = slow_ingest_panic_error("cloudcycle_docket", "boom");
        assert!(panicked.contains("ns=cloudcycle_docket"));
        assert!(panicked.contains("panicked"));
        assert!(panicked.contains("boom"));
    }
}

#[cfg(test)]
mod ingest_admission_tests {
    use super::*;
    use crate::helpers::configuration::Config;
    #[test]
    fn admission_budget_s3_fits_shared_70pct_envelope() {
        let hint = 8_usize * 1024 * 1024 * 1024;
        let pool = crate::buffer::s3_wal_memory_budget::combined_pool_bytes(hint);
        let (adm, lru) = crate::buffer::s3_wal_memory_budget::split_s3_wal_memory_budget(hint);
        let ingest_adm = Ingest::admission_budget_for_tests(hint, true, 4);
        assert_eq!(ingest_adm, adm);
        assert!(
            adm.saturating_add(lru) <= pool,
            "admission={adm} lru={lru} pool={pool}"
        );
    }

    #[test]
    fn admission_budget_s3_is_looser_than_disk_for_same_hint() {
        let hint = 4_usize * 1024 * 1024 * 1024;
        let threads = 4;
        let disk = Ingest::admission_budget_for_tests(hint, false, threads);
        let s3 = Ingest::admission_budget_for_tests(hint, true, threads);
        assert!(
            s3 >= disk,
            "expected s3 WAL budget >= disk WAL budget, got disk={disk} s3={s3}"
        );
    }

    #[test]
    fn disk_admission_budget_is_25pct_of_hint_regardless_of_thread_count() {
        let hint = 8_usize * 1024 * 1024 * 1024;
        let expected = hint * 25 / 100;
        let one = Ingest::admission_budget_for_tests(hint, false, 1);
        let thirty_two = Ingest::admission_budget_for_tests(hint, false, 32);
        assert_eq!(one, expected);
        assert_eq!(thirty_two, expected);
        assert!(
            thirty_two < hint,
            "32-core disk admission must stay under RAM hint, got {thirty_two} of {hint}"
        );
    }
}

#[cfg(test)]
mod data_dir_watermark_tests {
    use super::Ingest;
    use crate::helpers::configuration::Config;

    const GB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn zero_high_watermark_disables_pause() {
        assert_eq!(Ingest::normalize_data_dir_watermarks(0, 80), None);
    }

    #[test]
    fn invalid_low_watermark_is_adjusted_below_high() {
        assert_eq!(
            Ingest::normalize_data_dir_watermarks(90, 95),
            Some((90, 85))
        );
    }

    #[test]
    fn valid_watermarks_are_preserved() {
        assert_eq!(
            Ingest::normalize_data_dir_watermarks(92, 80),
            Some((92, 80))
        );
    }

    #[test]
    fn should_block_on_percentage_even_with_plenty_of_absolute_free_space() {
        let min_free = 5 * GB;
        // 1 TB total, 50 GB free (~95% used) — above min_free but above 90% watermark.
        assert!(Ingest::data_dir_should_block(50 * GB, 95.0, 90, min_free));
    }

    #[test]
    fn should_block_on_absolute_floor() {
        let min_free = 5 * GB;
        assert!(Ingest::data_dir_should_block(4 * GB, 96.0, 90, min_free));
    }

    #[test]
    fn should_block_on_large_disk_above_high_watermark() {
        let min_free = 5 * GB;
        // 10 TB total, 800 GB free (~92% used).
        assert!(Ingest::data_dir_should_block(800 * GB, 92.0, 90, min_free));
    }

    #[test]
    fn should_not_block_when_below_high_watermark_and_above_min_free() {
        let min_free = 5 * GB;
        assert!(!Ingest::data_dir_should_block(100 * GB, 70.0, 90, min_free));
    }

    #[test]
    fn should_not_resume_until_both_absolute_and_percentage_clear() {
        let min_free = 5 * GB;
        // Enough absolute free space but usage still above low watermark.
        assert!(!Ingest::data_dir_should_resume(6 * GB, 85.0, 80, min_free));
        assert!(Ingest::data_dir_should_resume(6 * GB, 80.0, 80, min_free));
        // Usage cleared but absolute floor not met.
        assert!(!Ingest::data_dir_should_resume(4 * GB, 75.0, 80, min_free));
    }

    #[test]
    fn negotiate_min_free_tunes_down_when_high_watermark_leaves_less_than_floor() {
        // 20 GB volume: 90% full leaves 2 GB, below the 5 GB floor.
        assert_eq!(
            Ingest::negotiate_min_free_bytes(20 * GB, 5 * GB, 90),
            2 * GB
        );
    }

    #[test]
    fn negotiate_min_free_keeps_floor_when_high_watermark_leaves_enough() {
        assert_eq!(
            Ingest::negotiate_min_free_bytes(50 * GB, 5 * GB, 90),
            5 * GB
        );
        assert_eq!(
            Ingest::negotiate_min_free_bytes(1024 * GB, 5 * GB, 90),
            5 * GB
        );
    }

    #[test]
    fn negotiate_min_free_leaves_zero_disabled() {
        assert_eq!(Ingest::negotiate_min_free_bytes(20 * GB, 0, 90), 0);
    }

    #[test]
    fn small_volume_at_five_gb_free_does_not_lock_after_negotiate() {
        let total = 20 * GB;
        let min_free = Ingest::negotiate_min_free_bytes(total, 5 * GB, 90);
        // The overnight lock: 5.0 GB free / 75% used on a 20 GB volume.
        assert!(!Ingest::data_dir_should_block(5 * GB, 75.0, 90, min_free));
        assert!(Ingest::data_dir_should_resume(5 * GB, 75.0, 80, min_free));
        // Percentage hysteresis still pauses at 90% and resumes at 80%.
        assert!(Ingest::data_dir_should_block(2 * GB, 90.0, 90, min_free));
        assert!(Ingest::data_dir_should_resume(4 * GB, 80.0, 80, min_free));
        assert!(!Ingest::data_dir_should_resume(3 * GB, 85.0, 80, min_free));
    }

    #[test]
    fn exhausted_escape_resumes_at_or_below_low_when_no_work() {
        let reconcile = crate::buffer::ingest_buffer::WalReconcileResult {
            committed_segments: 10,
            indexed_refs: 0,
            schedulable_refs: 0,
            unreadable_segments: 0,
        };
        let decision = Ingest::evaluate_exhausted_pause_escape(
            &Config::new(),
            80 * GB,
            200 * GB,
            60.0,
            5 * GB,
            75,
            60,
            &reconcile,
        );
        assert_eq!(decision, super::DataDirCapacityDecision::Resume);
    }

    #[test]
    fn exhausted_escape_yields_between_low_and_high_when_no_work() {
        let reconcile = crate::buffer::ingest_buffer::WalReconcileResult::default();
        let decision = Ingest::evaluate_exhausted_pause_escape(
            &Config::new(),
            60 * GB,
            200 * GB,
            70.0,
            5 * GB,
            75,
            60,
            &reconcile,
        );
        assert_eq!(decision, super::DataDirCapacityDecision::YieldPipeline);
    }

    #[test]
    fn exhausted_escape_yields_at_or_above_high_when_no_work() {
        let reconcile = crate::buffer::ingest_buffer::WalReconcileResult::default();
        let decision = Ingest::evaluate_exhausted_pause_escape(
            &Config::new(),
            10 * GB,
            200 * GB,
            95.0,
            5 * GB,
            90,
            80,
            &reconcile,
        );
        assert_eq!(decision, super::DataDirCapacityDecision::YieldPipeline);
    }
}

#[cfg(all(test, feature = "stats_integration"))]
mod stats_integration_tests {
    use super::*;
    // stats_tailer removed
    use crate::helpers::configuration::Config;
    use serde_json::json;

    #[test]
    #[ignore]
    fn emits_and_flushes_stats_s3() {
        // Short flush for test
        std::env::set_var("STATS_FLUSH_SECONDS", "1");
        // Ensure worker started
        ensure_stats_worker();
        // Emit observations for a test namespace
        let ns = "__test_ns__";
        for v in [3, 1, 5] {
            emit_observation(ns, "a", &json!(v));
        }
        emit_observation(ns, "s", &json!("hi"));
        emit_observation(ns, "s", &json!("hello"));
        // Wait longer than default flush
        std::thread::sleep(std::time::Duration::from_millis(1500));
        // Read stats from S3
        let config = Config::new().bind_pipeline(ns);
        let v: serde_json::Value = {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async { config.read_namespace_stats_async(ns).await })
                .expect("missing stats in S3")
        };
        let fields = v
            .get("fields")
            .and_then(|x| x.as_object())
            .expect("no fields");
        let a = fields
            .get("a")
            .and_then(|x| x.as_object())
            .expect("no field a");
        assert_eq!(a.get("total").and_then(|x| x.as_u64()).unwrap(), 3);
        assert_eq!(a.get("nulls").and_then(|x| x.as_u64()).unwrap(), 0);
        assert_eq!(a.get("min_numeric").and_then(|x| x.as_f64()).unwrap(), 1.0);
        assert_eq!(a.get("max_numeric").and_then(|x| x.as_f64()).unwrap(), 5.0);
        let s = fields
            .get("s")
            .and_then(|x| x.as_object())
            .expect("no field s");
        assert_eq!(s.get("min_len").and_then(|x| x.as_u64()).unwrap(), 2);
        assert_eq!(s.get("max_len").and_then(|x| x.as_u64()).unwrap(), 5);
    }

    #[test]
    #[ignore]
    fn mixed_types_emit_and_validate_json_s3() {
        std::env::set_var("STATS_FLUSH_SECONDS", "1");
        ensure_stats_worker();
        let ns = "__test_ns_mixed__";
        // numeric int + float
        emit_observation(ns, "num", &json!(10));
        emit_observation(ns, "num", &json!(3.5));
        emit_observation(ns, "num", &json!(7));
        // strings
        emit_observation(ns, "str", &json!("a"));
        emit_observation(ns, "str", &json!("abcdef"));
        // bools
        emit_observation(ns, "flag", &json!(true));
        emit_observation(ns, "flag", &json!(false));
        // nulls
        emit_observation(ns, "only_nulls", &json!(null));
        emit_observation(ns, "only_nulls", &json!(null));
        // arrays/objects (ignored for bounds)
        emit_observation(ns, "complex", &json!([1, 2, 3]));
        emit_observation(ns, "complex", &json!({"k":"v"}));

        std::thread::sleep(std::time::Duration::from_millis(1500));

        let v: serde_json::Value = {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async { Config::read_namespace_stats_async(ns).await })
                .expect("missing stats in S3")
        };
        assert_eq!(v.get("namespace").and_then(|x| x.as_str()).unwrap(), ns);
        let fields = v
            .get("fields")
            .and_then(|x| x.as_object())
            .expect("no fields");

        let num = fields
            .get("num")
            .and_then(|x| x.as_object())
            .expect("no num");
        // min/max should reflect 3.5 .. 10
        let min_n = num.get("min_numeric").and_then(|x| x.as_f64()).unwrap();
        let max_n = num.get("max_numeric").and_then(|x| x.as_f64()).unwrap();
        assert!((min_n - 3.5).abs() < 1e-9, "min_numeric={min_n}");
        assert!((max_n - 10.0).abs() < 1e-9, "max_numeric={max_n}");
        assert_eq!(num.get("total").and_then(|x| x.as_u64()).unwrap(), 3);

        let st = fields
            .get("str")
            .and_then(|x| x.as_object())
            .expect("no str");
        assert_eq!(st.get("min_len").and_then(|x| x.as_u64()).unwrap(), 1);
        assert_eq!(st.get("max_len").and_then(|x| x.as_u64()).unwrap(), 6);
        assert_eq!(st.get("total").and_then(|x| x.as_u64()).unwrap(), 2);

        let fl = fields
            .get("flag")
            .and_then(|x| x.as_object())
            .expect("no flag");
        let approx = fl
            .get("approx_distinct")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        assert!(approx >= 1);
        assert_eq!(fl.get("total").and_then(|x| x.as_u64()).unwrap(), 2);

        let on = fields
            .get("only_nulls")
            .and_then(|x| x.as_object())
            .expect("no only_nulls");
        assert_eq!(on.get("total").and_then(|x| x.as_u64()).unwrap(), 2);
        assert_eq!(on.get("nulls").and_then(|x| x.as_u64()).unwrap(), 2);
        assert!(on.get("min_numeric").unwrap().is_null());
        assert!(on.get("max_numeric").unwrap().is_null());
        assert!(on.get("min_len").unwrap().is_null());
        assert!(on.get("max_len").unwrap().is_null());

        let cx = fields
            .get("complex")
            .and_then(|x| x.as_object())
            .expect("no complex");
        assert_eq!(cx.get("total").and_then(|x| x.as_u64()).unwrap(), 2);
        assert!(cx.get("min_numeric").unwrap().is_null());
        assert!(cx.get("max_numeric").unwrap().is_null());
        assert!(cx.get("min_len").unwrap().is_null());
        assert!(cx.get("max_len").unwrap().is_null());
    }
}

#[cfg(test)]
mod storage_key_tests {
    use super::*;

    #[test]
    fn panic_message_forwards_str_and_string() {
        assert_eq!(panic_message(&"builder"), "builder");
        assert_eq!(panic_message(&"tracked".to_string()), "tracked");
        assert_eq!(panic_message(&42u32), "unknown panic");
        let prod = include_str!("ingest_work.rs");
        assert!(prod.contains("active ingest task panicked: {detail}"));
        assert!(prod.contains("queued ingest task panicked: {detail}"));
    }

    #[test]
    fn storage_namespace_sanitizes_special_chars() {
        assert_eq!(
            storage_namespace(&Config::new(), "acme.source/stream-name"),
            "acme_source_stream_name"
        );
        assert_eq!(
            storage_namespace(&Config::new(), "My-Stream/v2"),
            "my_stream_v2"
        );
        assert_eq!(
            storage_namespace(&Config::new(), "dynamodb:skippr_dynamo_cdc"),
            "dynamodb_skippr_dynamo_cdc"
        );
    }

    #[test]
    fn ingest_dest_namespace_uses_pipeline_when_batch_omits_it() {
        let dir = tempfile::tempdir().unwrap();
        let config: Config = serde_json::from_value(serde_json::json!({
            "skippr": { "workspace": "ws", "store": { "type": "fjall" } },
            "pipelines": {
                "perf_cell": {
                    "data_source": "data_sources.sample",
                    "data_dir": dir.path().to_str().unwrap()
                }
            },
            "data_sources": {
                "sample": { "File": { "path": "/tmp/x", "format": "json" } }
            }
        }))
        .unwrap();
        let config = config.bind_pipeline("perf_cell");
        assert_eq!(ingest_dest_namespace(&config, None), "perf_cell");
        assert_eq!(ingest_dest_namespace(&config, Some("")), "perf_cell");
        assert_eq!(ingest_dest_namespace(&config, Some("orders")), "orders");
    }

    #[test]
    fn storage_partition_preserves_hive_segments() {
        assert_eq!(
            storage_partition(&Config::new(), "crawl_date=2026-05-30T00:00:00/year=2026"),
            "crawl_date=2026_05_30t00_00_00/year=2026"
        );
    }
}
