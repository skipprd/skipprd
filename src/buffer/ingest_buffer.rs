use crate::buffer::compaction_index::{
    CompactionGroupKey, CompactionIndex, CompactionKind, CompactionLaneKey, IndexedCompactionSlice,
    PlannedCompactionGroup,
};
use crate::buffer::compaction_progress::{
    format_compactor_drain_status_summary, format_in_flight_grouped_compactions,
    CompactorDrainHeartbeat, CompactorDrainProgress, GroupedCompactionPhase,
    GroupedCompactionTracker, WalCompactionCounterSnapshot,
};
use crate::buffer::compaction_scheduler::{
    accept_drain_and_stop, drive_work_conserving, CompactionCycleControl, CompactionPlanBatch,
    CompactorCommand, SchedulableCompactionWork, BUDGET_RETUNE_INTERVAL,
};
use crate::buffer::compaction_transaction::{
    CompactionTransaction, CompactionTransactionState, SegmentSourceDescriptor, SinkRetrySemantics,
    SinkWriteSemantics, WalPartRef,
};
use crate::buffer::direct_io::DirectIoFile;
use crate::buffer::flush_execution_budget::{FlushBudgetSlot, FlushExecutionBudget};
use crate::buffer::s3_wal_body_cache;
#[cfg(test)]
use crate::buffer::segment_file::SegmentPartMetaSummary;
use crate::buffer::segment_file::{
    PartitionKey, SegmentFile, SegmentFileMetadata, SegmentPartitionIndexEntry, WalPayload,
};
use crate::buffer::wal_store::{SegmentWriteLocation, SegmentWriteResult};
use crate::buffer::BufferChunker;
use crate::helpers::configuration::Config;
use crate::helpers::offsets::{OffsetKey, Offsets};
use crate::helpers::Helpers;
use crate::metrics::counters as metrics_hot;
use crate::plugins::cdc::SinkCapability;
use crate::plugins::DataSink;
use arrow::array::RecordBatch;
use arrow::ipc::reader::StreamReader;
use arrow_schema::{ArrowError, SchemaRef};
use dashmap::DashMap;
use datafusion::error::DataFusionError;
use datafusion::physical_plan::RecordBatchStream;
use datafusion::physical_plan::SendableRecordBatchStream;
use hex;
use once_cell::sync::Lazy;
use once_cell::sync::Lazy as OnceLazy;
use serde_derive::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::OpenOptions;
use std::future::Future;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering as AtomicOrdering;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll as TaskPoll};
use std::time::{Instant, SystemTime};
use std::{fs, io};
use tokio::time::{sleep as tokio_sleep, Duration as TokioDuration};
use tracing::{debug, error, info, warn};

use tokio::sync::mpsc;

/// Identifies a WAL segment and provides access to its data.
/// `Disk` holds a local path; `S3` holds bucket + object key. Optional `body`
/// is a hot in-memory copy; when absent, bytes live on S3 and compaction loads
/// them via the bounded body LRU.
#[derive(Clone)]
pub(crate) enum SegmentSource {
    Disk(PathBuf),
    Wal {
        uri: String,
        path: PathBuf,
    },
    S3 {
        key: String,
        bucket: String,
        body: Option<Arc<Vec<u8>>>,
    },
}

impl SegmentSource {
    /// Stable identifier for tombstone filenames and dedup.
    fn segment_id(&self) -> &str {
        match self {
            SegmentSource::Disk(p) | SegmentSource::Wal { path: p, .. } => {
                p.file_stem().and_then(|s| s.to_str()).unwrap_or("unknown")
            }
            SegmentSource::S3 { key, .. } => {
                let filename = key.rsplit('/').next().unwrap_or(key);
                filename.strip_suffix(".seg").unwrap_or(filename)
            }
        }
    }

    fn display_name(&self) -> String {
        match self {
            SegmentSource::Disk(p) => p.to_string_lossy().to_string(),
            SegmentSource::Wal { uri, .. } => uri.clone(),
            SegmentSource::S3 { key, bucket, .. } => format!("s3://{bucket}/{key}"),
        }
    }

    fn logical_byte_len(&self, meta: &SegmentFileMetadata) -> io::Result<u64> {
        match self {
            SegmentSource::Disk(p) | SegmentSource::Wal { path: p, .. } => {
                Ok(std::fs::metadata(p)?.len())
            }
            SegmentSource::S3 {
                body: Some(data), ..
            } => Ok(data.len() as u64),
            SegmentSource::S3 { body: None, .. } => Ok(meta.total_bytes),
        }
    }

    fn is_s3(&self) -> bool {
        matches!(self, SegmentSource::S3 { .. })
    }

    fn disk_payload_missing(&self) -> bool {
        match self {
            SegmentSource::Disk(path) | SegmentSource::Wal { path, .. } => !path.is_file(),
            SegmentSource::S3 { body: Some(_), .. } => false,
            SegmentSource::S3 { body: None, .. } => false,
        }
    }
}

fn is_s3_wal(config: &Config) -> bool {
    matches!(
        config.get_wal_storage(),
        crate::helpers::wal_storage::WalStorage::S3
    )
}

// Lock-free WAL index and counters
pub static WAL_BYTES_TOTAL: Lazy<AtomicU64> = Lazy::new(|| AtomicU64::new(0));
static COMPACTOR_STARTED: Lazy<std::sync::atomic::AtomicBool> =
    Lazy::new(|| std::sync::atomic::AtomicBool::new(false));
static COMPACTOR_HANDLE: Lazy<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>> =
    Lazy::new(|| std::sync::Mutex::new(None));
static COMPACTOR_COMMAND_TX: Lazy<
    std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<CompactorCommand>>>,
> = Lazy::new(|| std::sync::Mutex::new(None));

static COMPACT_FAILURES: Lazy<DashMap<String, u32>> = Lazy::new(DashMap::new);

const DEFAULT_COMPACTION_GROUP_TARGET_BYTES: u64 = 64 * 1024 * 1024;
const SNAPSHOT_COMPACTION_GROUP_MIN_BYTES: u64 = 128 * 1024 * 1024;
const SNAPSHOT_COMPACTION_GROUP_TARGET_BYTES: u64 = 256 * 1024 * 1024;
const DEFAULT_COMPACTION_GROUP_MAX_PARTS: usize = 128;
const DEFAULT_GROUPED_STREAM_EAGER_MAX_PARTS: usize = 16;
const DEFAULT_GROUPED_STREAM_EAGER_MAX_BYTES: u64 = 8 * 1024 * 1024;
const GROUPED_STREAM_PREFETCH_PARTS: usize = 4;
const GROUPED_STREAM_CHANNEL_CAPACITY: usize = 8;

// Global in-memory segment accumulator (reduces tiny WAL files across threads)
static SEGMENT_LIVE: Lazy<Arc<std::sync::Mutex<GlobalSegment>>> =
    Lazy::new(|| Arc::new(std::sync::Mutex::new(GlobalSegment::new())));
// Segment snapshot representation
#[derive(Clone)]
struct SegmentPartitionMeta {
    bytes: u64,
    updated_at: SystemTime,
}

struct SegmentSnapshot {
    id: String,
    created_at: SystemTime,
    total_bytes: u64,
    offsets: HashMap<OffsetKey, u64>,
    batches: HashMap<PartitionKey, WalPayload>,
    meta: HashMap<PartitionKey, SegmentPartitionMeta>,
    part_meta_blobs: HashMap<PartitionKey, Vec<u8>>,
    checkpoint_updates: Vec<(String, crate::plugins::cdc::CheckpointEnvelope)>,
}

impl SegmentSnapshot {
    fn new(
        id: String,
        offsets: HashMap<OffsetKey, u64>,
        batches: HashMap<PartitionKey, WalPayload>,
        meta: HashMap<PartitionKey, SegmentPartitionMeta>,
        total_bytes: u64,
        part_meta_blobs: HashMap<PartitionKey, Vec<u8>>,
        checkpoint_updates: Vec<(String, crate::plugins::cdc::CheckpointEnvelope)>,
    ) -> Self {
        let now = SystemTime::now();
        SegmentSnapshot {
            id,
            created_at: now,
            total_bytes,
            offsets,
            batches,
            meta,
            part_meta_blobs,
            checkpoint_updates,
        }
    }
}

// Global single-flight guard to avoid double compaction of the same partition region
static COMPACTION_IN_FLIGHT: OnceLazy<DashMap<(String, u64, u64), ()>> =
    OnceLazy::new(|| DashMap::new());

/// In-memory cache of committed WAL segments.
/// Populated on startup (wal_startup hydrate) and during ingest (flush).
/// Entries are removed when all partitions in a segment have been compacted.
#[derive(Clone)]
struct CachedSegment {
    source: SegmentSource,
    meta: Arc<SegmentFileMetadata>,
}

static SEGMENT_CACHE: OnceLazy<DashMap<String, CachedSegment>> = OnceLazy::new(DashMap::new);
static COMPACTION_INDEX: Lazy<std::sync::Mutex<CompactionIndex>> =
    Lazy::new(|| std::sync::Mutex::new(CompactionIndex::default()));
static HYDRATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[cfg(test)]
static HYDRATE_TEST_DELAY_MS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static HYDRATE_BEGIN_COUNT: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static HYDRATE_COMPLETE_COUNT: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static HYDRATE_IN_FLIGHT: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static HYDRATE_MAX_IN_FLIGHT: AtomicU64 = AtomicU64::new(0);

fn compaction_index() -> std::sync::MutexGuard<'static, CompactionIndex> {
    COMPACTION_INDEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn hydrate_lock() -> std::sync::MutexGuard<'static, ()> {
    HYDRATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Clone)]
struct CompactionEntry {
    source: SegmentSource,
    meta: Arc<SegmentFileMetadata>,
    ordinal: usize,
    idx: SegmentPartitionIndexEntry,
    wal_ref: WalPartRef,
    seq: u64,
}

struct CompactionWork {
    pipeline: skippr_lease::PipelineKey,
    txn: CompactionTransaction,
    entries: Vec<CompactionEntry>,
}

fn derive_compaction_sync_phase(
    pipeline: &skippr_lease::PipelineKey,
    cdc_ctx: Option<&crate::plugins::cdc::SyncContext>,
) -> io::Result<crate::plugins::cdc::SyncPhase> {
    let source_phase = crate::plugins::cdc::pipeline_ingest_phase(pipeline)
        .map_err(|err| io::Error::other(err.to_string()))?;
    let phase = crate::plugins::cdc::derive_sync_phase_from_ctx(cdc_ctx, source_phase);
    if phase == crate::plugins::cdc::SyncPhase::LiveCdc {
        let mutations: Vec<_> = cdc_ctx
            .map(|ctx| ctx.mutations().collect())
            .unwrap_or_default();
        crate::plugins::cdc::observe_pipeline_ingest_mutations(pipeline.clone(), &mutations)
            .map_err(|err| io::Error::other(err.to_string()))?;
    }
    Ok(phase)
}

impl SchedulableCompactionWork for CompactionWork {
    fn lane(&self) -> CompactionLaneKey {
        CompactionLaneKey {
            sink_ref: self.txn.sink_ref.clone(),
            namespace: self.txn.namespace.clone(),
        }
    }
}

struct CompactionReservationGuard {
    txn_id: String,
    refs: Vec<WalPartRef>,
    armed: bool,
}

impl CompactionReservationGuard {
    fn new(work: &CompactionWork) -> Self {
        Self {
            txn_id: work.txn.id.clone(),
            refs: work.txn.refs.clone(),
            armed: true,
        }
    }

    fn handoff(&mut self) {
        self.armed = false;
    }
}

impl Drop for CompactionReservationGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut index = compaction_index();
        index.release_refs(&self.refs, Buffers::now_secs());
        index.release_manifest(&self.txn_id);
        metrics_hot::set_compaction_planner_ready_work_count(index.ready_queue_depth());
    }
}

#[cfg(test)]
mod work_conserving_scheduler_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    struct TestWork {
        id: &'static str,
        lane: CompactionLaneKey,
        delay: TokioDuration,
        compacted: bool,
    }

    impl SchedulableCompactionWork for TestWork {
        fn lane(&self) -> CompactionLaneKey {
            self.lane.clone()
        }
    }

    #[derive(Default)]
    struct TestExecutionState {
        started: Mutex<Vec<&'static str>>,
        completed: Mutex<Vec<&'static str>>,
        active: AtomicUsize,
        max_active: AtomicUsize,
        reservations: AtomicUsize,
    }

    struct TestReservationGuard(Arc<TestExecutionState>);

    impl Drop for TestReservationGuard {
        fn drop(&mut self) {
            self.0.reservations.fetch_sub(1, Ordering::SeqCst);
        }
    }

    struct TestActiveGuard(Arc<TestExecutionState>);

    impl Drop for TestActiveGuard {
        fn drop(&mut self) {
            self.0.active.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn lane(sink_ref: &str, namespace: &str) -> CompactionLaneKey {
        CompactionLaneKey {
            sink_ref: sink_ref.to_string(),
            namespace: namespace.to_string(),
        }
    }

    fn plan_test_work(
        queue: &Arc<Mutex<VecDeque<TestWork>>>,
        slots: usize,
        blocked: &HashSet<CompactionLaneKey>,
    ) -> CompactionPlanBatch<TestWork> {
        let mut queue = queue.lock().unwrap();
        let mut works = Vec::with_capacity(slots);
        let mut deferred = VecDeque::new();
        while works.len() < slots {
            let Some(work) = queue.pop_front() else {
                break;
            };
            if blocked.contains(&work.lane) {
                deferred.push_back(work);
            } else {
                works.push(work);
            }
        }
        deferred.append(&mut queue);
        *queue = deferred;
        CompactionPlanBatch {
            works,
            ready_work_remaining: !queue.is_empty(),
        }
    }

    async fn drive_steady<P, E>(
        concurrency: usize,
        initial_force: bool,
        planner: P,
        execute: E,
        control: Option<&mut CompactionCycleControl<'_>>,
    ) -> bool
    where
        P: FnMut(
            usize,
            bool,
            &std::collections::HashMap<CompactionLaneKey, usize>,
            &std::collections::HashSet<CompactionLaneKey>,
        ) -> CompactionPlanBatch<TestWork>,
        E: FnMut(TestWork) -> Pin<Box<dyn Future<Output = bool> + Send>>,
    {
        drive_work_conserving(
            concurrency,
            initial_force,
            planner,
            execute,
            control,
            TokioDuration::from_secs(600),
            move || concurrency,
        )
        .await
    }

    fn test_executor(
        state: Arc<TestExecutionState>,
    ) -> impl FnMut(TestWork) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        move |work| {
            state.reservations.fetch_add(1, Ordering::SeqCst);
            let reservation = TestReservationGuard(state.clone());
            let state = state.clone();
            Box::pin(async move {
                let _reservation = reservation;
                state.started.lock().unwrap().push(work.id);
                let active = state.active.fetch_add(1, Ordering::SeqCst) + 1;
                state.max_active.fetch_max(active, Ordering::SeqCst);
                let _active = TestActiveGuard(state.clone());
                tokio_sleep(work.delay).await;
                state.completed.lock().unwrap().push(work.id);
                work.compacted
            })
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn straggler_does_not_leave_an_executable_slot_idle() {
        metrics_hot::reset_flush_metrics();
        let queue = Arc::new(Mutex::new(VecDeque::from([
            TestWork {
                id: "straggler",
                lane: lane("sink.a", "slow"),
                delay: TokioDuration::from_millis(80),
                compacted: true,
            },
            TestWork {
                id: "short-1",
                lane: lane("sink.b", "one"),
                delay: TokioDuration::from_millis(10),
                compacted: true,
            },
            TestWork {
                id: "short-2",
                lane: lane("sink.c", "two"),
                delay: TokioDuration::from_millis(10),
                compacted: true,
            },
        ])));
        let planner_queue = queue.clone();
        let state = Arc::new(TestExecutionState::default());

        let made_progress = drive_steady(
            2,
            false,
            move |slots, _, _, blocked| plan_test_work(&planner_queue, slots, blocked),
            test_executor(state.clone()),
            None,
        )
        .await;

        let completed = state.completed.lock().unwrap();
        let short_2 = completed.iter().position(|id| *id == "short-2").unwrap();
        let straggler = completed.iter().position(|id| *id == "straggler").unwrap();
        assert!(made_progress);
        assert!(short_2 < straggler);
        assert_eq!(state.max_active.load(Ordering::SeqCst), 2);
        assert_eq!(state.reservations.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn scheduler_continuously_tops_up_after_completions() {
        metrics_hot::reset_flush_metrics();
        let queue = Arc::new(Mutex::new(
            (0..6)
                .map(|id| TestWork {
                    id: ["a", "b", "c", "d", "e", "f"][id],
                    lane: lane(&format!("sink.{id}"), "ns"),
                    delay: TokioDuration::from_millis(5),
                    compacted: true,
                })
                .collect::<VecDeque<_>>(),
        ));
        let planner_queue = queue.clone();
        let state = Arc::new(TestExecutionState::default());

        drive_steady(
            2,
            false,
            move |slots, _, _, blocked| plan_test_work(&planner_queue, slots, blocked),
            test_executor(state.clone()),
            None,
        )
        .await;

        assert_eq!(state.completed.lock().unwrap().len(), 6);
        assert!(metrics_hot::COMPACTION_SCHEDULER_TOP_UPS_TOTAL.load(Ordering::Relaxed) >= 3);
        assert_eq!(
            metrics_hot::COMPACTION_ACTIVE_JOBS.load(Ordering::Relaxed),
            0
        );
        assert!(metrics_hot::compaction_active_by_sink_snapshot().is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn retune_with_in_flight_work_still_accepts_new_file_format_groups() {
        use crate::ingest::tuner::FlushBudgetSnapshot;
        use crate::plugins::cdc::sink_capabilities;
        use std::sync::atomic::AtomicBool;

        metrics_hot::reset_flush_metrics();
        let initial_snapshot = FlushBudgetSnapshot {
            scheduler_jobs: 1,
            decode_jobs: 1,
            sink_sessions: 1,
            generation: 1,
            ..FlushBudgetSnapshot::default()
        };
        let initial = Arc::new(FlushExecutionBudget::from_snapshot(
            initial_snapshot,
            &sink_capabilities::S3,
        ));
        assert_eq!(initial.sink_limit(), initial.scheduler_limit());
        let grown_snapshot = FlushBudgetSnapshot {
            scheduler_jobs: 4,
            decode_jobs: 2,
            sink_sessions: 1,
            generation: 2,
            ..FlushBudgetSnapshot::default()
        };
        let grown = Arc::new(FlushExecutionBudget::from_snapshot(
            grown_snapshot,
            &sink_capabilities::S3,
        ));
        assert_eq!(grown.sink_limit(), 4);
        assert_eq!(grown.decode_limit(), 2);
        let native =
            FlushExecutionBudget::from_snapshot(grown_snapshot, &sink_capabilities::POSTGRES);
        assert_eq!(native.sink_limit(), crate::ingest::tuner::SINK_SESSIONS_MIN);

        let slot = FlushBudgetSlot::new(initial);
        let retune_slot = slot.clone();
        let grown_for_retune = grown.clone();
        let queue = Arc::new(Mutex::new(VecDeque::from([
            TestWork {
                id: "held",
                lane: lane("file.sink", "held"),
                delay: TokioDuration::from_millis(250),
                compacted: true,
            },
            TestWork {
                id: "ns-1",
                lane: lane("file.sink", "ns-1"),
                delay: TokioDuration::from_millis(40),
                compacted: true,
            },
            TestWork {
                id: "ns-2",
                lane: lane("file.sink", "ns-2"),
                delay: TokioDuration::from_millis(40),
                compacted: true,
            },
            TestWork {
                id: "ns-3",
                lane: lane("file.sink", "ns-3"),
                delay: TokioDuration::from_millis(40),
                compacted: true,
            },
        ])));
        let planner_queue = queue.clone();
        let held_done = Arc::new(AtomicBool::new(false));
        let admitted_while_held = Arc::new(AtomicUsize::new(0));
        let gen2_inflight = Arc::new(AtomicUsize::new(0));
        let gen2_max = Arc::new(AtomicUsize::new(0));
        let execute_held_done = held_done.clone();
        let execute_admitted = admitted_while_held.clone();
        let execute_inflight = gen2_inflight.clone();
        let execute_max = gen2_max.clone();
        let execute_slot = slot.clone();

        drive_work_conserving(
            1,
            false,
            move |slots, _, _, blocked| plan_test_work(&planner_queue, slots, blocked),
            move |work| {
                let slot = execute_slot.clone();
                let held_done = execute_held_done.clone();
                let admitted = execute_admitted.clone();
                let inflight = execute_inflight.clone();
                let gen2_max = execute_max.clone();
                Box::pin(async move {
                    let budget = slot.load();
                    let generation = budget.generation();
                    let _permit = budget.acquire_sink().await.expect("sink permit");
                    if generation == 2 {
                        let now = inflight.fetch_add(1, Ordering::SeqCst) + 1;
                        gen2_max.fetch_max(now, Ordering::SeqCst);
                        if !held_done.load(Ordering::SeqCst) {
                            admitted.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    tokio_sleep(work.delay).await;
                    if generation == 2 {
                        inflight.fetch_sub(1, Ordering::SeqCst);
                    } else {
                        held_done.store(true, Ordering::SeqCst);
                    }
                    work.compacted
                })
            },
            None,
            TokioDuration::from_millis(30),
            move || {
                retune_slot.store(grown_for_retune.clone());
                grown_for_retune.scheduler_limit()
            },
        )
        .await;

        assert!(
            admitted_while_held.load(Ordering::SeqCst) >= 3,
            "file-format groups must start while the held permit is still in flight"
        );
        assert!(
            gen2_max.load(Ordering::SeqCst) >= 3,
            "the swapped file-format semaphore must be scheduler_jobs wide"
        );
        assert!(queue.lock().unwrap().is_empty());
        assert!(held_done.load(Ordering::SeqCst));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_lane_releases_and_unrelated_work_continues() {
        metrics_hot::reset_flush_metrics();
        let failed_lane = lane("sink.failed", "ns");
        let queue = Arc::new(Mutex::new(VecDeque::from([
            TestWork {
                id: "fails",
                lane: failed_lane.clone(),
                delay: TokioDuration::from_millis(5),
                compacted: false,
            },
            TestWork {
                id: "slow-success",
                lane: lane("sink.ok", "slow"),
                delay: TokioDuration::from_millis(40),
                compacted: true,
            },
            TestWork {
                id: "same-failed-lane",
                lane: failed_lane,
                delay: TokioDuration::from_millis(1),
                compacted: true,
            },
            TestWork {
                id: "unrelated",
                lane: lane("sink.other", "ready"),
                delay: TokioDuration::from_millis(5),
                compacted: true,
            },
        ])));
        let planner_queue = queue.clone();
        let state = Arc::new(TestExecutionState::default());

        let made_progress = drive_steady(
            2,
            false,
            move |slots, _, _, blocked| plan_test_work(&planner_queue, slots, blocked),
            test_executor(state.clone()),
            None,
        )
        .await;

        let started = state.started.lock().unwrap();
        assert!(made_progress);
        assert!(started.contains(&"unrelated"));
        assert!(!started.contains(&"same-failed-lane"));
        assert_eq!(state.reservations.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn cancellation_drains_active_jobs_without_leaking_reservations() {
        metrics_hot::reset_flush_metrics();
        let queue = Arc::new(Mutex::new(VecDeque::from([
            TestWork {
                id: "active-a",
                lane: lane("sink.a", "ns"),
                delay: TokioDuration::from_millis(30),
                compacted: true,
            },
            TestWork {
                id: "active-b",
                lane: lane("sink.b", "ns"),
                delay: TokioDuration::from_millis(30),
                compacted: true,
            },
            TestWork {
                id: "not-reserved",
                lane: lane("sink.c", "ns"),
                delay: TokioDuration::from_millis(1),
                compacted: true,
            },
        ])));
        let planner_queue = queue.clone();
        let state = Arc::new(TestExecutionState::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            tokio_sleep(TokioDuration::from_millis(5)).await;
            drop(tx);
        });
        let mut drain_reply = None;
        let mut stop_requested = false;
        let mut control = CompactionCycleControl {
            rx: &mut rx,
            drain_reply: &mut drain_reply,
            stop_requested: &mut stop_requested,
        };

        drive_steady(
            2,
            false,
            move |slots, _, _, blocked| plan_test_work(&planner_queue, slots, blocked),
            test_executor(state.clone()),
            Some(&mut control),
        )
        .await;
        drop(control);

        assert!(stop_requested);
        assert_eq!(state.started.lock().unwrap().len(), 2);
        assert_eq!(state.completed.lock().unwrap().len(), 2);
        assert_eq!(state.reservations.load(Ordering::SeqCst), 0);
        assert_eq!(
            metrics_hot::COMPACTION_ACTIVE_JOBS.load(Ordering::Relaxed),
            0
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn drain_waits_active_jobs_and_leaves_no_reservations() {
        metrics_hot::reset_flush_metrics();
        let queue = Arc::new(Mutex::new(VecDeque::from([
            TestWork {
                id: "active-a",
                lane: lane("sink.a", "ns"),
                delay: TokioDuration::from_millis(20),
                compacted: true,
            },
            TestWork {
                id: "active-b",
                lane: lane("sink.b", "ns"),
                delay: TokioDuration::from_millis(20),
                compacted: true,
            },
            TestWork {
                id: "drain-top-up",
                lane: lane("sink.c", "ns"),
                delay: TokioDuration::from_millis(1),
                compacted: true,
            },
        ])));
        let planner_queue = queue.clone();
        let state = Arc::new(TestExecutionState::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let tx_for_drain = tx.clone();
        tokio::spawn(async move {
            tokio_sleep(TokioDuration::from_millis(5)).await;
            let (reply, _done) = tokio::sync::oneshot::channel();
            tx_for_drain
                .send(CompactorCommand::DrainAndStop(reply))
                .unwrap();
        });
        let mut drain_reply = None;
        let mut stop_requested = false;
        let mut control = CompactionCycleControl {
            rx: &mut rx,
            drain_reply: &mut drain_reply,
            stop_requested: &mut stop_requested,
        };

        drive_steady(
            2,
            false,
            move |slots, _, _, blocked| plan_test_work(&planner_queue, slots, blocked),
            test_executor(state.clone()),
            Some(&mut control),
        )
        .await;
        drop(control);
        drop(tx);

        assert!(drain_reply.is_some());
        assert!(!stop_requested);
        assert_eq!(state.completed.lock().unwrap().len(), 3);
        assert_eq!(state.reservations.load(Ordering::SeqCst), 0);
        assert_eq!(
            metrics_hot::COMPACTION_ACTIVE_JOBS.load(Ordering::Relaxed),
            0
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn quiet_budget_runs_multiple_jobs_while_reduced_slots_preempt_admission() {
        metrics_hot::reset_flush_metrics();
        let queue = Arc::new(Mutex::new(
            (0..6)
                .map(|id| TestWork {
                    id: ["q0", "q1", "q2", "q3", "q4", "q5"][id],
                    lane: lane(&format!("sink.{id}"), "ns"),
                    delay: TokioDuration::from_millis(15),
                    compacted: true,
                })
                .collect::<VecDeque<_>>(),
        ));
        let planner_queue = queue.clone();
        let state = Arc::new(TestExecutionState::default());

        // Quiet ingest headroom: multiple grouped jobs run concurrently.
        drive_steady(
            3,
            false,
            move |slots, _, _, blocked| plan_test_work(&planner_queue, slots, blocked),
            test_executor(state.clone()),
            None,
        )
        .await;
        assert_eq!(state.completed.lock().unwrap().len(), 6);
        assert_eq!(state.max_active.load(Ordering::SeqCst), 3);

        metrics_hot::reset_flush_metrics();
        let remaining = Arc::new(Mutex::new(
            (0..4)
                .map(|id| TestWork {
                    id: ["p0", "p1", "p2", "p3"][id],
                    lane: lane(&format!("preempt.{id}"), "ns"),
                    delay: TokioDuration::from_millis(20),
                    compacted: true,
                })
                .collect::<VecDeque<_>>(),
        ));
        let planner_remaining = remaining.clone();
        let preempted = Arc::new(TestExecutionState::default());

        // A one-slot budget still drains the queue. Retune swaps the limit
        // without abandoning work already admitted.
        drive_steady(
            1,
            true,
            move |slots, _, _, blocked| plan_test_work(&planner_remaining, slots, blocked),
            test_executor(preempted.clone()),
            None,
        )
        .await;
        assert_eq!(preempted.max_active.load(Ordering::SeqCst), 1);
        assert_eq!(preempted.completed.lock().unwrap().len(), 4);
        assert!(remaining.lock().unwrap().is_empty());
    }

    #[test]
    fn no_work_keeps_periodic_backoff() {
        assert!(Buffers::compactor_idle_backoff() >= TokioDuration::from_millis(100));
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GroupedCompactionTestEvent {
    SinkSucceeded,
    ManifestAcked,
    SlicesTombstoned,
}

#[cfg(test)]
type GroupedCompactionTestObserver =
    Arc<dyn Fn(GroupedCompactionTestEvent) + Send + Sync + 'static>;

#[cfg(test)]
tokio::task_local! {
    static GROUPED_COMPACTION_TEST_OBSERVER: GroupedCompactionTestObserver;
}

#[cfg(test)]
fn observe_grouped_compaction_test_event(event: GroupedCompactionTestEvent) {
    let _ = GROUPED_COMPACTION_TEST_OBSERVER.try_with(|observer| observer(event));
}

struct CompactionPlannerMetricGuard {
    started: std::time::Instant,
    segments_examined: u64,
    slices_examined: u64,
}

impl CompactionPlannerMetricGuard {
    fn new() -> Self {
        Self {
            started: std::time::Instant::now(),
            segments_examined: 0,
            slices_examined: 0,
        }
    }
}

impl Drop for CompactionPlannerMetricGuard {
    fn drop(&mut self) {
        metrics_hot::record_compaction_planner_cycle(
            self.started.elapsed(),
            self.segments_examined,
            self.slices_examined,
        );
    }
}

struct GroupedStreamBuildMetricGuard {
    started: std::time::Instant,
    eager: bool,
}

impl GroupedStreamBuildMetricGuard {
    fn new(eager: bool) -> Self {
        Self {
            started: std::time::Instant::now(),
            eager,
        }
    }
}

impl Drop for GroupedStreamBuildMetricGuard {
    fn drop(&mut self) {
        metrics_hot::record_grouped_stream_build(self.started.elapsed(), self.eager);
    }
}

#[inline]
fn record_wal_write_metrics(rows: u64, bytes: u64) {
    metrics_hot::add_wal_write_bytes(bytes);
    metrics_hot::add_wal_write_rows(rows);
}

fn linux_vm_rss_kb() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(s) = std::fs::read_to_string("/proc/self/status") {
            for line in s.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:") {
                    if let Some(kb) = rest.trim().split_whitespace().next() {
                        return kb.parse().ok();
                    }
                }
            }
        }
    }
    None
}

fn wal_segment_cache_obs_stats() -> (usize, u64, usize) {
    let mut s3_entries = 0usize;
    let mut indexed_body_bytes = 0u64;
    let mut remote_meta_only = 0usize;
    for e in SEGMENT_CACHE.iter() {
        if let SegmentSource::S3 { body, .. } = &e.value().source {
            s3_entries += 1;
            if let Some(d) = body {
                indexed_body_bytes = indexed_body_bytes.saturating_add(d.len() as u64);
            } else {
                remote_meta_only += 1;
            }
        }
    }
    (s3_entries, indexed_body_bytes, remote_meta_only)
}

fn log_wal_s3_memory_obs(tag: &str) {
    if !Config::log_wal_enabled() {
        return;
    }
    let (n_s3, ix_bytes, remote_n) = wal_segment_cache_obs_stats();
    let rss = linux_vm_rss_kb()
        .map(|k| format!("vm_rss_kb={}", k))
        .unwrap_or_else(|| "vm_rss_kb=n/a".to_string());
    let (cap_b, cap_e) = s3_wal_body_cache::autotuned_caps();
    info!(
        "WAL mem obs tag={} {} segment_cache_s3_entries={} segment_cache_s3_indexed_body_bytes={} segment_cache_s3_meta_only_entries={} s3_wal_body_lru_bytes={} s3_wal_body_lru_entries={} s3_wal_body_lru_autotune_max_bytes={} s3_wal_body_lru_autotune_max_entries={}",
        tag,
        rss,
        n_s3,
        ix_bytes,
        remote_n,
        s3_wal_body_cache::lru_byte_count(),
        s3_wal_body_cache::lru_entry_count(),
        cap_b,
        cap_e,
    );
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Hash)]
pub struct OffsetKeySerialize {
    pub(crate) source_namespace: String,
    pub(crate) source_partition: String,
    pub(crate) position: u64,
}

use crate::ingest::record_types::{NormalizedRecord, SourceRecord};

#[derive(Debug, Clone)]
pub struct IngestRecord {
    pub(crate) _namespace: String,
    pub(crate) _partition: String,
    pub(crate) _time: Option<i64>,
    pub(crate) source: SourceRecord,
    pub(crate) normalized: NormalizedRecord,
    pub(crate) _offset_pos: u64,
}

pub struct IngestBufferBatch {
    pub(crate) offsets: HashMap<OffsetKey, u64>,
    pub(crate) sink_ref: String,
    pub(crate) _namespace: String,
    pub(crate) _partition: String,
    pub(crate) _time: Option<i64>,
    pub(crate) _schema_fingerprint: String,
    pub(crate) schema: SchemaRef,
    pub(crate) payload: WalPayload,
    /// Per-row CDC metadata aligned 1:1 with Arrow rows. Ignored for copy.
    /// `None` means append-mode (no CDC metadata).
    pub(crate) cdc_rows: Option<Vec<crate::plugins::cdc::WalRowMeta>>,
    /// Checkpoint envelope to store when this batch's WAL segment is durably committed.
    pub(crate) checkpoint_update: Option<(String, crate::plugins::cdc::CheckpointEnvelope)>,
}

// Single global segment that aggregates batches for all partitions
struct GlobalSegment {
    batches: HashMap<PartitionKey, WalPayload>,
    offsets: HashMap<OffsetKey, u64>,
    cdc_meta: HashMap<PartitionKey, Vec<crate::plugins::cdc::WalRowMeta>>,
    checkpoint_updates: Vec<(String, crate::plugins::cdc::CheckpointEnvelope)>,
    bytes: u64,
    updated_at: SystemTime,
    flushed_at: SystemTime,
}

impl GlobalSegment {
    fn new() -> Self {
        let now = SystemTime::now();
        GlobalSegment {
            batches: HashMap::with_capacity(64),
            offsets: HashMap::new(),
            cdc_meta: HashMap::new(),
            checkpoint_updates: Vec::new(),
            bytes: 0,
            updated_at: now,
            flushed_at: now,
        }
    }
    fn add(
        &mut self,
        key: PartitionKey,
        payload: WalPayload,
        offsets: &HashMap<OffsetKey, u64>,
        cdc_rows: Option<Vec<crate::plugins::cdc::WalRowMeta>>,
        checkpoint_update: Option<(String, crate::plugins::cdc::CheckpointEnvelope)>,
    ) -> Result<(), String> {
        let add_bytes = payload.estimated_bytes();
        match self.batches.entry(key.clone()) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(payload);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                slot.get_mut().extend(payload)?;
            }
        }
        if let Some(rows) = cdc_rows {
            self.cdc_meta
                .entry(key)
                .or_insert_with(|| Vec::with_capacity(64))
                .extend(rows);
        }
        for (k, v) in offsets.iter() {
            self.offsets
                .entry(k.clone())
                .and_modify(|p| *p = (*p).max(*v))
                .or_insert(*v);
        }
        if let Some(update) = checkpoint_update {
            self.checkpoint_updates.push(update);
        }
        self.bytes = self.bytes.saturating_add(add_bytes);
        self.updated_at = SystemTime::now();
        Ok(())
    }
    fn take(
        &mut self,
    ) -> (
        HashMap<PartitionKey, WalPayload>,
        HashMap<OffsetKey, u64>,
        HashMap<PartitionKey, Vec<crate::plugins::cdc::WalRowMeta>>,
        Vec<(String, crate::plugins::cdc::CheckpointEnvelope)>,
        u64,
    ) {
        let batches = std::mem::take(&mut self.batches);
        let offsets = std::mem::take(&mut self.offsets);
        let cdc_meta = std::mem::take(&mut self.cdc_meta);
        let checkpoint_updates = std::mem::take(&mut self.checkpoint_updates);
        let bytes = std::mem::replace(&mut self.bytes, 0);
        self.updated_at = SystemTime::now();
        (batches, offsets, cdc_meta, checkpoint_updates, bytes)
    }
}

fn next_ingest_batch_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn serialize_cdc_meta_to_blobs(
    cdc_meta: &HashMap<PartitionKey, Vec<crate::plugins::cdc::WalRowMeta>>,
    batches: &HashMap<PartitionKey, WalPayload>,
) -> HashMap<PartitionKey, Vec<u8>> {
    use crate::plugins::cdc::{admit_wal_row, WalPartMeta};
    let mut blobs: HashMap<PartitionKey, Vec<u8>> = HashMap::new();
    let ingest_batch_id = next_ingest_batch_id();
    for (key, rows) in cdc_meta.iter() {
        if rows.is_empty() {
            continue;
        }
        for row in rows {
            admit_wal_row(
                row,
                row.before.as_ref().map(|b| b.key.as_slice()).unwrap_or(&[]),
            )
            .expect("CDC update requires a before-image before a WAL row exists");
        }
        let arrow_row_count = batches.get(key).map(WalPayload::row_count).unwrap_or(0);
        let meta = WalPartMeta::cdc_stamped(rows.clone(), arrow_row_count, ingest_batch_id)
            .expect("CDC WAL metadata must align with Arrow rows before WAL serialization");
        let bytes = bincode::serialize(&meta)
            .expect("CDC WAL metadata must serialize before WAL segment write");
        blobs.insert(key.clone(), bytes);
    }
    blobs
}

fn schema_fingerprint(schema: &SchemaRef) -> String {
    crate::converters::skippr_arrow::wal_schema_fingerprint(schema)
}

pub struct Buffers;

impl Buffers {
    fn segment_meta_to_store_meta(
        meta: &HashMap<PartitionKey, SegmentPartitionMeta>,
    ) -> HashMap<PartitionKey, (u64, SystemTime)> {
        meta.iter()
            .map(|(key, value)| (key.clone(), (value.bytes, value.updated_at)))
            .collect()
    }

    pub(crate) fn live_segment_bytes() -> u64 {
        SEGMENT_LIVE
            .lock()
            .map(|guard| guard.bytes)
            .unwrap_or_default()
    }

    /// Register (or re-register) one catalog row's payload in the segment cache.
    pub(crate) fn register_catalog_row(
        handle: &crate::buffer::wal_handle::PipelineWalHandle,
        config: &Config,
        row: &skippr_wal_catalog::SegmentRow,
    ) -> Result<(), skippr_lease::DurableError> {
        let meta = handle.load_or_build_index_meta(row)?;
        let source = match &row.location {
            skippr_wal_catalog::PayloadLocation::Disk { path } => {
                SegmentSource::Disk(std::path::PathBuf::from(path))
            }
            skippr_wal_catalog::PayloadLocation::S3 { bucket, key } => {
                s3_wal_body_cache::remove(row.segment_id.as_str());
                SegmentSource::S3 {
                    key: key.clone(),
                    bucket: bucket.clone(),
                    body: None,
                }
            }
        };
        Self::segment_cache_register(config, row.segment_id.as_str(), source, meta)?;
        Ok(())
    }

    pub(crate) fn append_batches_to_live(batches: Vec<IngestBufferBatch>) -> Result<u64, String> {
        let mut added_bytes = 0u64;
        for mut ingest_buffer_batch in batches.into_iter() {
            let sink_ref = ingest_buffer_batch.sink_ref.clone();
            let namespace = ingest_buffer_batch._namespace.clone();
            let partition = ingest_buffer_batch._partition.clone();
            let time = ingest_buffer_batch._time;
            let schema_fingerprint = if ingest_buffer_batch._schema_fingerprint.is_empty() {
                match &ingest_buffer_batch.payload {
                    WalPayload::Copy(_) => crate::pipeline_type::COPY_WAL_FINGERPRINT.to_string(),
                    WalPayload::Arrow(_) => schema_fingerprint(&ingest_buffer_batch.schema),
                }
            } else {
                ingest_buffer_batch._schema_fingerprint.clone()
            };
            let key = PartitionKey {
                sink_ref,
                namespace,
                partition,
                time,
                schema_fingerprint,
            };

            let payload = std::mem::replace(
                &mut ingest_buffer_batch.payload,
                WalPayload::Arrow(Vec::new()),
            );
            if payload.is_empty() {
                if Config::log_wal_enabled() {
                    debug!(
                        "WAL: skipped write ns={} part={} time={:?} (empty payload)",
                        ingest_buffer_batch._namespace,
                        ingest_buffer_batch._partition,
                        ingest_buffer_batch._time
                    );
                }
                continue;
            }
            let batch_bytes = payload.estimated_bytes();
            added_bytes = added_bytes.saturating_add(batch_bytes);
            let mut seg = SEGMENT_LIVE
                .lock()
                .map_err(|_| "WAL live segment lock poisoned".to_string())?;
            seg.add(
                key,
                payload,
                &ingest_buffer_batch.offsets,
                ingest_buffer_batch.cdc_rows.take(),
                ingest_buffer_batch.checkpoint_update.take(),
            )?;
        }
        Ok(added_bytes)
    }

    async fn persist_snapshot_to_wal(
        config: &Config,
        snapshot: &mut SegmentSnapshot,
        offsets_db: &Offsets,
        context: &str,
    ) -> Result<SegmentWriteResult, ArrowError> {
        let snapshot_id = snapshot.id.clone();
        let partitions_meta = Self::segment_meta_to_store_meta(&snapshot.meta);
        if Config::debug_enabled() || Config::log_wal_enabled() {
            let partition_sample: Vec<String> = snapshot
                .meta
                .iter()
                .take(3)
                .map(|(key, part_meta)| {
                    format!("{}/{}/{}B", key.namespace, key.partition, part_meta.bytes)
                })
                .collect();
            info!(
                "WAL persist start context={} id={} partitions={} offsets={} total_bytes={} partition_sample={:?} offset_sample={:?}",
                context,
                snapshot_id,
                snapshot.meta.len(),
                snapshot.offsets.len(),
                snapshot.total_bytes,
                partition_sample,
                offset_sample(snapshot.offsets.iter(), 3)
            );
            append_wal_debug_trace(
                config,
                &format!(
                    "persist_start id={} context={} offsets={} bytes={}",
                    snapshot_id,
                    context,
                    snapshot.offsets.len(),
                    snapshot.total_bytes
                ),
            );
        }
        let write_result = match crate::buffer::wal_store::persist_snapshot(
            config,
            &snapshot_id,
            &snapshot.offsets,
            &snapshot.batches,
            &partitions_meta,
            &snapshot.part_meta_blobs,
            &snapshot
                .checkpoint_updates
                .iter()
                .cloned()
                .collect::<std::collections::HashMap<_, _>>(),
            snapshot.created_at,
        )
        .await
        {
            Ok(result) => result,
            Err(err) => {
                // Persist failed: do not ACK. Catalog may already have committed
                // (AfterCatalogCommit / post-commit I/O). Overlay is installed only
                // after persist returns Ok. Restart republishes from catalog if the
                // row landed.
                error!(
                    "Segment write failed ({}): id={} err={}",
                    context, snapshot_id, err
                );
                return Err(ArrowError::ExternalError(Box::new(err)));
            }
        };

        if Config::debug_enabled() || Config::log_wal_enabled() {
            info!(
                "WAL persist write returned id={} rows={} bytes={} offsets={}",
                snapshot_id,
                write_result.total_rows,
                write_result.meta.total_bytes,
                snapshot.offsets.len()
            );
            append_wal_debug_trace(
                config,
                &format!(
                    "persist_write_returned id={} rows={} bytes={}",
                    snapshot_id, write_result.total_rows, write_result.meta.total_bytes
                ),
            );
        }
        if Config::debug_enabled() || Config::log_wal_enabled() {
            info!("WAL persist catalog committed id={}", snapshot_id);
            append_wal_debug_trace(
                config,
                &format!("persist_catalog_committed id={}", snapshot_id),
            );
        }
        Self::segment_cache_register_from_write(config, &write_result)
            .map_err(|err| ArrowError::ExternalError(Box::new(err)))?;
        Self::wake_compactor();
        if is_s3_wal(config) {
            log_wal_s3_memory_obs("after_persist_register");
        }
        if Config::debug_enabled() || Config::log_wal_enabled() {
            info!(
                "WAL persist cached id={} partitions={} offset_sample={:?}",
                snapshot_id,
                write_result.meta.num_partitions,
                offset_sample(snapshot.offsets.iter(), 3)
            );
            append_wal_debug_trace(
                config,
                &format!(
                    "persist_cached id={} partitions={}",
                    snapshot_id, write_result.meta.num_partitions
                ),
            );
        }

        if Config::debug_enabled() || Config::log_wal_enabled() {
            let location_kind = match &write_result.location {
                crate::buffer::wal_store::SegmentWriteLocation::Disk { .. } => "disk",
                crate::buffer::wal_store::SegmentWriteLocation::S3 { .. } => "s3",
            };
            info!(
                "WAL persist committed id={} rows={} bytes={} location={}",
                snapshot_id, write_result.total_rows, write_result.meta.total_bytes, location_kind
            );
            append_wal_debug_trace(
                config,
                &format!(
                    "persist_committed id={} rows={} bytes={} location={}",
                    snapshot_id,
                    write_result.total_rows,
                    write_result.meta.total_bytes,
                    location_kind
                ),
            );
        }

        metrics_hot::record_wal_segment_closure(snapshot.created_at.elapsed().unwrap_or_default());
        Ok(write_result)
    }

    async fn flush_live_segment_to_wal(
        config: &Config,
        offsets_db: &Offsets,
    ) -> Result<(u64, u64), ArrowError> {
        let (to_flush_batches, to_flush_offsets, to_flush_cdc, to_flush_checkpoints, total_bytes) = {
            let mut guard = SEGMENT_LIVE.lock().unwrap();
            if guard.batches.is_empty() {
                return Ok((0, 0));
            }
            guard.flushed_at = SystemTime::now();
            let (b, o, c, cp, bytes) = guard.take();
            (b, o, c, cp, bytes)
        };

        let mut meta: HashMap<PartitionKey, SegmentPartitionMeta> = HashMap::new();
        for (key, payload) in to_flush_batches.iter() {
            meta.insert(
                key.clone(),
                SegmentPartitionMeta {
                    bytes: payload.estimated_bytes(),
                    updated_at: SystemTime::now(),
                },
            );
        }

        let part_meta_blobs = serialize_cdc_meta_to_blobs(&to_flush_cdc, &to_flush_batches);
        let mut snapshot = SegmentSnapshot::new(
            Helpers::random_str(16),
            to_flush_offsets,
            to_flush_batches,
            meta,
            total_bytes,
            part_meta_blobs,
            to_flush_checkpoints,
        );

        match Self::persist_snapshot_to_wal(config, &mut snapshot, offsets_db, "live flush").await {
            Ok(result) => Ok((result.total_rows, result.meta.total_bytes)),
            Err(e) => {
                // Persist failed without ACK. Source retries. Restoring live
                // would concatenate those retries into one segment.
                Err(e)
            }
        }
    }

    pub(crate) async fn flush_live_segment_for_writer(
        config: &Config,
        offsets_db: &Offsets,
    ) -> Result<(u64, u64), ArrowError> {
        Self::flush_live_segment_to_wal(config, offsets_db).await
    }

    pub fn start_compactor_service(
        config: &Config,
        shared_output: Arc<Box<dyn DataSink + Send + Sync>>,
        offsets_db: Arc<Offsets>,
    ) {
        use std::sync::atomic::Ordering as AO;
        if COMPACTOR_STARTED
            .compare_exchange(false, true, AO::Relaxed, AO::Relaxed)
            .is_err()
        {
            return;
        }
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<CompactorCommand>();
        if let Ok(mut guard) = COMPACTOR_COMMAND_TX.lock() {
            *guard = Some(tx);
        }
        let handle = tokio::spawn(Self::run_compactor_service(
            config.clone(),
            rx,
            shared_output,
            offsets_db,
        ));
        if let Ok(mut guard) = COMPACTOR_HANDLE.lock() {
            *guard = Some(handle);
        }
    }

    pub fn wake_compactor() {
        let tx = {
            let guard = match COMPACTOR_COMMAND_TX.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            guard.clone()
        };
        if let Some(tx) = tx {
            let _ = tx.send(CompactorCommand::Wake);
        }
    }

    pub async fn drain_and_stop_compactor(config: &Config, offsets_db: Arc<Offsets>) -> bool {
        let _ = flush_all_segments(config, offsets_db).await;
        let tx = {
            let mut guard = match COMPACTOR_COMMAND_TX.lock() {
                Ok(g) => g,
                Err(_) => return false,
            };
            guard.take()
        };
        let Some(tx) = tx else {
            return true;
        };
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<bool>();
        if tx.send(CompactorCommand::DrainAndStop(done_tx)).is_err() {
            return false;
        }
        let drain_started = std::time::Instant::now();
        let mut last_progress_log = std::time::Instant::now();
        let drain_progress = CompactorDrainProgress::new();
        let mut drain_heartbeat = CompactorDrainHeartbeat::new();
        info!("Compactor drain: started waiting for grouped WAL compactions/uploads to finish");
        tokio::pin!(done_rx);
        let drain_result = loop {
            tokio::select! {
                res = &mut done_rx => break res,
                _ = tokio_sleep(TokioDuration::from_secs(1)) => {
                    let uploads_in_flight =
                        crate::metrics::counters::UPLOADS_IN_FLIGHT.load(AtomicOrdering::Relaxed);
                    let wal_in_flight =
                        crate::metrics::counters::WAL_COMPACTIONS_IN_FLIGHT.load(AtomicOrdering::Relaxed);
                    let reclaimable_wal = Self::has_reclaimable_wal(config);
                    let has_backlog =
                        wal_in_flight > 0 || uploads_in_flight > 0 || reclaimable_wal;
                    if last_progress_log.elapsed() >= std::time::Duration::from_secs(5) {
                        let interval = last_progress_log.elapsed();
                        let remaining = Self::reclaimable_wal_partition_count(config);
                        let counters = WalCompactionCounterSnapshot::capture();
                        let since_drain = drain_progress.deltas_since_drain_start();
                        let since_last = drain_heartbeat.deltas_since_last_log();
                        let in_flight_summary = format_in_flight_grouped_compactions();
                        let status_summary = format_compactor_drain_status_summary(
                            drain_started.elapsed(),
                            interval,
                            counters,
                            since_last,
                            remaining,
                            wal_in_flight,
                            uploads_in_flight,
                        );
                        info!("{status_summary}");
                        debug!(
                            "Compactor drain: waiting drain_elapsed={}s wal_in_flight={} uploads_in_flight={} remaining={} wal_parts_started={} wal_parts_completed={} wal_parts_since_drain=+{} wal_parts_since_last=+{} txn_started={} txn_completed={} txn_failed={} txn_since_drain=+{} txn_since_last=+{} active_grouped=[{}]",
                            drain_started.elapsed().as_secs(),
                            wal_in_flight,
                            uploads_in_flight,
                            remaining,
                            counters.wal_parts_started,
                            counters.wal_parts_completed,
                            since_drain.wal_parts_completed,
                            since_last.wal_parts_completed,
                            counters.txn_started,
                            counters.txn_completed,
                            counters.txn_failed,
                            since_drain.txn_completed,
                            since_last.txn_completed,
                            in_flight_summary,
                        );
                        last_progress_log = std::time::Instant::now();
                    }
                    if has_backlog && Config::log_wal_enabled() {
                        debug!(
                            "Compactor drain: wal_in_flight={} uploads_in_flight={} reclaimable_wal={}",
                            wal_in_flight,
                            uploads_in_flight,
                            reclaimable_wal
                        );
                    }
                }
            }
        };
        match drain_result {
            Ok(true) => {
                let handle = {
                    let mut guard = match COMPACTOR_HANDLE.lock() {
                        Ok(g) => g,
                        Err(_) => return false,
                    };
                    guard.take()
                };
                if let Some(handle) = handle {
                    match handle.await {
                        Ok(()) => {
                            COMPACTOR_STARTED.store(false, std::sync::atomic::Ordering::Relaxed);
                            let since_drain = drain_progress.deltas_since_drain_start();
                            info!(
                                "Compactor drain: finished drain_elapsed={}s wal_parts_completed_since_drain=+{} txn_completed_since_drain=+{} txn_failed_since_drain=+{}",
                                drain_started.elapsed().as_secs(),
                                since_drain.wal_parts_completed,
                                since_drain.txn_completed,
                                since_drain.txn_failed,
                            );
                            true
                        }
                        Err(e) => {
                            warn!("Compactor task join error after drain: {e}");
                            false
                        }
                    }
                } else {
                    COMPACTOR_STARTED.store(false, std::sync::atomic::Ordering::Relaxed);
                    true
                }
            }
            Ok(false) | Err(_) => {
                let handle = {
                    let mut guard = match COMPACTOR_HANDLE.lock() {
                        Ok(g) => g,
                        Err(_) => return false,
                    };
                    guard.take()
                };
                if let Some(handle) = handle {
                    handle.abort();
                }
                COMPACTOR_STARTED.store(false, std::sync::atomic::Ordering::Relaxed);
                false
            }
        }
    }

    async fn run_compactor_service(
        config: Config,
        mut rx: tokio::sync::mpsc::UnboundedReceiver<CompactorCommand>,
        shared_output: Arc<Box<dyn DataSink + Send + Sync>>,
        offsets_db: Arc<Offsets>,
    ) {
        let mut drain_reply: Option<tokio::sync::oneshot::Sender<bool>> = None;
        let mut consecutive_failures: u32 = 0;
        let mut stop_requested = false;
        loop {
            let force = drain_reply.is_some();
            let did_work = {
                let mut control = CompactionCycleControl {
                    rx: &mut rx,
                    drain_reply: &mut drain_reply,
                    stop_requested: &mut stop_requested,
                };
                Self::run_compaction_cycle(
                    &config,
                    force,
                    shared_output.clone(),
                    offsets_db.clone(),
                    Some(&mut control),
                )
                .await
            };
            if stop_requested {
                break;
            }
            let force = drain_reply.is_some();
            if force && !did_work {
                let wal_in_flight = crate::metrics::counters::WAL_COMPACTIONS_IN_FLIGHT
                    .load(std::sync::atomic::Ordering::Relaxed);
                let uploads_in_flight = crate::metrics::counters::UPLOADS_IN_FLIGHT
                    .load(std::sync::atomic::Ordering::Relaxed);
                let active_jobs = crate::metrics::counters::COMPACTION_ACTIVE_JOBS
                    .load(std::sync::atomic::Ordering::Relaxed);
                if wal_in_flight == 0 && uploads_in_flight == 0 && active_jobs == 0 {
                    if let Some(reply) = drain_reply.take() {
                        let _ = reply.send(COMPACT_FAILURES.is_empty());
                    }
                    break;
                }
            }

            if did_work {
                consecutive_failures = 0;
            } else if !COMPACT_FAILURES.is_empty() {
                consecutive_failures = consecutive_failures.saturating_add(1);
                let backoff_ms =
                    (500u64 * 2u64.saturating_pow(consecutive_failures.min(6))).min(30_000);
                debug!(
                    "Compactor: backoff {}ms after {} consecutive failure cycles",
                    backoff_ms, consecutive_failures
                );
                tokio_sleep(TokioDuration::from_millis(backoff_ms)).await;
            }

            if did_work {
                continue;
            }

            tokio::select! {
                cmd = rx.recv() => {
                    match cmd {
                        Some(CompactorCommand::Wake) => {}
                        Some(CompactorCommand::DrainAndStop(reply)) => {
                            accept_drain_and_stop(reply, &mut drain_reply);
                        }
                        None => break,
                    }
                }
                _ = tokio_sleep(Self::compactor_idle_backoff()) => {}
            }
        }
        COMPACTOR_STARTED.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    async fn run_compaction_cycle(
        config: &Config,
        force: bool,
        shared_output: Arc<Box<dyn DataSink + Send + Sync>>,
        _offsets_db: Arc<Offsets>,
        mut control: Option<&mut CompactionCycleControl<'_>>,
    ) -> bool {
        let _admission = match crate::pipeline_backend::pipeline_key(config)
            .map_err(|err| err.to_string())
            .and_then(|key| crate::migration::gate::try_admit(&key).map_err(|err| err.to_string()))
        {
            Ok(admission) => admission,
            Err(err) => {
                debug!(error = %err, "compaction cycle deferred");
                return true;
            }
        };
        crate::processor::load_compaction_snapshot(&config.get_pipeline_name());
        if let Some(handle) = crate::buffer::wal_store::ingest_wal_handle() {
            if let Err(err) = handle.redo_acked_compactions().await {
                warn!(error = %err, "compaction cycle deferred catalog reclaim");
            }
        }
        let ingest_paused = crate::data_dir_ingest_paused();
        let drain_requested = force;
        let force = force || ingest_paused;
        crate::ingest::tuner::set_flush_drain(drain_requested);
        let ready_work = compaction_index().reclaimable_slice_count(force, Self::now_secs());
        metrics_hot::set_compaction_planner_ready_work_count(ready_work);
        let measured_backlog = force || Self::ingest_tick_has_flush_backlog();
        let capability = shared_output.capability();
        let snapshot = crate::ingest::tuner::update_flush_budget(measured_backlog, None);
        let slot = FlushBudgetSlot::new(Arc::new(FlushExecutionBudget::from_snapshot(
            snapshot, capability,
        )));
        let concurrency = slot.load().scheduler_limit();

        let currently_in_flight = crate::metrics::counters::WAL_COMPACTIONS_IN_FLIGHT
            .load(std::sync::atomic::Ordering::Relaxed);
        let executable_slots = concurrency.saturating_sub(currently_in_flight);
        if executable_slots == 0 {
            return false;
        }

        let budget = slot.load();
        debug!(
            "Compactor: execution budget generation={} scheduler={} decode={} sink={} executable_slots={}",
            budget.generation(),
            budget.scheduler_limit(),
            budget.decode_limit(),
            budget.sink_limit(),
            executable_slots,
        );

        let planner_output = shared_output.clone();
        let planner_slot = slot.clone();
        let executor_output = shared_output.clone();
        let executor_slot = slot.clone();
        let retune_slot = slot.clone();
        let made_progress = drive_work_conserving(
            executable_slots,
            force,
            move |slots, plan_force, active_by_lane, blocked_lanes| {
                let works = Self::next_compaction_transactions(
                    config,
                    slots,
                    plan_force,
                    planner_output.as_ref().as_ref(),
                    active_by_lane,
                    blocked_lanes,
                    planner_slot.load().sink_limit(),
                );
                CompactionPlanBatch {
                    works,
                    ready_work_remaining: Self::has_ready_compaction_work(config, plan_force),
                }
            },
            move |work| {
                Self::compaction_job_future(
                    config.clone(),
                    work,
                    executor_output.clone(),
                    executor_slot.load(),
                )
            },
            control.as_deref_mut(),
            BUDGET_RETUNE_INTERVAL,
            move || {
                let snapshot = crate::ingest::tuner::update_flush_budget(
                    force || Self::ingest_tick_has_flush_backlog(),
                    None,
                );
                let budget = Arc::new(FlushExecutionBudget::from_snapshot(snapshot, capability));
                let limit = budget.scheduler_limit();
                retune_slot.store(budget);
                limit
            },
        )
        .await;

        let sweep_force = control
            .as_deref()
            .map(|control| control.force(force))
            .unwrap_or(force);
        let _ = (sweep_force, is_s3_wal(config));
        made_progress
    }

    fn compactor_idle_backoff() -> TokioDuration {
        TokioDuration::from_millis(100)
    }

    fn compaction_job_future(
        config: Config,
        work: CompactionWork,
        shared_output: Arc<Box<dyn DataSink + Send + Sync>>,
        budget: Arc<FlushExecutionBudget>,
    ) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        let mut reservation = CompactionReservationGuard::new(&work);
        Box::pin(async move {
            let sink_ref = work.txn.sink_ref.clone();
            let namespace = work.txn.namespace.clone();
            let compaction_id = work.txn.id.clone();
            let target = work.txn.target_filename.clone();
            // From the first poll onward compact_grouped_work owns release through
            // its WorkGuard. Before that, this future owns the planner reservation.
            reservation.handoff();
            match Self::compact_grouped_work(&config, work, shared_output, budget).await {
                Ok(compacted) => compacted,
                Err(err) => {
                    error!(
                        "Compactor: grouped compaction failed sink_ref={} namespace={} compaction_id={} target={} err={}",
                        sink_ref, namespace, compaction_id, target, err
                    );
                    false
                }
            }
        })
    }

    fn has_ready_compaction_work(config: &Config, force: bool) -> bool {
        Self::hydrate_planner(config);
        compaction_index().reclaimable_slice_count(force, Self::now_secs()) > 0
    }

    pub(crate) const GROUPED_COMPACTION_TIMEOUT_SECS: u64 = 900;

    pub(crate) fn grouped_compaction_timeout() -> TokioDuration {
        TokioDuration::from_secs(Self::GROUPED_COMPACTION_TIMEOUT_SECS)
    }

    pub fn has_reclaimable_wal(config: &Config) -> bool {
        Self::reclaimable_wal_partition_count(config) > 0
    }

    /// Flush-tuner backlog for ingest ticks. Does not hydrate the planner.
    pub(crate) fn ingest_tick_has_flush_backlog() -> bool {
        use std::sync::atomic::Ordering as AO;
        let inflight_or_ready =
            crate::metrics::counters::COMPACTION_PLANNER_READY_WORK_COUNT.load(AO::Relaxed) > 0
                || crate::metrics::counters::WAL_COMPACTIONS_IN_FLIGHT.load(AO::Relaxed) > 0
                || crate::metrics::counters::COMPACTION_ACTIVE_JOBS.load(AO::Relaxed) > 0
                || crate::metrics::counters::COMPACTION_INFLIGHT_SLICE_COUNT.load(AO::Relaxed) > 0;
        if inflight_or_ready {
            return crate::ingest::tuner::ingest_tick_has_backlog(false, false, true, false);
        }
        let started = COMPACTOR_STARTED.load(AO::Relaxed);
        let mut index = compaction_index();
        let loaded = index.manifests_loaded();
        let reclaimable = loaded && index.reclaimable_slice_count(true, Self::now_secs()) > 0;
        crate::ingest::tuner::ingest_tick_has_backlog(started, loaded, false, reclaimable)
    }

    pub(crate) fn reclaimable_wal_partition_count(config: &Config) -> usize {
        Self::hydrate_planner(config);
        Self::reclaimable_wal_partition_count_in_memory()
    }

    fn reclaimable_wal_partition_count_in_memory() -> usize {
        compaction_index().reclaimable_slice_count(true, Self::now_secs())
    }

    fn grouped_write_semantics(capability: &SinkCapability) -> SinkWriteSemantics {
        match capability.retry_semantics {
            SinkRetrySemantics::TransactionalIdempotent
            | SinkRetrySemantics::FinalStateIdempotent => SinkWriteSemantics::ExactOnce,
            SinkRetrySemantics::DeterministicOverwrite => SinkWriteSemantics::IdempotentAtLeastOnce,
            SinkRetrySemantics::AtLeastOnce | SinkRetrySemantics::NonRetryable => {
                SinkWriteSemantics::AtLeastOnce
            }
        }
    }

    // ── Segment cache: single write / single remove / unified read ──────

    fn segment_cache_register(
        config: &Config,
        catalog_id: &str,
        source: SegmentSource,
        meta: SegmentFileMetadata,
    ) -> io::Result<()> {
        let id = catalog_id.to_string();
        let source_id = source.display_name();
        let source_descriptor = Self::source_descriptor(&source);
        let seq = crate::buffer::wal_store::ingest_wal_handle()
            .and_then(|handle| handle.segment_seq(&id).ok().flatten())
            .unwrap_or(0);
        let mut indexed_slices = Vec::with_capacity(meta.index.len());
        for (ordinal, idx) in meta.index.iter().enumerate() {
            let slice_done = crate::buffer::wal_store::ingest_wal_handle()
                .and_then(|handle| handle.slice_is_done(&id, ordinal as u32).ok())
                .unwrap_or(false);
            if slice_done {
                continue;
            }
            let schema_fingerprint = Self::schema_fingerprint_for_group(idx, &meta);
            let wal_ref = WalPartRef {
                segment_id: id.clone(),
                source: source_descriptor.clone(),
                start: idx.start,
                len: idx.len,
                key: idx.key.clone(),
                cdc_meta_hash: idx.part_meta_summary.canonical_hash(),
                ordinal: idx.slice_ordinal,
            };
            indexed_slices.push(IndexedCompactionSlice {
                id: crate::buffer::compaction_index::CompactionSliceId {
                    segment_id: id.clone(),
                    source_id: source_id.clone(),
                    start: idx.start,
                    len: idx.len,
                },
                group_key: Self::grouping_key(idx, &schema_fingerprint),
                index_entry: idx.clone(),
                wal_ref,
                seq,
            });
        }
        SEGMENT_CACHE.insert(
            id.clone(),
            CachedSegment {
                source,
                meta: Arc::new(meta),
            },
        );
        let mut index = compaction_index();
        index.register_segment(
            &id,
            indexed_slices,
            Self::compaction_ready_byte_threshold(config)?,
            config.get_pipeline_buffer_threshold_seconds() as u64,
            Self::now_secs(),
        );
        metrics_hot::set_compaction_planner_ready_work_count(index.ready_queue_depth());
        Ok(())
    }

    fn segment_cache_remove(segment_id: &str) {
        SEGMENT_CACHE.remove(segment_id);
        let mut index = compaction_index();
        index.remove_segment(segment_id);
        metrics_hot::set_compaction_planner_ready_work_count(index.ready_queue_depth());
        s3_wal_body_cache::remove(segment_id);
    }

    pub(crate) fn forget_reclaimed_segment(segment_id: &str) {
        Self::segment_cache_remove(segment_id);
    }

    pub(crate) fn hydrate_from_catalog(
        handle: &crate::buffer::wal_handle::PipelineWalHandle,
        config: &Config,
    ) {
        let _guard = hydrate_lock();
        Self::hydrate_from_catalog_locked(handle, config);
    }

    fn hydrate_from_catalog_locked(
        handle: &crate::buffer::wal_handle::PipelineWalHandle,
        config: &Config,
    ) {
        let Ok(rows) = handle.live_segment_rows() else {
            return;
        };
        let started = Instant::now();
        let live_segments = rows.len();
        info!(live_segments, "WAL catalog hydrate begin");
        #[cfg(test)]
        {
            HYDRATE_BEGIN_COUNT.fetch_add(1, AtomicOrdering::SeqCst);
            let inflight = HYDRATE_IN_FLIGHT.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            HYDRATE_MAX_IN_FLIGHT.fetch_max(inflight, AtomicOrdering::SeqCst);
            let delay_ms = HYDRATE_TEST_DELAY_MS.load(AtomicOrdering::SeqCst);
            if delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
        }
        let live: HashSet<String> = rows
            .iter()
            .map(|seg| seg.segment_id.as_str().to_string())
            .collect();
        let stale: Vec<String> = SEGMENT_CACHE
            .iter()
            .map(|entry| entry.key().clone())
            .filter(|id| !live.contains(id))
            .collect();
        for id in stale {
            SEGMENT_CACHE.remove(&id);
            s3_wal_body_cache::remove(&id);
        }
        let mut admitted = 0u64;
        let mut skipped_layer = 0u64;
        let mut unreadable = 0u64;
        for row in rows {
            if !Self::location_matches_layer(config, &row.location) {
                skipped_layer += 1;
                warn!(
                    segment = row.segment_id.as_str(),
                    "hydrate skipped payload location that does not match WAL layer; row kept"
                );
                continue;
            }
            match Self::register_catalog_row(handle, config, &row) {
                Ok(()) => {
                    admitted += 1;
                    if admitted % crate::buffer::wal_handle::WAL_CATALOG_PROGRESS_EVERY == 0 {
                        info!(
                            segments = admitted,
                            live_segments, "WAL catalog hydrate progress"
                        );
                    }
                }
                Err(err) => {
                    unreadable += 1;
                    warn!(
                        segment = row.segment_id.as_str(),
                        error = %err,
                        "hydrate kept unreadable catalog row; payload not registered"
                    );
                }
            }
        }
        let mut sent_retried = 0u64;
        let manifests = match handle.compaction_transactions() {
            Ok(rows) => rows
                .into_iter()
                .filter(|txn| !matches!(txn.state, CompactionTransactionState::Acked))
                .map(|mut txn| {
                    if matches!(txn.state, CompactionTransactionState::Sent) {
                        sent_retried += 1;
                        txn.state = CompactionTransactionState::Pending;
                    }
                    txn
                })
                .collect(),
            Err(err) => {
                warn!(error = %err, "failed to load compaction rows for planner hydrate");
                Vec::new()
            }
        };
        let mut index = compaction_index();
        index.drop_segments_not_in(&live);
        index.install_manifests(manifests);
        metrics_hot::set_compaction_planner_ready_work_count(index.ready_queue_depth());
        info!(
            segments = admitted,
            live_segments,
            sent_retried,
            skipped_layer,
            unreadable,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "WAL catalog hydrate complete"
        );
        #[cfg(test)]
        {
            HYDRATE_IN_FLIGHT.fetch_sub(1, AtomicOrdering::SeqCst);
            HYDRATE_COMPLETE_COUNT.fetch_add(1, AtomicOrdering::SeqCst);
        }
    }

    fn segment_cache_register_from_write(
        config: &Config,
        result: &SegmentWriteResult,
    ) -> io::Result<()> {
        let source = match &result.location {
            SegmentWriteLocation::Disk { path } => SegmentSource::Disk(path.clone()),
            SegmentWriteLocation::S3 { key, bucket } => SegmentSource::S3 {
                key: key.clone(),
                bucket: bucket.clone(),
                body: None,
            },
        };
        let id = source.segment_id().to_string();
        Self::segment_cache_register(config, &id, source, result.meta.clone())
    }

    fn patch_manifest_semantics(
        mut txn: CompactionTransaction,
        output: &dyn DataSink,
    ) -> Option<CompactionTransaction> {
        let cap = output.capability_for_sink_ref(&txn.sink_ref)?;
        let expected = Self::grouped_write_semantics(cap);
        if txn.semantics != expected {
            txn.semantics = expected;
        }
        Some(txn)
    }

    fn source_descriptor(source: &SegmentSource) -> SegmentSourceDescriptor {
        match source {
            SegmentSource::Disk(path) => SegmentSourceDescriptor::Disk { path: path.clone() },
            SegmentSource::Wal { uri, .. } => SegmentSourceDescriptor::Wal { uri: uri.clone() },
            SegmentSource::S3 { bucket, key, .. } => SegmentSourceDescriptor::S3 {
                bucket: bucket.clone(),
                key: key.clone(),
            },
        }
    }

    fn schema_fingerprint_for_meta(meta: &SegmentFileMetadata) -> String {
        let mut hasher = Sha256::new();
        for idx in meta.index.iter() {
            hasher.update(idx.key.namespace.as_bytes());
            hasher.update([0]);
            hasher.update(idx.key.schema_fingerprint.as_bytes());
            hasher.update([0]);
        }
        hex::encode(hasher.finalize())
    }

    fn grouping_key(
        idx: &SegmentPartitionIndexEntry,
        schema_fingerprint: &str,
    ) -> CompactionGroupKey {
        let kind = if idx.part_meta_summary.is_cdc() {
            CompactionKind::Cdc
        } else {
            CompactionKind::Append
        };
        CompactionGroupKey {
            sink_ref: idx.key.sink_ref.clone(),
            namespace: idx.key.namespace.clone(),
            partition: idx.key.partition.clone(),
            time: idx.key.time,
            schema_fingerprint: schema_fingerprint.to_string(),
            kind,
        }
    }

    fn schema_fingerprint_for_group(
        idx: &SegmentPartitionIndexEntry,
        meta: &SegmentFileMetadata,
    ) -> String {
        if idx.key.schema_fingerprint.is_empty() {
            Self::schema_fingerprint_for_meta(meta)
        } else {
            idx.key.schema_fingerprint.clone()
        }
    }

    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    fn sent_manifest_stale_secs() -> u64 {
        Config::getenv("WAL_COMPACTION_SENT_STALE_SECS", "300")
            .parse::<u64>()
            .ok()
            .filter(|value| *value > 0)
            .unwrap_or(300)
    }

    fn hydrate_planner(config: &Config) {
        if compaction_index().manifests_loaded() {
            return;
        }
        let _guard = hydrate_lock();
        if compaction_index().manifests_loaded() {
            return;
        }
        if let Some(handle) = crate::buffer::wal_store::ingest_wal_handle() {
            Self::hydrate_from_catalog_locked(&handle, config);
        }
    }

    fn location_matches_layer(
        config: &Config,
        location: &skippr_wal_catalog::PayloadLocation,
    ) -> bool {
        use crate::helpers::wal_storage::WalStorage;
        match (config.get_wal_storage(), location) {
            (WalStorage::S3, skippr_wal_catalog::PayloadLocation::S3 { .. }) => true,
            (WalStorage::Disk, skippr_wal_catalog::PayloadLocation::Disk { .. }) => true,
            _ => false,
        }
    }

    async fn persist_compaction_row(
        _config: &Config,
        txn: &CompactionTransaction,
    ) -> io::Result<()> {
        let Some(handle) = crate::buffer::wal_store::ingest_wal_handle() else {
            return Err(io::Error::other(
                "WAL catalog handle missing for compaction row",
            ));
        };
        let state = match txn.state {
            CompactionTransactionState::Pending => skippr_wal_catalog::CompactionState::Pending,
            CompactionTransactionState::Sent => skippr_wal_catalog::CompactionState::Sent,
            CompactionTransactionState::Acked => skippr_wal_catalog::CompactionState::Acked,
        };
        let body = serde_json::to_vec(txn).map_err(io::Error::other)?;
        handle
            .put_compaction(&txn.id, state, body)
            .await
            .map_err(|err| io::Error::other(err.to_string()))?;
        let mut index = compaction_index();
        index.upsert_manifest(txn.clone());
        metrics_hot::set_compaction_planner_ready_work_count(index.ready_queue_depth());
        Ok(())
    }

    fn remove_compaction_row(_config: &Config, id: &str) -> io::Result<()> {
        let Some(handle) = crate::buffer::wal_store::ingest_wal_handle() else {
            return Err(io::Error::other(
                "WAL catalog handle missing for compaction delete",
            ));
        };
        let compaction_id = skippr_wal_catalog::CompactionId::new(id)
            .map_err(|err| io::Error::other(err.to_string()))?;
        let present = matches!(
            handle
                .catalog()
                .get(&skippr_wal_catalog::CatalogKey::Compaction(compaction_id))
                .map_err(|err| io::Error::other(err.to_string()))?,
            Some(skippr_wal_catalog::CatalogRow::Compaction(_))
        );
        if present {
            crate::buffer::wal_store::block_on_async(async move {
                handle
                    .delete_compaction(id)
                    .await
                    .map_err(|err| io::Error::other(err.to_string()))
            })?;
        }
        let mut index = compaction_index();
        index.remove_manifest(id, Self::now_secs());
        metrics_hot::set_compaction_planner_ready_work_count(index.ready_queue_depth());
        Ok(())
    }

    fn next_compaction_transactions(
        config: &Config,
        limit: usize,
        force: bool,
        output: &dyn DataSink,
        active_by_lane: &HashMap<CompactionLaneKey, usize>,
        blocked_lanes: &HashSet<CompactionLaneKey>,
        per_sink_limit: usize,
    ) -> Vec<CompactionWork> {
        let mut planner_metrics = CompactionPlannerMetricGuard::new();
        let now_secs = Self::now_secs();
        let target_bytes = match Self::compaction_group_target_for_phase(config) {
            Ok(bytes) => bytes,
            Err(err) => {
                error!(error = %err, "compaction planner skipped this tick");
                return Vec::new();
            }
        };
        let ready_threshold = match Self::compaction_ready_byte_threshold(config) {
            Ok(bytes) => bytes,
            Err(err) => {
                error!(error = %err, "compaction planner skipped this tick");
                return Vec::new();
            }
        };
        let max_parts = Self::compaction_group_max_parts();
        let sent_stale_secs = Self::sent_manifest_stale_secs();
        let per_sink_limit = per_sink_limit.max(1);
        let mut out = Vec::with_capacity(limit);

        Self::hydrate_planner(config);
        let pending = compaction_index().reserve_ready_manifests(
            limit,
            per_sink_limit,
            now_secs,
            sent_stale_secs,
            active_by_lane,
            blocked_lanes,
        );
        for reserved in pending {
            let txn = reserved.txn;
            if reserved.retried_stale {
                warn!(
                    "Compactor: retrying stale sent manifest id={} sink_ref={} namespace={} age_secs={} attempts={}",
                    txn.id,
                    txn.sink_ref,
                    txn.namespace,
                    reserved.stale_age_secs,
                    txn.attempts,
                );
            }
            planner_metrics.slices_examined = planner_metrics
                .slices_examined
                .saturating_add(txn.refs.len() as u64);
            planner_metrics.segments_examined = planner_metrics.segments_examined.saturating_add(
                txn.refs
                    .iter()
                    .map(|wal_ref| wal_ref.segment_id.as_str())
                    .collect::<HashSet<_>>()
                    .len() as u64,
            );
            let txn_id = txn.id.clone();
            if let Some(work) = Self::work_from_manifest(config, txn, output) {
                out.push(work);
            } else {
                compaction_index().release_manifest(&txn_id);
            }
        }
        if !out.is_empty() {
            let ready_work = compaction_index().reclaimable_slice_count(force, now_secs);
            metrics_hot::set_compaction_planner_ready_work_count(ready_work);
            return out;
        }

        let plan = compaction_index().plan_ready(
            limit,
            force,
            now_secs,
            ready_threshold,
            config.get_pipeline_buffer_threshold_seconds() as u64,
            target_bytes,
            max_parts,
            per_sink_limit,
            active_by_lane.clone(),
            blocked_lanes.clone(),
        );
        planner_metrics.segments_examined = planner_metrics
            .segments_examined
            .saturating_add(plan.segments_examined);
        planner_metrics.slices_examined = planner_metrics
            .slices_examined
            .saturating_add(plan.slices_examined);
        for planned in plan.groups {
            let refs = planned
                .slices
                .iter()
                .map(|slice| slice.wal_ref.clone())
                .collect::<Vec<_>>();
            if let Some(work) = Self::work_from_planned_group(planned, output, config) {
                out.push(work);
            } else {
                compaction_index().release_refs(&refs, now_secs);
            }
        }
        let ready_work = compaction_index().reclaimable_slice_count(force, now_secs);
        metrics_hot::set_compaction_planner_ready_work_count(ready_work);
        out
    }

    fn compaction_group_target_bytes() -> u64 {
        Config::getenv(
            "WAL_COMPACTION_GROUP_TARGET_BYTES",
            &DEFAULT_COMPACTION_GROUP_TARGET_BYTES.to_string(),
        )
        .parse::<u64>()
        .ok()
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_COMPACTION_GROUP_TARGET_BYTES)
    }

    fn snapshot_compaction_grouping(config: &Config) -> io::Result<bool> {
        let key = crate::pipeline_backend::pipeline_key(config).map_err(io::Error::other)?;
        Ok(crate::plugins::cdc::pipeline_ingest_phase(&key)
            .map_err(|err| io::Error::other(err.to_string()))?
            == crate::plugins::cdc::SourceIngestPhase::SnapshotOrFiniteBatch)
    }

    fn compaction_ready_byte_threshold(config: &Config) -> io::Result<u64> {
        if Self::snapshot_compaction_grouping(config)? {
            Ok(SNAPSHOT_COMPACTION_GROUP_MIN_BYTES)
        } else {
            Ok(config.get_pipeline_buffer_threshold_bytes())
        }
    }

    fn compaction_group_target_for_phase(config: &Config) -> io::Result<u64> {
        if Self::snapshot_compaction_grouping(config)? {
            Ok(SNAPSHOT_COMPACTION_GROUP_TARGET_BYTES)
        } else {
            Ok(Self::compaction_group_target_bytes())
        }
    }

    fn compaction_group_max_parts() -> usize {
        Config::getenv(
            "WAL_COMPACTION_GROUP_MAX_PARTS",
            &DEFAULT_COMPACTION_GROUP_MAX_PARTS.to_string(),
        )
        .parse::<usize>()
        .ok()
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_COMPACTION_GROUP_MAX_PARTS)
    }

    fn work_from_planned_group(
        planned: PlannedCompactionGroup,
        output: &dyn DataSink,
        config: &Config,
    ) -> Option<CompactionWork> {
        let schema_fingerprint = planned.key.schema_fingerprint.clone();
        let mut entries = Vec::with_capacity(planned.slices.len());
        for slice in planned.slices {
            let cached = SEGMENT_CACHE.get(&slice.id.segment_id)?;
            if cached.source.display_name() != slice.id.source_id {
                return None;
            }
            if cached.source.disk_payload_missing() {
                warn!(
                    "Compactor: planned group skipped missing payload file segment_id={} source={}",
                    slice.id.segment_id,
                    cached.source.display_name()
                );
                return None;
            }
            let ordinal = slice.index_entry.slice_ordinal as usize;
            entries.push(CompactionEntry {
                source: cached.source.clone(),
                meta: cached.meta.clone(),
                ordinal,
                idx: slice.index_entry,
                wal_ref: slice.wal_ref,
                seq: slice.seq,
            });
        }
        Self::build_compaction_work(entries, schema_fingerprint, output, config)
    }

    fn cached_segment_for_manifest_ref(
        config: &Config,
        wal_ref: &WalPartRef,
    ) -> Option<CachedSegment> {
        if let Some(cached) = SEGMENT_CACHE.get(&wal_ref.segment_id) {
            return Some(cached.clone());
        }
        let source = Self::manifest_payload_source(wal_ref)?;
        let meta = match &source {
            SegmentSource::Disk(path) | SegmentSource::Wal { path, .. } => {
                SegmentFile::read_index_path(path).ok()?
            }
            SegmentSource::S3 { .. } => {
                let handle = crate::buffer::wal_store::ingest_wal_handle()?;
                let row = handle
                    .live_segment_rows()
                    .ok()?
                    .into_iter()
                    .find(|row| row.segment_id.as_str() == wal_ref.segment_id)?;
                handle.load_or_build_index_meta(&row).ok()?
            }
        };
        Self::segment_cache_register(config, &wal_ref.segment_id, source, meta).ok()?;
        SEGMENT_CACHE
            .get(&wal_ref.segment_id)
            .map(|cached| cached.clone())
    }

    fn manifest_payload_source(wal_ref: &WalPartRef) -> Option<SegmentSource> {
        if let Some(handle) = crate::buffer::wal_store::ingest_wal_handle() {
            if let Ok(id) = skippr_lease::SegmentId::new(&wal_ref.segment_id) {
                if let Ok(Some(skippr_wal_catalog::CatalogRow::Segment(row))) = handle
                    .catalog()
                    .get(&skippr_wal_catalog::CatalogKey::Segment(id))
                {
                    return Self::source_from_payload_location(&row.location);
                }
            }
        }
        match &wal_ref.source {
            SegmentSourceDescriptor::Disk { path } if path.is_file() => {
                Some(SegmentSource::Disk(path.clone()))
            }
            SegmentSourceDescriptor::S3 { bucket, key } => Some(SegmentSource::S3 {
                key: key.clone(),
                bucket: bucket.clone(),
                body: None,
            }),
            SegmentSourceDescriptor::Disk { .. } | SegmentSourceDescriptor::Wal { .. } => None,
        }
    }

    fn source_from_payload_location(
        location: &skippr_wal_catalog::PayloadLocation,
    ) -> Option<SegmentSource> {
        match location {
            skippr_wal_catalog::PayloadLocation::Disk { path } => {
                let path = PathBuf::from(path);
                path.is_file().then_some(SegmentSource::Disk(path))
            }
            skippr_wal_catalog::PayloadLocation::S3 { bucket, key } => Some(SegmentSource::S3 {
                key: key.clone(),
                bucket: bucket.clone(),
                body: None,
            }),
        }
    }

    fn manifest_slice_acked(segment_id: &str, ordinal: u32) -> bool {
        let Some(handle) = crate::buffer::wal_store::ingest_wal_handle() else {
            return false;
        };
        let Ok(id) = skippr_lease::SegmentId::new(segment_id) else {
            return false;
        };
        match handle
            .catalog()
            .get(&skippr_wal_catalog::CatalogKey::Segment(id))
        {
            Ok(Some(skippr_wal_catalog::CatalogRow::Segment(row))) => row.done.is_done(ordinal),
            Ok(None) => false,
            Ok(Some(_)) => false,
            Err(_) => false,
        }
    }

    fn work_from_manifest(
        config: &Config,
        txn: CompactionTransaction,
        output: &dyn DataSink,
    ) -> Option<CompactionWork> {
        if Self::manifest_refs_in_flight(&txn) {
            return None;
        }
        let sink_ref = txn.sink_ref.clone();
        let txn_id = txn.id.clone();
        let txn = match Self::patch_manifest_semantics(txn, output) {
            Some(txn) => txn,
            None => {
                warn!(
                    "Compactor: manifest resume skipped unknown sink_ref={}; catalog row kept",
                    sink_ref
                );
                let _ = txn_id;
                return None;
            }
        };
        let mut entries = Vec::with_capacity(txn.refs.len());
        let mut completed_refs = Vec::new();
        for wal_ref in txn.refs.iter() {
            let Some(cached) = Self::cached_segment_for_manifest_ref(config, wal_ref) else {
                warn!(
                    "Compactor: manifest resume skipped missing segment cache segment_id={} compaction_id={}; catalog row kept",
                    wal_ref.segment_id, txn.id
                );
                return None;
            };
            if cached.source.disk_payload_missing() {
                warn!(
                    "Compactor: manifest resume skipped missing payload file segment_id={} compaction_id={}; catalog row kept",
                    wal_ref.segment_id, txn.id
                );
                return None;
            }
            let Some((ordinal, idx)) = cached.meta.index.iter().enumerate().find(|(_, idx)| {
                idx.start == wal_ref.start && idx.len == wal_ref.len && idx.key == wal_ref.key
            }) else {
                warn!(
                    "Compactor: manifest resume skipped missing slice in cache segment_id={} start={} len={} compaction_id={}; catalog row kept",
                    wal_ref.segment_id, wal_ref.start, wal_ref.len, txn.id
                );
                return None;
            };
            let slice_done = Self::manifest_slice_acked(&wal_ref.segment_id, ordinal as u32);
            if slice_done {
                completed_refs.push(wal_ref.clone());
                continue;
            }
            if let Some(expected_hash) = wal_ref.cdc_meta_hash {
                if Some(expected_hash) != idx.part_meta_summary.canonical_hash() {
                    warn!(
                        "Compactor: manifest resume skipped metadata hash mismatch segment_id={} slice_ordinal={}",
                        wal_ref.segment_id,
                        idx.slice_ordinal
                    );
                    return None;
                }
            }
            entries.push(CompactionEntry {
                source: cached.source.clone(),
                meta: cached.meta.clone(),
                ordinal,
                idx: idx.clone(),
                wal_ref: wal_ref.clone(),
                seq: cached
                    .meta
                    .index
                    .iter()
                    .position(|item| item.slice_ordinal == idx.slice_ordinal)
                    .map(|_| {
                        crate::buffer::wal_store::ingest_wal_handle()
                            .and_then(|handle| {
                                handle.segment_seq(&wal_ref.segment_id).ok().flatten()
                            })
                            .unwrap_or(0)
                    })
                    .unwrap_or(0),
            });
        }
        if !completed_refs.is_empty() {
            compaction_index().complete_refs(&completed_refs);
        }
        if entries.is_empty() {
            warn!(
                "Compactor: manifest resume skipped empty remaining slices compaction_id={}; catalog row kept for bit-done reclaim",
                txn.id
            );
            return None;
        }
        let pipeline = Self::compaction_pipeline_key(config)?;
        Some(CompactionWork {
            pipeline,
            txn,
            entries,
        })
    }

    fn compaction_pipeline_key(config: &Config) -> Option<skippr_lease::PipelineKey> {
        match crate::pipeline_backend::pipeline_key(config) {
            Ok(pipeline) => Some(pipeline),
            Err(err) => {
                warn!("Compactor: config has no bound pipeline: {}", err);
                None
            }
        }
    }

    fn manifest_refs_in_flight(txn: &CompactionTransaction) -> bool {
        txn.refs.iter().any(|wal_ref| {
            COMPACTION_IN_FLIGHT.contains_key(&(
                wal_ref.source.stable_id(),
                wal_ref.start,
                wal_ref.len,
            ))
        })
    }

    fn build_compaction_work(
        entries: Vec<CompactionEntry>,
        schema_fingerprint_hint: String,
        output: &dyn DataSink,
        config: &Config,
    ) -> Option<CompactionWork> {
        let first = entries.first()?;
        let sink_ref = first.idx.key.sink_ref.clone();
        let cap = match output.capability_for_sink_ref(&sink_ref) {
            Some(cap) => cap,
            None => {
                warn!("Compactor: no sink registered for sink_ref={}", sink_ref);
                return None;
            }
        };
        let namespace = first.idx.key.namespace.clone();
        let write_policy = crate::plugins::source_contract::namespace_source_contract(&namespace)
            .map(|contract| contract.write_policy)
            .unwrap_or(crate::plugins::source_contract::WritePolicy::Append);
        let schema_fingerprint = if schema_fingerprint_hint.is_empty() {
            Self::schema_fingerprint_for_group(&first.idx, &first.meta)
        } else {
            schema_fingerprint_hint
        };
        let mut out_key = BufferChunker::encode_chunk_name(
            "output",
            Some(&sink_ref),
            Some(&namespace),
            Some(&first.idx.key.partition),
            first.idx.key.time,
            Some(&first.idx.key.schema_fingerprint),
        );
        let refs = entries
            .iter()
            .map(|entry| entry.wal_ref.clone())
            .collect::<Vec<_>>();
        let txn = CompactionTransaction::new(
            sink_ref,
            namespace,
            schema_fingerprint,
            write_policy,
            Self::grouped_write_semantics(cap),
            refs,
            String::new(),
        );
        out_key = format!("{}-c={}", out_key, txn.id);
        let txn = CompactionTransaction {
            target_filename: out_key,
            ..txn
        };
        let pipeline = Self::compaction_pipeline_key(config)?;
        Some(CompactionWork {
            pipeline,
            txn,
            entries,
        })
    }

    fn is_truncated_stream_error(err: &str) -> bool {
        err.contains("failed to fill whole buffer") || err.contains("UnexpectedEof")
    }

    fn quarantine_truncated_disk_segment(
        config: &Config,
        seg_path: &Path,
        diag: &str,
        seg_display: &str,
    ) {
        let Some(qdir) = crate::buffer::wal_store::ingest_quarantine_dir(config) else {
            error!(
                "Compactor: no catalog handle; refusing to quarantine {}",
                seg_display
            );
            return;
        };
        if let Err(err) = fs::create_dir_all(&qdir) {
            error!(
                "Compactor: failed to create quarantine dir {}: {}",
                qdir.to_string_lossy(),
                err
            );
            return;
        }
        let ts = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let base = seg_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        let qseg = qdir.join(format!("{}.{}.seg", base, ts));
        let qdiag = qdir.join(format!("{}.{}.diag.txt", base, ts));
        if !qseg.exists() {
            if let Err(err) = fs::copy(seg_path, &qseg) {
                error!(
                    "Compactor: quarantine copy failed seg={} to={} err={}",
                    seg_display,
                    qseg.to_string_lossy(),
                    err
                );
            }
        }
        if let Err(err) = fs::write(&qdiag, diag.as_bytes()) {
            error!(
                "Compactor: quarantine diag write failed seg={} path={} err={}",
                seg_display,
                qdiag.to_string_lossy(),
                err
            );
        }
        warn!("Compactor: truncated-stream quarantine seg={}", seg_display);
        crate::metrics::counters::add_quarantined_partitions(1);
    }

    fn quarantine_truncated_entries(
        config: &Config,
        entries: &[CompactionEntry],
        diag_prefix: &str,
        err: &str,
    ) {
        if !Self::is_truncated_stream_error(err) {
            return;
        }
        let mut quarantined = HashSet::new();
        for entry in entries {
            let (SegmentSource::Disk(seg_path) | SegmentSource::Wal { path: seg_path, .. }) =
                &entry.source
            else {
                continue;
            };
            let seg_display = entry.source.display_name();
            if !quarantined.insert(seg_display.clone()) {
                continue;
            }
            let file_len = entry.source.logical_byte_len(&entry.meta).unwrap_or(0);
            let diag = format!(
                "{diag_prefix} seg={} file_len={} start={} idx_len={} key={:?} error={}",
                seg_display, file_len, entry.idx.start, entry.idx.len, entry.idx.key, err
            );
            Self::quarantine_truncated_disk_segment(config, seg_path, &diag, &seg_display);
        }
    }

    /// Refresh the RAM planner from the catalog. Reclaim is catalog-driven.
    pub fn sweep_pressure_safe(config: &Config) -> WalSweepResult {
        if let Some(handle) = crate::buffer::wal_store::ingest_wal_handle() {
            Self::hydrate_from_catalog(&handle, config);
        }
        WalSweepResult::default()
    }

    fn indexed_wal_ref_count() -> usize {
        compaction_index().indexed_slice_count()
    }

    /// Refresh RAM from catalog rows. Payload footer/sha mismatches stay as rows
    /// and count as unreadable so pause-escape fails closed.
    pub fn catalog_pressure_reconcile(config: &Config) -> WalReconcileResult {
        let mut result = WalReconcileResult::default();
        if let Some(handle) = crate::buffer::wal_store::ingest_wal_handle() {
            Self::hydrate_from_catalog(&handle, config);
            match handle.catalog_segment_ids() {
                Ok(ids) => {
                    result.committed_segments = ids.len();
                    for id in ids {
                        if handle.payload_unreadable(&id) {
                            result.unreadable_segments =
                                result.unreadable_segments.saturating_add(1);
                        }
                    }
                }
                Err(err) => {
                    warn!(error = %err, "WAL catalog reconcile failed");
                    result.unreadable_segments = result.unreadable_segments.saturating_add(1);
                }
            }
        }
        result.indexed_refs = Self::indexed_wal_ref_count();
        result.schedulable_refs = Self::reclaimable_wal_partition_count(config);
        result
    }

    pub fn wal_pressure_snapshot(config: &Config) -> WalPressureSnapshot {
        let now_secs = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let last_progress = crate::metrics::counters::LAST_WAL_RECLAIM_PROGRESS_EPOCH_SECS
            .load(AtomicOrdering::Relaxed);
        let last_progress_age_secs = if last_progress == 0 {
            None
        } else {
            Some(now_secs.saturating_sub(last_progress))
        };
        WalPressureSnapshot {
            pipeline: config.get_pipeline_name(),
            committed_segments: Self::segs_remaining(config),
            indexed_refs: Self::indexed_wal_ref_count(),
            schedulable_refs: Self::reclaimable_wal_partition_count_in_memory(),
            sink_work_in_flight: crate::buffer::compaction_progress::sink_work_in_flight_count(),
            wal_compactions_in_flight: crate::metrics::counters::WAL_COMPACTIONS_IN_FLIGHT
                .load(AtomicOrdering::Relaxed),
            segments_deleted_cumulative: crate::metrics::counters::WAL_SEGMENTS_RECLAIMED_TOTAL
                .load(AtomicOrdering::Relaxed),
            bytes_reclaimed_cumulative: crate::metrics::counters::WAL_BYTES_RECLAIMED_TOTAL
                .load(AtomicOrdering::Relaxed),
            last_progress_age_secs,
        }
    }

    pub fn current_pipeline_work_exhausted(config: &Config) -> bool {
        let snapshot = Self::wal_pressure_snapshot(config);
        snapshot.schedulable_refs == 0
            && snapshot.wal_compactions_in_flight == 0
            && snapshot.sink_work_in_flight == 0
    }

    pub fn segs_remaining(_config: &Config) -> usize {
        crate::buffer::wal_store::ingest_wal_handle()
            .and_then(|handle| handle.catalog_segment_ids().ok())
            .map(|ids| ids.len())
            .unwrap_or(0)
    }

    /// Snapshot for DATA_DIR pause progress logs.
    pub fn pause_progress_snapshot(config: &Config) -> WalPauseProgress {
        let pressure = Self::wal_pressure_snapshot(config);
        WalPauseProgress {
            pipeline: pressure.pipeline,
            committed_segments: pressure.committed_segments,
            indexed_refs: pressure.indexed_refs,
            schedulable_refs: pressure.schedulable_refs,
            segs_remaining: pressure.committed_segments,
            reclaimable_partitions: pressure.schedulable_refs,
            sink_work_in_flight: pressure.sink_work_in_flight,
            wal_compactions_in_flight: pressure.wal_compactions_in_flight,
            segments_deleted_cumulative: pressure.segments_deleted_cumulative,
            bytes_reclaimed_cumulative: pressure.bytes_reclaimed_cumulative,
            last_progress_age_secs: pressure.last_progress_age_secs,
            wal_compactions_completed: crate::metrics::counters::WAL_COMPACTIONS_COMPLETED
                .load(AtomicOrdering::Relaxed),
            wal_txn_completed: crate::metrics::counters::WAL_COMPACTION_TRANSACTIONS_COMPLETED
                .load(AtomicOrdering::Relaxed),
            wal_refs_tombstoned: crate::metrics::counters::WAL_COMPACTION_REFS_TOMBSTONED
                .load(AtomicOrdering::Relaxed),
        }
    }

    fn read_disk_entry_batches(
        config: &Config,
        entry: &CompactionEntry,
        seg_path: &Path,
    ) -> io::Result<Vec<RecordBatch>> {
        if entry.idx.codec != crate::buffer::segment_file::PART_CODEC_ARROW {
            return Err(io::Error::other("expected Arrow WAL PART"));
        }
        let mut file = DirectIoFile::open(seg_path)?;
        file.seek(io::SeekFrom::Start(entry.idx.start))?;
        let reader = io::BufReader::new(file);
        use std::io::Read as IoRead;
        let mut take = reader.take(entry.idx.len);
        match StreamReader::try_new(&mut take, None) {
            Ok(stream_reader) => stream_reader
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| io::Error::other(err.to_string()))
                .or_else(|err| {
                    Self::maybe_quarantine_disk_read_error(config, entry, seg_path, &err)?;
                    Err(err)
                }),
            Err(err) => {
                let err_str = err.to_string();
                if Self::is_truncated_stream_error(&err_str) {
                    Self::quarantine_disk_read_error(config, entry, seg_path, &err_str);
                    return Err(io::Error::other(err_str));
                }
                Err(io::Error::other(err_str))
            }
        }
    }

    fn quarantine_disk_read_error(
        config: &Config,
        entry: &CompactionEntry,
        seg_path: &Path,
        err_str: &str,
    ) {
        let file_len = seg_path.metadata().map(|meta| meta.len()).unwrap_or(0);
        let seg_display = entry.source.display_name();
        let diag = format!(
            "seg={} file_len={} start={} idx_len={} key={:?} error={}",
            seg_display, file_len, entry.idx.start, entry.idx.len, entry.idx.key, err_str
        );
        Self::quarantine_truncated_disk_segment(config, seg_path, &diag, &seg_display);
    }

    fn maybe_quarantine_disk_read_error(
        config: &Config,
        entry: &CompactionEntry,
        seg_path: &Path,
        err: &io::Error,
    ) -> io::Result<()> {
        let err_str = err.to_string();
        if Self::is_truncated_stream_error(&err_str) {
            Self::quarantine_disk_read_error(config, entry, seg_path, &err_str);
        }
        Ok(())
    }

    fn read_entry_batches(
        config: &Config,
        entry: &CompactionEntry,
        s3_resolved: Option<Arc<Vec<u8>>>,
    ) -> io::Result<Vec<RecordBatch>> {
        if entry.idx.codec != crate::buffer::segment_file::PART_CODEC_ARROW {
            return Err(io::Error::other("expected Arrow WAL PART"));
        }
        match (&s3_resolved, &entry.source) {
            (Some(data), SegmentSource::S3 { .. }) => {
                let start = entry.idx.start as usize;
                let end = start.saturating_add(entry.idx.len as usize).min(data.len());
                let mut cursor = io::Cursor::new(&data[start..end]);
                StreamReader::try_new(&mut cursor, None)
                    .map_err(|err| io::Error::other(err.to_string()))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|err| io::Error::other(err.to_string()))
            }
            (None, SegmentSource::Disk(seg_path) | SegmentSource::Wal { path: seg_path, .. }) => {
                Self::read_disk_entry_batches(config, entry, seg_path)
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "grouped compaction source/body mismatch",
            )),
        }
    }

    fn grouped_stream_eager_max_parts() -> usize {
        Config::getenv(
            "WAL_GROUPED_STREAM_EAGER_MAX_PARTS",
            &DEFAULT_GROUPED_STREAM_EAGER_MAX_PARTS.to_string(),
        )
        .parse::<usize>()
        .ok()
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_GROUPED_STREAM_EAGER_MAX_PARTS)
    }

    fn grouped_stream_eager_max_bytes() -> u64 {
        Config::getenv(
            "WAL_GROUPED_STREAM_EAGER_MAX_BYTES",
            &DEFAULT_GROUPED_STREAM_EAGER_MAX_BYTES.to_string(),
        )
        .parse::<u64>()
        .ok()
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_GROUPED_STREAM_EAGER_MAX_BYTES)
    }

    fn should_build_grouped_stream_eager(work: &CompactionWork) -> bool {
        if work.entries.len() > Self::grouped_stream_eager_max_parts() {
            return false;
        }
        let total_bytes = work
            .entries
            .iter()
            .fold(0u64, |sum, entry| sum.saturating_add(entry.idx.bytes));
        total_bytes <= Self::grouped_stream_eager_max_bytes()
    }

    async fn build_eager_grouped_stream(
        config: &Config,
        work: &CompactionWork,
        expected_cdc_rows: Option<u64>,
    ) -> io::Result<(SendableRecordBatchStream, u64)> {
        use futures::StreamExt;
        let mut batches = Vec::new();
        let mut parts = std::pin::pin!(Self::read_entries_ordered(
            config,
            work.entries.clone(),
            Self::read_entry_batches,
        ));
        while let Some(part) = parts.next().await {
            let (entry, entry_batches) = part?;
            Self::check_cdc_entry_rows(&entry, &entry_batches)?;
            batches.extend(entry_batches);
        }

        let mut schema: Option<SchemaRef> = None;
        let mut seen_rows = 0u64;
        for batch in batches.iter() {
            if let Some(existing) = &schema {
                if existing.as_ref() != batch.schema().as_ref() {
                    return Err(io::Error::other("grouped compaction schema mismatch"));
                }
            } else {
                schema = Some(batch.schema());
            }
            seen_rows = seen_rows.saturating_add(batch.num_rows() as u64);
        }

        if let Some(expected) = expected_cdc_rows {
            if seen_rows != expected {
                return Err(io::Error::other(format!(
                    "CDC grouped WAL metadata expected {} rows but Arrow stream produced {} rows",
                    expected, seen_rows
                )));
            }
        }

        struct EagerGroupedWalBatchStream {
            schema: SchemaRef,
            batches: std::vec::IntoIter<RecordBatch>,
        }

        impl futures::Stream for EagerGroupedWalBatchStream {
            type Item = Result<RecordBatch, DataFusionError>;

            fn poll_next(
                mut self: Pin<&mut Self>,
                _cx: &mut TaskContext<'_>,
            ) -> TaskPoll<Option<Self::Item>> {
                TaskPoll::Ready(self.batches.next().map(Ok))
            }
        }

        impl RecordBatchStream for EagerGroupedWalBatchStream {
            fn schema(&self) -> SchemaRef {
                self.schema.clone()
            }
        }

        let schema = schema.unwrap_or_else(|| Arc::new(arrow_schema::Schema::empty()));
        Ok((
            Box::pin(EagerGroupedWalBatchStream {
                schema,
                batches: batches.into_iter(),
            }),
            seen_rows,
        ))
    }

    async fn resolve_entry_s3_body(entry: &CompactionEntry) -> io::Result<Option<Arc<Vec<u8>>>> {
        match &entry.source {
            SegmentSource::S3 {
                body: Some(body), ..
            } => Ok(Some(body.clone())),
            SegmentSource::S3 {
                body: None,
                bucket,
                key,
            } => s3_wal_body_cache::get_or_fetch(bucket, key, entry.source.segment_id())
                .await
                .map(Some),
            SegmentSource::Disk(_) | SegmentSource::Wal { .. } => Ok(None),
        }
    }

    /// Ordered, bounded WAL PART reads for one compaction transaction. Arrow and
    /// copy share one prefetch depth so a job cannot oversubscribe the blocking pool.
    fn read_entries_ordered<T, R>(
        config: &Config,
        entries: Vec<CompactionEntry>,
        read: R,
    ) -> impl futures::Stream<Item = io::Result<(CompactionEntry, T)>> + Send + 'static
    where
        T: Send + 'static,
        R: Fn(&Config, &CompactionEntry, Option<Arc<Vec<u8>>>) -> io::Result<T>
            + Copy
            + Send
            + 'static,
    {
        use futures::stream::{self, StreamExt};
        let config = config.clone();
        stream::iter(entries)
            .map(move |entry| {
                let cfg = config.clone();
                async move {
                    let s3_body = Self::resolve_entry_s3_body(&entry).await?;
                    tokio::task::spawn_blocking(move || {
                        let value = read(&cfg, &entry, s3_body)?;
                        Ok((entry, value))
                    })
                    .await
                    .map_err(|err| io::Error::other(err.to_string()))?
                }
            })
            .buffered(GROUPED_STREAM_PREFETCH_PARTS)
    }

    fn check_cdc_entry_rows(entry: &CompactionEntry, batches: &[RecordBatch]) -> io::Result<()> {
        let Some(expected) = entry.idx.part_meta_summary.row_count() else {
            return Ok(());
        };
        let actual = batches
            .iter()
            .map(|batch| batch.num_rows() as u64)
            .sum::<u64>();
        if actual != expected {
            return Err(io::Error::other(format!(
                "CDC WAL slice ordinal {} metadata expected {} rows but Arrow stream produced {} rows",
                entry.idx.slice_ordinal, expected, actual
            )));
        }
        Ok(())
    }

    fn pin_work_s3_segments(work: &CompactionWork) -> s3_wal_body_cache::S3BodyPin {
        s3_wal_body_cache::pin_segments(
            work.entries
                .iter()
                .filter(|entry| entry.source.is_s3())
                .map(|entry| entry.source.segment_id().to_string()),
        )
    }

    fn read_entry_part_meta(
        entry: &CompactionEntry,
        s3_resolved: Option<Arc<Vec<u8>>>,
    ) -> io::Result<Option<crate::plugins::cdc::WalPartMeta>> {
        match (&s3_resolved, &entry.source) {
            (Some(data), SegmentSource::S3 { .. }) => {
                SegmentFile::read_part_meta_from_bytes(data.as_ref(), &entry.idx)
            }
            (None, SegmentSource::Disk(seg_path) | SegmentSource::Wal { path: seg_path, .. }) => {
                let mut file = DirectIoFile::open(seg_path)?;
                SegmentFile::read_part_meta_from_reader(&mut file, &entry.idx)
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "grouped compaction metadata source/body mismatch",
            )),
        }
    }

    async fn load_entry_cdc_meta(
        entry: &CompactionEntry,
    ) -> io::Result<crate::plugins::cdc::WalPartMeta> {
        if !entry.idx.part_meta_summary.is_cdc() {
            return Err(io::Error::other(format!(
                "WAL slice ordinal {} is not CDC",
                entry.idx.slice_ordinal
            )));
        }
        let s3_body = Self::resolve_entry_s3_body(entry).await?;
        let entry_for_blocking = entry.clone();
        let meta = tokio::task::spawn_blocking(move || {
            Self::read_entry_part_meta(&entry_for_blocking, s3_body)
        })
        .await
        .map_err(|err| io::Error::other(err.to_string()))??
        .ok_or_else(|| {
            io::Error::other(format!(
                "CDC WAL slice ordinal {} has no metadata sidecar",
                entry.idx.slice_ordinal
            ))
        })?;
        if meta.kind != crate::plugins::cdc::WalPartKind::Cdc {
            return Err(io::Error::other(format!(
                "WAL slice ordinal {} metadata kind changed after indexing",
                entry.idx.slice_ordinal
            )));
        }
        Ok(meta)
    }

    async fn build_grouped_stream(
        config: &Config,
        work: &CompactionWork,
    ) -> io::Result<(
        SendableRecordBatchStream,
        Option<crate::plugins::cdc::SyncContext>,
        u64,
        Arc<AtomicU64>,
        bool,
    )> {
        let eager = Self::should_build_grouped_stream_eager(work);
        let _build_metrics = GroupedStreamBuildMetricGuard::new(eager);
        let mut cdc_rows = Vec::new();
        let mut saw_cdc = false;
        let mut saw_append = false;
        let mut total_rows = 0u64;

        for entry in work.entries.iter() {
            if entry.idx.part_meta_summary.is_cdc() {
                saw_cdc = true;
            } else {
                saw_append = true;
            }
        }

        if saw_cdc && saw_append {
            return Err(io::Error::other(format!(
                "grouped compaction transaction {} mixed CDC and append WAL parts",
                work.txn.id
            )));
        }

        let cdc_ctx = if saw_cdc {
            let mut ties = Vec::new();
            for entry in work.entries.iter() {
                if entry.seq == 0 {
                    return Err(io::Error::other(format!(
                        "CDC WAL slice {} has no catalog sequence",
                        entry.wal_ref.segment_id
                    )));
                }
                let meta = Self::load_entry_cdc_meta(entry).await?;
                total_rows = total_rows.saturating_add(meta.row_count);
                for row in 0..meta.rows.len() {
                    ties.push((entry.seq, entry.idx.slice_ordinal, row as u64));
                }
                cdc_rows.extend(meta.rows);
            }
            let part_meta = crate::plugins::cdc::WalPartMeta::cdc(cdc_rows, total_rows)
                .map_err(|err| io::Error::other(err.to_string()))?;
            let contract = crate::plugins::cdc::pipeline_cdc_contracts(&work.pipeline)
                .map_err(|err| io::Error::other(err.to_string()))?
                .and_then(|contracts| contracts.for_namespace(&work.txn.namespace));
            Some(crate::plugins::cdc::SyncContext {
                part_meta,
                contract,
                ties,
            })
        } else {
            None
        };
        let expected_cdc_rows = cdc_ctx.as_ref().map(|ctx| ctx.part_meta.row_count);
        let total_entries = work.entries.len();

        if eager {
            let (stream, seen_rows) =
                Self::build_eager_grouped_stream(config, work, expected_cdc_rows).await?;
            // Prefer Arrow row count for append; CDC meta matches Arrow after validation.
            let rows = if saw_cdc { total_rows } else { seen_rows };
            let row_counter = Arc::new(AtomicU64::new(rows));
            return Ok((stream, cdc_ctx, rows, row_counter, true));
        }

        enum GroupedStreamMsg {
            Batch {
                entry_index: usize,
                batch_index: usize,
                batch: RecordBatch,
            },
            EntryDone {
                entry_index: usize,
                batch_count: usize,
            },
        }

        let (tx, rx) = mpsc::channel::<Result<GroupedStreamMsg, DataFusionError>>(
            GROUPED_STREAM_CHANNEL_CAPACITY,
        );
        let entries = work.entries.clone();
        let producer_config = config.clone();
        let producer_handle = tokio::spawn(async move {
            use futures::StreamExt;
            let producer = Buffers::read_entries_ordered(
                &producer_config,
                entries,
                Buffers::read_entry_batches,
            )
            .enumerate()
            .map(|(entry_index, part)| {
                let (entry, batches) = part?;
                Buffers::check_cdc_entry_rows(&entry, &batches)?;
                Ok::<_, io::Error>((entry_index, batches))
            })
            .map(|result| result.map_err(|err| DataFusionError::External(Box::new(err))));

            let mut producer = std::pin::pin!(producer);
            while let Some(result) = producer.next().await {
                match result {
                    Ok((entry_index, batches)) => {
                        let batch_count = batches.len();
                        for (batch_index, batch) in batches.into_iter().enumerate() {
                            if tx
                                .send(Ok(GroupedStreamMsg::Batch {
                                    entry_index,
                                    batch_index,
                                    batch,
                                }))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        if tx
                            .send(Ok(GroupedStreamMsg::EntryDone {
                                entry_index,
                                batch_count,
                            }))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err)).await;
                        return;
                    }
                }
            }
        });

        // CDC: seed with metadata row count (known at build). Append: count Arrow rows as the
        // stream is consumed so complete/fail logs are accurate.
        let rows_known_at_build = saw_cdc;
        let row_counter = Arc::new(AtomicU64::new(if saw_cdc { total_rows } else { 0 }));

        struct GroupedWalBatchStream {
            schema: Option<SchemaRef>,
            rx: mpsc::Receiver<Result<GroupedStreamMsg, DataFusionError>>,
            producer_handle: tokio::task::JoinHandle<()>,
            next_entry_index: usize,
            next_batch_index: usize,
            reorder: BTreeMap<(usize, usize), RecordBatch>,
            entry_batch_counts: HashMap<usize, usize>,
            entries_done: usize,
            total_entries: usize,
            expected_cdc_rows: Option<u64>,
            seen_rows: u64,
            row_counter: Arc<AtomicU64>,
            count_into_counter: bool,
            emitted_cdc_count_error: bool,
            finished: bool,
        }

        impl GroupedWalBatchStream {
            fn record_emitted_rows(&mut self, batch_rows: u64) {
                self.seen_rows = self.seen_rows.saturating_add(batch_rows);
                if self.count_into_counter {
                    self.row_counter
                        .fetch_add(batch_rows, AtomicOrdering::Relaxed);
                }
            }

            fn try_emit_ready(&mut self) -> Option<Result<RecordBatch, DataFusionError>> {
                loop {
                    if self.next_entry_index >= self.total_entries {
                        return None;
                    }
                    if let Some(expected_count) =
                        self.entry_batch_counts.get(&self.next_entry_index)
                    {
                        if self.next_batch_index >= *expected_count {
                            self.next_entry_index += 1;
                            self.next_batch_index = 0;
                            continue;
                        }
                    } else {
                        return None;
                    }
                    match self
                        .reorder
                        .remove(&(self.next_entry_index, self.next_batch_index))
                    {
                        Some(batch) => {
                            if let Some(existing) = &self.schema {
                                if existing.as_ref() != batch.schema().as_ref() {
                                    self.finished = true;
                                    return Some(Err(DataFusionError::Internal(
                                        "grouped compaction schema mismatch".to_string(),
                                    )));
                                }
                            } else {
                                self.schema = Some(batch.schema());
                            }
                            self.record_emitted_rows(batch.num_rows() as u64);
                            self.next_batch_index += 1;
                            return Some(Ok(batch));
                        }
                        None => return None,
                    }
                }
            }

            fn finish_if_done(&mut self) -> TaskPoll<Option<Result<RecordBatch, DataFusionError>>> {
                if self.entries_done < self.total_entries
                    || !self.reorder.is_empty()
                    || self.next_entry_index < self.total_entries
                {
                    return TaskPoll::Pending;
                }
                if let Some(expected) = self.expected_cdc_rows {
                    if !self.emitted_cdc_count_error && self.seen_rows != expected {
                        self.emitted_cdc_count_error = true;
                        self.finished = true;
                        return TaskPoll::Ready(Some(Err(DataFusionError::Internal(format!(
                            "CDC grouped WAL metadata expected {} rows but Arrow stream produced {} rows",
                            expected, self.seen_rows
                        )))));
                    }
                }
                self.finished = true;
                TaskPoll::Ready(None)
            }
        }

        impl Drop for GroupedWalBatchStream {
            fn drop(&mut self) {
                self.producer_handle.abort();
            }
        }

        impl futures::Stream for GroupedWalBatchStream {
            type Item = Result<RecordBatch, DataFusionError>;

            fn poll_next(
                mut self: Pin<&mut Self>,
                cx: &mut TaskContext<'_>,
            ) -> TaskPoll<Option<Self::Item>> {
                if self.finished {
                    return TaskPoll::Ready(None);
                }
                if let Some(batch) = self.try_emit_ready() {
                    return TaskPoll::Ready(Some(batch));
                }
                match self.rx.poll_recv(cx) {
                    TaskPoll::Ready(Some(Ok(GroupedStreamMsg::Batch {
                        entry_index,
                        batch_index,
                        batch,
                    }))) => {
                        if entry_index == self.next_entry_index
                            && batch_index == self.next_batch_index
                        {
                            if let Some(existing) = &self.schema {
                                if existing.as_ref() != batch.schema().as_ref() {
                                    self.finished = true;
                                    return TaskPoll::Ready(Some(Err(DataFusionError::Internal(
                                        "grouped compaction schema mismatch".to_string(),
                                    ))));
                                }
                            } else {
                                self.schema = Some(batch.schema());
                            }
                            self.record_emitted_rows(batch.num_rows() as u64);
                            self.next_batch_index += 1;
                            TaskPoll::Ready(Some(Ok(batch)))
                        } else {
                            self.reorder.insert((entry_index, batch_index), batch);
                            if let Some(batch) = self.try_emit_ready() {
                                TaskPoll::Ready(Some(batch))
                            } else {
                                cx.waker().wake_by_ref();
                                TaskPoll::Pending
                            }
                        }
                    }
                    TaskPoll::Ready(Some(Ok(GroupedStreamMsg::EntryDone {
                        entry_index,
                        batch_count,
                    }))) => {
                        self.entry_batch_counts.insert(entry_index, batch_count);
                        self.entries_done += 1;
                        if let Some(batch) = self.try_emit_ready() {
                            TaskPoll::Ready(Some(batch))
                        } else {
                            let done = self.finish_if_done();
                            if matches!(done, TaskPoll::Pending) {
                                // We just consumed a channel item; poll_recv may not have registered
                                // a wake for messages that were already buffered behind it.
                                cx.waker().wake_by_ref();
                            }
                            done
                        }
                    }
                    TaskPoll::Ready(Some(Err(err))) => {
                        self.finished = true;
                        TaskPoll::Ready(Some(Err(err)))
                    }
                    TaskPoll::Ready(None) => {
                        if let Some(expected) = self.expected_cdc_rows {
                            if !self.emitted_cdc_count_error && self.seen_rows != expected {
                                self.emitted_cdc_count_error = true;
                                self.finished = true;
                                return TaskPoll::Ready(Some(Err(DataFusionError::Internal(
                                    format!(
                                        "CDC grouped WAL metadata expected {} rows but Arrow stream produced {} rows",
                                        expected, self.seen_rows
                                    ),
                                ))));
                            }
                        }
                        self.finished = true;
                        TaskPoll::Ready(None)
                    }
                    TaskPoll::Pending => TaskPoll::Pending,
                }
            }
        }

        impl RecordBatchStream for GroupedWalBatchStream {
            fn schema(&self) -> SchemaRef {
                self.schema
                    .clone()
                    .unwrap_or_else(|| Arc::new(arrow_schema::Schema::empty()))
            }
        }

        let stream = Box::pin(GroupedWalBatchStream {
            schema: None,
            rx,
            producer_handle,
            next_entry_index: 0,
            next_batch_index: 0,
            reorder: BTreeMap::new(),
            entry_batch_counts: HashMap::new(),
            entries_done: 0,
            total_entries,
            expected_cdc_rows,
            seen_rows: 0,
            row_counter: row_counter.clone(),
            count_into_counter: !saw_cdc,
            emitted_cdc_count_error: false,
            finished: false,
        });
        Ok((
            stream,
            cdc_ctx,
            if saw_cdc { total_rows } else { 0 },
            row_counter,
            rows_known_at_build,
        ))
    }

    fn mark_work_in_flight(work: &CompactionWork) -> bool {
        let mut inserted = Vec::new();
        for entry in work.entries.iter() {
            let key = (entry.source.display_name(), entry.idx.start, entry.idx.len);
            if COMPACTION_IN_FLIGHT.insert(key.clone(), ()).is_some() {
                for key in inserted {
                    COMPACTION_IN_FLIGHT.remove(&key);
                }
                let mut index = compaction_index();
                index.release_refs(&work.txn.refs, Self::now_secs());
                index.release_manifest(&work.txn.id);
                metrics_hot::set_compaction_planner_ready_work_count(index.ready_queue_depth());
                metrics_hot::set_compaction_inflight_slice_count(COMPACTION_IN_FLIGHT.len());
                return false;
            }
            inserted.push(key);
        }
        metrics_hot::set_compaction_inflight_slice_count(COMPACTION_IN_FLIGHT.len());
        true
    }

    fn release_work_in_flight(work: &CompactionWork) {
        for entry in work.entries.iter() {
            COMPACTION_IN_FLIGHT.remove(&(
                entry.source.display_name(),
                entry.idx.start,
                entry.idx.len,
            ));
        }
        metrics_hot::set_compaction_inflight_slice_count(COMPACTION_IN_FLIGHT.len());
        let mut index = compaction_index();
        index.release_refs(&work.txn.refs, Self::now_secs());
        index.release_manifest(&work.txn.id);
        metrics_hot::set_compaction_planner_ready_work_count(index.ready_queue_depth());
    }

    fn tombstone_grouped_work(_config: &Config, work: &CompactionWork) -> io::Result<()> {
        let mut index = compaction_index();
        index.complete_refs(&work.txn.refs);
        metrics_hot::set_compaction_planner_ready_work_count(index.ready_queue_depth());
        Ok(())
    }

    async fn commit_durable_compaction_reclaim(
        work: &CompactionWork,
        sent_txn: &crate::buffer::compaction_transaction::CompactionTransaction,
    ) -> io::Result<()> {
        let Some(handle) = crate::buffer::wal_store::ingest_wal_handle() else {
            return Err(io::Error::other(
                "WAL catalog handle missing for compaction reclaim",
            ));
        };
        let _ = sent_txn;
        let mut grouped: HashMap<String, Vec<u32>> = HashMap::new();
        for entry in work.entries.iter() {
            grouped
                .entry(entry.source.segment_id().to_string())
                .or_default()
                .push(entry.ordinal as u32);
        }
        for (segment_id, ordinals) in grouped {
            let reclaimed = handle
                .complete_slices_and_reclaim(&segment_id, &ordinals)
                .await
                .map_err(|err| io::Error::other(err.to_string()))?;
            if reclaimed {
                Buffers::segment_cache_remove(&segment_id);
            }
        }
        handle
            .delete_compaction(&work.txn.id)
            .await
            .map_err(|err| io::Error::other(err.to_string()))?;
        Ok(())
    }

    async fn compact_copy_work(
        config: &Config,
        work: CompactionWork,
        shared_output: Arc<Box<dyn DataSink + Send + Sync>>,
        budget: Arc<FlushExecutionBudget>,
    ) -> io::Result<bool> {
        struct WorkGuard<'a>(&'a CompactionWork);
        impl Drop for WorkGuard<'_> {
            fn drop(&mut self) {
                Buffers::release_work_in_flight(self.0);
                crate::metrics::counters::dec_wal_compactions_in_flight();
            }
        }
        crate::metrics::counters::inc_wal_compactions_in_flight();
        crate::metrics::counters::add_wal_compaction_started(work.entries.len() as u64);
        crate::metrics::counters::add_wal_compaction_transaction_started(1);
        let profile = crate::metrics::copy_profile::enabled();
        let compact_started = Instant::now();
        let _guard = WorkGuard(&work);
        let _s3_body_pin = Self::pin_work_s3_segments(&work);
        let pipeline_type = config.pipeline_type().map_err(io::Error::other)?;
        let source = config
            .get_pipeline_input_plugin_config()
            .ok()
            .map(|plugin| plugin.input_format());
        let format = config
            .get_pipeline_output_plugin_config()
            .map_err(io::Error::other)?
            .resolved_output_format(pipeline_type, source)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("type: copy requires an output format"))?;
        let wal_parts = work.entries.len() as u64;
        let jsonl = matches!(format, crate::serdes::output_format::OutputFormat::Jsonl);
        let (body, rows, decode_ns, encode_ns) = {
            use futures::StreamExt;
            let _decode_permit = budget.acquire_decode().await?;
            let decode_started = profile.then(Instant::now);
            let mut records = Vec::new();
            let mut identity_plain = Vec::new();
            let mut identity_rows = 0u64;
            let mut parts = std::pin::pin!(Self::read_entries_ordered(
                config,
                work.entries.clone(),
                Self::read_entry_copy,
            ));
            while let Some(part) = parts.next().await {
                match part?.1 {
                    crate::buffer::segment_file::CopyPartDecode::IdentityNdjson { plain, rows } => {
                        if !records.is_empty() {
                            records.extend(
                                crate::buffer::segment_file::records_from_identity_ndjson(&plain),
                            );
                        } else {
                            identity_plain.extend_from_slice(&plain);
                            identity_rows = identity_rows.saturating_add(rows);
                        }
                    }
                    crate::buffer::segment_file::CopyPartDecode::Records(part_records) => {
                        if !identity_plain.is_empty() {
                            records.extend(
                                crate::buffer::segment_file::records_from_identity_ndjson(
                                    &identity_plain,
                                ),
                            );
                            identity_plain.clear();
                            identity_rows = 0;
                        }
                        records.extend(part_records);
                    }
                }
            }
            let decode_ns = decode_started
                .map(|started| started.elapsed().as_nanos() as u64)
                .unwrap_or(0);
            crate::metrics::copy_profile::add_compact_decode_ns(decode_ns);
            let encode_started = profile.then(Instant::now);
            let (body, rows) = if jsonl && records.is_empty() {
                let rows = identity_rows;
                let body = tokio::task::spawn_blocking(move || {
                    crate::serdes::copy::encode_copy(
                        format,
                        &[crate::serdes::copy::CopyWalRecord {
                            value: serde_json::Value::Null,
                            identity: Some(identity_plain),
                        }],
                    )
                    .map_err(|err| io::Error::other(err.to_string()))
                })
                .await
                .map_err(|err| io::Error::other(err.to_string()))??;
                (body, rows)
            } else {
                if !identity_plain.is_empty() {
                    records.extend(crate::buffer::segment_file::records_from_identity_ndjson(
                        &identity_plain,
                    ));
                }
                let rows = records.len() as u64;
                let body = tokio::task::spawn_blocking(move || {
                    crate::serdes::copy::encode_copy(format, &records)
                        .map_err(|err| io::Error::other(err.to_string()))
                })
                .await
                .map_err(|err| io::Error::other(err.to_string()))??;
                (body, rows)
            };
            let encode_ns = encode_started
                .map(|started| started.elapsed().as_nanos() as u64)
                .unwrap_or(0);
            crate::metrics::copy_profile::add_compact_encode_ns(encode_ns);
            (body, rows, decode_ns, encode_ns)
        };
        let body_len = body.len();
        let source_contract =
            crate::plugins::source_contract::namespace_source_contract(&work.txn.namespace);
        let sync_phase = derive_compaction_sync_phase(&work.pipeline, None)?;
        let sink_ctx = crate::plugins::SinkWriteContext {
            filename: work.txn.target_filename.clone(),
            compaction_id: work.txn.id.clone(),
            idempotency_key: work.txn.id.clone(),
            wal_refs: work
                .txn
                .refs
                .iter()
                .map(WalPartRef::to_runtime_ref)
                .collect(),
            write_semantics: work.txn.semantics,
            schema_fingerprint: work.txn.schema_fingerprint.clone(),
            cdc_ctx: None,
            source_contract: source_contract.as_ref(),
            sync_phase,
        };
        let sent_txn = work.txn.clone().mark_sent();
        Self::persist_compaction_row(config, &sent_txn).await?;
        let _sink_permit = budget.acquire_sink().await?;
        let timeout = Self::grouped_compaction_timeout();
        let put_started = profile.then(Instant::now);
        match tokio::time::timeout(timeout, shared_output.sync_bytes(body, rows, sink_ctx)).await {
            Ok(result) => {
                result?;
            }
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "copy Identity PUT timed out wal_parts={} timeout_secs={}",
                        work.entries.len(),
                        timeout.as_secs(),
                    ),
                ));
            }
        }
        let put_ns = put_started
            .map(|started| started.elapsed().as_nanos() as u64)
            .unwrap_or(0);
        crate::metrics::copy_profile::add_compact_put_ns(put_ns);
        crate::metrics::copy_profile::record_compact_object(rows, wal_parts, body_len as u64);
        Self::persist_compaction_row(config, &sent_txn.clone().mark_acked()).await?;
        Self::tombstone_grouped_work(config, &work)?;
        Self::commit_durable_compaction_reclaim(&work, &sent_txn).await?;
        Self::remove_compaction_row(config, &work.txn.id)?;
        COMPACT_FAILURES.remove(&format!("{}:{}", work.txn.sink_ref, work.txn.id));
        crate::metrics::counters::add_wal_compaction_completed(work.entries.len() as u64);
        crate::metrics::counters::add_wal_compaction_transaction_completed(1);
        let mut wal_compact = serde_json::json!({
            "elapsed_ms": compact_started.elapsed().as_millis() as u64,
            "rows": rows,
            "wal_parts": work.entries.len(),
            "bytes": body_len,
        });
        if profile {
            wal_compact["decode_ms"] = serde_json::json!(decode_ns / 1_000_000);
            wal_compact["encode_ms"] = serde_json::json!(encode_ns / 1_000_000);
            wal_compact["put_ms"] = serde_json::json!(put_ns / 1_000_000);
        }
        crate::helpers::perf::emit("wal_compact", wal_compact);
        Ok(true)
    }

    fn read_entry_copy(
        config: &Config,
        entry: &CompactionEntry,
        s3_resolved: Option<Arc<Vec<u8>>>,
    ) -> io::Result<crate::buffer::segment_file::CopyPartDecode> {
        if !crate::buffer::segment_file::is_copy_codec(entry.idx.codec) {
            return Err(io::Error::other("expected copy WAL PART"));
        }
        let bytes = match (&s3_resolved, &entry.source) {
            (Some(data), SegmentSource::S3 { .. }) => {
                let start = entry.idx.start as usize;
                let end = start.saturating_add(entry.idx.len as usize).min(data.len());
                data[start..end].to_vec()
            }
            (None, SegmentSource::Disk(seg_path) | SegmentSource::Wal { path: seg_path, .. }) => {
                let mut file = DirectIoFile::open(seg_path)?;
                file.seek(io::SeekFrom::Start(entry.idx.start))?;
                let mut buf = vec![0u8; entry.idx.len as usize];
                file.read_exact(&mut buf).or_else(|err| {
                    Self::maybe_quarantine_disk_read_error(config, entry, seg_path, &err)?;
                    Err(err)
                })?;
                buf
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "copy compaction source/body mismatch",
                ))
            }
        };
        crate::buffer::segment_file::decode_copy_part_payload(entry.idx.codec, &bytes)
    }

    fn grouped_work_payload_missing(work: &CompactionWork) -> bool {
        work.entries
            .iter()
            .any(|entry| entry.source.disk_payload_missing())
    }

    fn is_missing_payload_error(err: &io::Error) -> bool {
        err.kind() == io::ErrorKind::NotFound
    }

    async fn grouped_reader_has_rows(
        reader: &mut crate::plugins::GroupedBatchReader,
    ) -> io::Result<bool> {
        loop {
            match reader.next_chunk().await? {
                None => return Ok(false),
                Some(chunk) if chunk.rows == 0 => continue,
                Some(chunk) => {
                    reader.push_front_chunk(chunk);
                    return Ok(true);
                }
            }
        }
    }

    async fn finish_grouped_without_sink(
        config: &Config,
        work: &CompactionWork,
        progress: GroupedCompactionTracker,
    ) -> io::Result<bool> {
        progress.set_rows(0);
        Self::persist_compaction_row(config, &work.txn.clone().mark_acked()).await?;
        Self::tombstone_grouped_work(config, work)?;
        Self::commit_durable_compaction_reclaim(work, &work.txn).await?;
        COMPACT_FAILURES.remove(&format!("{}:{}", work.txn.sink_ref, work.txn.id));
        crate::metrics::counters::add_wal_compaction_completed(work.entries.len() as u64);
        crate::metrics::counters::add_wal_compaction_transaction_completed(1);
        crate::metrics::counters::add_wal_compaction_refs_tombstoned(work.entries.len() as u64);
        Self::remove_compaction_row(config, &work.txn.id)?;
        progress.finish();
        info!(
            "Compactor: grouped compaction complete with no rows namespace={} wal_parts={} compaction_id={}",
            work.txn.namespace,
            work.entries.len(),
            work.txn.id,
        );
        Ok(true)
    }

    async fn compact_grouped_work(
        config: &Config,
        work: CompactionWork,
        shared_output: Arc<Box<dyn DataSink + Send + Sync>>,
        budget: Arc<FlushExecutionBudget>,
    ) -> io::Result<bool> {
        if work.entries.is_empty() || !Self::mark_work_in_flight(&work) {
            return Ok(false);
        }
        let Some(_conflict_guard) =
            crate::buffer::sink_conflict::try_acquire_sink_conflict(&work.txn)
        else {
            Self::release_work_in_flight(&work);
            return Ok(false);
        };
        let is_copy =
            |entry: &CompactionEntry| crate::buffer::segment_file::is_copy_codec(entry.idx.codec);
        if work.entries.iter().any(is_copy) {
            if !work.entries.iter().all(is_copy) {
                Self::release_work_in_flight(&work);
                return Err(io::Error::other(
                    "compaction group mixed copy and Arrow WAL parts",
                ));
            }
            let result = Self::compact_copy_work(config, work, shared_output, budget).await;
            return result;
        }
        let timeout = Self::grouped_compaction_timeout();
        let job_started = std::time::Instant::now();
        let progress = GroupedCompactionTracker::begin(
            work.txn.id.clone(),
            work.txn.namespace.clone(),
            work.txn.sink_ref.clone(),
            work.entries.len(),
            timeout,
            work.txn.attempts,
        );
        info!(
            "Compactor: grouped compaction started namespace={} wal_parts={} sink_ref={} compaction_id={} timeout_secs={} manifest_state={:?} attempts={}",
            work.txn.namespace,
            work.entries.len(),
            work.txn.sink_ref,
            work.txn.id,
            timeout.as_secs(),
            work.txn.state,
            work.txn.attempts,
        );
        struct WorkGuard<'a>(&'a CompactionWork);
        impl<'a> Drop for WorkGuard<'a> {
            fn drop(&mut self) {
                Buffers::release_work_in_flight(self.0);
                crate::metrics::counters::dec_wal_compactions_in_flight();
            }
        }
        crate::metrics::counters::add_wal_compaction_started(work.entries.len() as u64);
        crate::metrics::counters::add_wal_compaction_transaction_started(1);
        crate::metrics::counters::inc_wal_compactions_in_flight();
        let _guard = WorkGuard(&work);
        let _s3_body_pin = Self::pin_work_s3_segments(&work);

        if Self::grouped_work_payload_missing(&work) {
            warn!(
                "Compactor: grouped compaction skipped missing payload namespace={} sink_ref={} compaction_id={}; catalog row kept",
                work.txn.namespace,
                work.txn.sink_ref,
                work.txn.id,
            );
            return Ok(false);
        }

        Self::persist_compaction_row(config, &work.txn).await?;
        let _decode_permit = budget.acquire_decode().await?;
        let stream_started = std::time::Instant::now();
        let (batch_stream, cdc_ctx, rows, row_counter, rows_known_at_build) =
            match Self::build_grouped_stream(&config, &work).await {
                Ok(stream) => stream,
                Err(err) if Self::is_missing_payload_error(&err) => {
                    warn!(
                        "Compactor: grouped stream build skipped missing payload sink_ref={} namespace={} compaction_id={}; catalog row kept err={}",
                        work.txn.sink_ref,
                        work.txn.namespace,
                        work.txn.id,
                        err
                    );
                    return Ok(false);
                }
                Err(err) => {
                    let err_str = err.to_string();
                    Self::quarantine_truncated_entries(
                        config,
                        &work.entries,
                        "grouped_read",
                        &err_str,
                    );
                    let failure_key = format!("{}:{}", work.txn.sink_ref, work.txn.id);
                    let attempts = {
                        let mut entry = COMPACT_FAILURES.entry(failure_key.clone()).or_insert(0);
                        *entry += 1;
                        *entry
                    };
                    error!(
                    "Compactor: grouped stream build failed sink_ref={} namespace={} compaction_id={} attempt={} wal_parts={} elapsed={}s err={}",
                    work.txn.sink_ref,
                    work.txn.namespace,
                    work.txn.id,
                    attempts,
                    work.entries.len(),
                    stream_started.elapsed().as_secs(),
                    err_str
                );
                    crate::metrics::counters::add_wal_compaction_transaction_failed(1);
                    return Err(err);
                }
            };
        progress.set_rows(rows);
        progress.set_phase(GroupedCompactionPhase::UploadingToSink);
        let rows_start_label = if rows_known_at_build {
            rows.to_string()
        } else {
            "pending".to_string()
        };
        info!(
            "Compactor: grouped compaction building_wal_stream complete namespace={} wal_parts={} rows={} elapsed={}s compaction_id={}",
            work.txn.namespace,
            work.entries.len(),
            rows_start_label,
            stream_started.elapsed().as_secs(),
            work.txn.id,
        );
        let source_contract =
            crate::plugins::source_contract::namespace_source_contract(&work.txn.namespace);
        let sync_phase = derive_compaction_sync_phase(&work.pipeline, cdc_ctx.as_ref())?;
        let sink_ctx = crate::plugins::SinkWriteContext {
            filename: work.txn.target_filename.clone(),
            compaction_id: work.txn.id.clone(),
            idempotency_key: work.txn.id.clone(),
            wal_refs: work
                .txn
                .refs
                .iter()
                .map(WalPartRef::to_runtime_ref)
                .collect(),
            write_semantics: work.txn.semantics,
            schema_fingerprint: work.txn.schema_fingerprint.clone(),
            cdc_ctx: cdc_ctx.as_ref(),
            source_contract: source_contract.as_ref(),
            sync_phase,
        };
        let grouped_ctx = crate::plugins::GroupedSinkWriteContext::try_from(sink_ctx)
            .map_err(|err| io::Error::new(io::ErrorKind::Unsupported, err))?
            .with_live_wal_segments(crate::buffer::wal_store::live_wal_segments(config).await);
        if work.entries.len() >= 100
            && (grouped_ctx.grouping_key.partition.is_empty()
                || grouped_ctx.grouping_key.time.is_none())
        {
            warn!(
                "Compactor: high-volume grouped write has empty partition/time grouping namespace={} sink_ref={} compaction_id={} wal_parts={} partition_empty={} time_empty={}",
                grouped_ctx.grouping_key.namespace,
                grouped_ctx.grouping_key.sink_ref,
                grouped_ctx.compaction_id,
                work.entries.len(),
                grouped_ctx.grouping_key.partition.is_empty(),
                grouped_ctx.grouping_key.time.is_none()
            );
        }
        let mut grouped_reader = crate::plugins::GroupedBatchReader::new(
            batch_stream,
            grouped_ctx.grouping_key.clone(),
            crate::plugins::GroupedBatchReaderConfig::default(),
        );
        let has_rows = if rows_known_at_build {
            rows > 0
        } else {
            Self::grouped_reader_has_rows(&mut grouped_reader).await?
        };
        if !has_rows {
            if Self::grouped_work_payload_missing(&work) {
                warn!(
                    "Compactor: grouped compaction produced no rows with missing payload namespace={} sink_ref={} compaction_id={}; catalog row kept",
                    work.txn.namespace,
                    work.txn.sink_ref,
                    work.txn.id,
                );
                return Ok(false);
            }
            info!(
                "Compactor: grouped compaction has no rows to publish namespace={} sink_ref={} compaction_id={}",
                work.txn.namespace,
                work.txn.sink_ref,
                work.txn.id,
            );
            return Self::finish_grouped_without_sink(config, &work, progress).await;
        }
        let _commit_lane =
            crate::buffer::sink_conflict::acquire_exact_once_commit_lane(&work.txn).await;
        let sink_permit = budget.acquire_sink().await?;
        let sent_txn = work.txn.clone().mark_sent();
        Self::persist_compaction_row(config, &sent_txn).await?;
        if let Some(handle) = crate::buffer::wal_store::ingest_wal_handle() {
            crate::failpoint::hit_async(
                crate::failpoint::FailpointName::HoldBeforeCompactionSink,
                handle.paths().root.clone(),
            )
            .await
            .map_err(|err| io::Error::other(err.to_string()))?;
            crate::failpoint::hit(
                crate::failpoint::FailpointName::BeforeCompactionSink,
                &handle.paths().root,
            )
            .map_err(|err| io::Error::other(err.to_string()))?;
        }
        info!(
            "Compactor: grouped compaction uploading_to_sink started namespace={} rows={} sink_ref={} compaction_id={} target={}",
            work.txn.namespace,
            rows_start_label,
            work.txn.sink_ref,
            work.txn.id,
            work.txn.target_filename,
        );
        let upload_started = std::time::Instant::now();
        let sink_result = match tokio::time::timeout(
            timeout,
            shared_output.sync_grouped(grouped_reader, grouped_ctx),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "grouped sink write timed out wal_parts={} timeout_secs={} active_grouped=[{}]",
                    work.entries.len(),
                    timeout.as_secs(),
                    format_in_flight_grouped_compactions(),
                ),
            )),
        };
        drop(sink_permit);
        metrics_hot::record_sink_apply(upload_started.elapsed());
        if let Some(handle) = crate::buffer::wal_store::ingest_wal_handle() {
            crate::failpoint::hit(
                crate::failpoint::FailpointName::AfterCompactionSink,
                &handle.paths().root,
            )
            .map_err(|err| io::Error::other(err.to_string()))?;
        }
        if let Err(err) = sink_result {
            let err_str = err.to_string();
            Self::quarantine_truncated_entries(config, &work.entries, "grouped_sync", &err_str);
            let failure_key = format!("{}:{}", work.txn.sink_ref, work.txn.id);
            let attempts = {
                let mut entry = COMPACT_FAILURES.entry(failure_key.clone()).or_insert(0);
                *entry += 1;
                *entry
            };
            let final_rows = row_counter.load(AtomicOrdering::Relaxed);
            error!(
                "Compactor: grouped compact failed sink_ref={} namespace={} compaction_id={} attempt={} rows={} upload_elapsed={}s job_elapsed={}s err={}",
                work.txn.sink_ref,
                work.txn.namespace,
                work.txn.id,
                attempts,
                final_rows,
                upload_started.elapsed().as_secs(),
                job_started.elapsed().as_secs(),
                err_str
            );
            crate::metrics::counters::add_wal_compaction_transaction_failed(1);
            return Err(err);
        }
        #[cfg(test)]
        observe_grouped_compaction_test_event(GroupedCompactionTestEvent::SinkSucceeded);
        let final_rows = row_counter.load(AtomicOrdering::Relaxed);
        progress.set_rows(final_rows);
        Self::persist_compaction_row(config, &sent_txn.clone().mark_acked()).await?;
        #[cfg(test)]
        observe_grouped_compaction_test_event(GroupedCompactionTestEvent::ManifestAcked);
        Self::tombstone_grouped_work(config, &work)?;
        Self::commit_durable_compaction_reclaim(&work, &sent_txn).await?;
        #[cfg(test)]
        observe_grouped_compaction_test_event(GroupedCompactionTestEvent::SlicesTombstoned);
        COMPACT_FAILURES.remove(&format!("{}:{}", work.txn.sink_ref, work.txn.id));
        crate::metrics::counters::add_wal_compaction_completed(work.entries.len() as u64);
        crate::metrics::counters::add_wal_compaction_transaction_completed(1);
        let mut boundaries = std::collections::BTreeSet::new();
        if let Some(ctx) = cdc_ctx.as_ref() {
            for row in &ctx.part_meta.rows {
                boundaries.insert(skippr_cdc::range_boundary(
                    row.source_transaction_id.as_deref(),
                    row.ingest_batch_id(),
                ));
            }
        }
        if boundaries.is_empty() {
            boundaries.insert(skippr_cdc::RangeBoundary::Ingest(
                work.entries
                    .first()
                    .map(|entry| entry.idx.start)
                    .unwrap_or(0),
            ));
        }
        crate::sqlrt::publish_catalog::publish(boundaries.into_iter().collect());
        info!(
            "Compactor: grouped compaction complete namespace={} wal_parts={} rows={} upload_elapsed={}s job_elapsed={}s compaction_id={} target={}",
            work.txn.namespace,
            work.entries.len(),
            final_rows,
            upload_started.elapsed().as_secs(),
            job_started.elapsed().as_secs(),
            work.txn.id,
            work.txn.target_filename
        );
        crate::helpers::perf::emit(
            "wal_compact",
            serde_json::json!({
                "elapsed_ms": job_started.elapsed().as_millis() as u64,
                "rows": final_rows,
                "wal_parts": work.entries.len(),
                "bytes": work
                    .entries
                    .iter()
                    .fold(0u64, |sum, entry| sum.saturating_add(entry.idx.bytes))
            }),
        );
        crate::metrics::counters::add_wal_compaction_refs_tombstoned(work.entries.len() as u64);
        Self::remove_compaction_row(config, &work.txn.id)?;
        progress.finish();
        Ok(true)
    }
}

fn append_wal_debug_trace(config: &Config, message: &str) {
    if !(Config::debug_enabled() || Config::log_wal_enabled()) {
        return;
    }
    let path = PathBuf::from(format!("{}/wal-debug-trace.log", config.get_data_dir()));
    let timestamp_ms = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{} {}", timestamp_ms, message);
        let _ = file.flush();
    }
}

fn offset_sample<'a, I>(offsets: I, limit: usize) -> Vec<String>
where
    I: IntoIterator<Item = (&'a OffsetKey, &'a u64)>,
{
    offsets
        .into_iter()
        .take(limit)
        .map(|(offset, position)| format!("{}:{}@{}", offset.namespace, offset.partition, position))
        .collect()
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WalSweepResult {
    pub segments_deleted: usize,
    pub bytes_reclaimed: u64,
    pub errors: usize,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WalReconcileResult {
    pub committed_segments: usize,
    pub indexed_refs: usize,
    pub schedulable_refs: usize,
    pub unreadable_segments: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WalPressureSnapshot {
    pub pipeline: String,
    pub committed_segments: usize,
    pub indexed_refs: usize,
    pub schedulable_refs: usize,
    pub sink_work_in_flight: usize,
    pub wal_compactions_in_flight: usize,
    pub segments_deleted_cumulative: u64,
    pub bytes_reclaimed_cumulative: u64,
    pub last_progress_age_secs: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WalPauseProgress {
    pub pipeline: String,
    pub committed_segments: usize,
    pub indexed_refs: usize,
    pub schedulable_refs: usize,
    pub segs_remaining: usize,
    pub reclaimable_partitions: usize,
    pub sink_work_in_flight: usize,
    pub wal_compactions_in_flight: usize,
    pub segments_deleted_cumulative: u64,
    pub bytes_reclaimed_cumulative: u64,
    pub last_progress_age_secs: Option<u64>,
    pub wal_compactions_completed: u64,
    pub wal_txn_completed: u64,
    pub wal_refs_tombstoned: u64,
}

fn wal_index_progress_every() -> usize {
    Config::getenv("WAL_INDEX_PROGRESS_EVERY", "500")
        .parse::<usize>()
        .ok()
        .filter(|value| *value > 0)
        .unwrap_or(500)
}

#[derive(Debug, Clone, Serialize)]
struct WalIndexMetric {
    namespace: String,
    partitions: u64,
    files: u64,
    bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct WalIndexMetrics {
    metrics: Vec<WalIndexMetric>,
}

impl WalIndexMetrics {
    pub fn new() -> Self {
        WalIndexMetrics {
            metrics: Vec::new(),
        }
    }
}

#[cfg(test)]
mod wal_index_progress_tests {
    use super::wal_index_progress_every;
    use crate::helpers::configuration::Config;
    use serial_test::serial;

    #[test]
    #[serial]
    fn wal_index_progress_every_defaults_to_500() {
        let old = std::env::var("WAL_INDEX_PROGRESS_EVERY").ok();
        std::env::remove_var("WAL_INDEX_PROGRESS_EVERY");
        Config::set_evncache("WAL_INDEX_PROGRESS_EVERY", "");
        assert_eq!(wal_index_progress_every(), 500);
        if let Some(value) = old {
            Config::setenv("WAL_INDEX_PROGRESS_EVERY", &value);
        } else {
            std::env::remove_var("WAL_INDEX_PROGRESS_EVERY");
            Config::set_evncache("WAL_INDEX_PROGRESS_EVERY", "");
        }
    }

    #[test]
    #[serial]
    fn wal_index_progress_every_honors_env_override() {
        let old = std::env::var("WAL_INDEX_PROGRESS_EVERY").ok();
        Config::setenv("WAL_INDEX_PROGRESS_EVERY", "1000");
        assert_eq!(wal_index_progress_every(), 1000);
        if let Some(value) = old {
            Config::setenv("WAL_INDEX_PROGRESS_EVERY", &value);
        } else {
            std::env::remove_var("WAL_INDEX_PROGRESS_EVERY");
            Config::set_evncache("WAL_INDEX_PROGRESS_EVERY", "");
        }
    }
}

#[cfg(test)]
mod tests_wal_commit {
    use super::*;
    use crate::buffer::compaction_transaction::CompactionTransactionState;
    use crate::buffer::segment_file::SegmentFile;
    use crate::helpers::configuration::Config;
    use crate::plugins::SinkWriteOutcome;
    use arrow::array::Int32Array;
    use arrow::record_batch::RecordBatch;
    use arrow_schema::{DataType, Field, Schema};
    use async_trait::async_trait;
    use serial_test::serial;
    use std::collections::HashMap as StdHashMap;
    use std::fs;
    use std::sync::Arc;
    use std::sync::{Mutex, MutexGuard, OnceLock};
    use zerocopy::LayoutVerified;

    fn temp_dir() -> PathBuf {
        let base = std::env::temp_dir().join(format!("skippr_test_{}", rand::random::<u64>()));
        let _ = fs::create_dir_all(&base);
        base
    }

    fn make_batch() -> RecordBatch {
        let schema = Schema::new(vec![Field::new("v", DataType::Int32, false)]);
        let arr = Int32Array::from(vec![1, 2, 3]);
        RecordBatch::try_new(Arc::new(schema), vec![Arc::new(arr)]).unwrap()
    }

    fn make_empty_batch() -> RecordBatch {
        let schema = Schema::new(vec![Field::new("v", DataType::Int32, false)]);
        RecordBatch::new_empty(Arc::new(schema))
    }

    static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    fn env_lock() -> MutexGuard<'static, ()> {
        ENV_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    struct IngestStoreGuard {
        key: skippr_lease::PipelineKey,
    }
    impl Drop for IngestStoreGuard {
        fn drop(&mut self) {
            crate::buffer::wal_handle::remove_wal_handle(&self.key);
        }
    }

    fn install_test_ingest_store(config: &Config, offsets: Arc<Offsets>) -> IngestStoreGuard {
        use crate::buffer::wal_handle::{
            install_wal_handle, memory_catalog_for_test, PipelineWalHandle,
        };
        use crate::helpers::offset_store::OffsetStore;
        use skippr_lease::{PipelineKey, PipelinePaths};

        let key = PipelineKey::new("t", "w", "wal-commit").unwrap();
        let root = PathBuf::from(config.get_data_dir());
        let paths = PipelinePaths::disk(&root);
        let fence = skippr_wal_catalog::CatalogFence::local();
        let catalog = memory_catalog_for_test(fence);
        let store: Arc<dyn OffsetStore> =
            offsets.bytes_store().cloned().expect("test offset store");
        let handle = PipelineWalHandle::new(key.clone(), paths, catalog, store, fence);
        install_wal_handle(handle);
        if let Some(dir) = crate::buffer::wal_store::ingest_segment_dir(&Config::new()) {
            let _ = fs::create_dir_all(dir);
        }
        IngestStoreGuard { key }
    }

    struct EnvGuard {
        old_data_dir: Option<String>,
        _lock: MutexGuard<'static, ()>,
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            if let Some(ref v) = self.old_data_dir {
                Config::setenv("DATA_DIR", v);
            } else {
                std::env::remove_var("DATA_DIR");
                // Clear the cache entry too; get_envcache("DATA_DIR") == "" causes
                // get_pipeline_data_dir() to fall back to the default, which is what
                // subsequent tests expect when DATA_DIR was never set before this test ran.
                Config::set_evncache("DATA_DIR", "");
            }
        }
    }

    fn setup_data_dir() -> (PathBuf, EnvGuard) {
        // NOTE: Config/Data-dir is env-backed and process-global; tests run in parallel by default.
        // Hold a global lock so concurrent tests don't stomp each other's DATA_DIR and end up opening
        // the same sled DB concurrently (sled forbids that and returns AlreadyOpenError).
        let lock = env_lock();
        let td = temp_dir();
        let old_data_dir = std::env::var("DATA_DIR").ok();
        Config::setenv("DATA_DIR", td.to_str().unwrap());
        let seg_dir = td.join("segment_buffer/segs");
        let _ = fs::create_dir_all(&seg_dir);
        // ensure clean
        if let Ok(rd) = fs::read_dir(&seg_dir) {
            for e in rd.flatten() {
                let _ = fs::remove_file(e.path());
            }
        }
        (
            seg_dir,
            EnvGuard {
                old_data_dir,
                _lock: lock,
            },
        )
    }

    fn reset_in_memory_segments() {
        {
            let mut live = SEGMENT_LIVE.lock().unwrap();
            *live = GlobalSegment::new();
        }
        SEGMENT_CACHE.clear();
        compaction_index().clear_all();
        metrics_hot::set_compaction_planner_ready_work_count(0);
        s3_wal_body_cache::clear_for_tests();
        HYDRATE_TEST_DELAY_MS.store(0, AtomicOrdering::SeqCst);
        HYDRATE_BEGIN_COUNT.store(0, AtomicOrdering::SeqCst);
        HYDRATE_COMPLETE_COUNT.store(0, AtomicOrdering::SeqCst);
        HYDRATE_IN_FLIGHT.store(0, AtomicOrdering::SeqCst);
        HYDRATE_MAX_IN_FLIGHT.store(0, AtomicOrdering::SeqCst);
    }

    fn test_part(
        namespace: &str,
        time: i64,
        schema_fingerprint: &str,
        start: u64,
    ) -> SegmentPartitionIndexEntry {
        SegmentPartitionIndexEntry {
            key: PartitionKey {
                sink_ref: "data_sinks.ds_datalake".to_string(),
                namespace: namespace.to_string(),
                partition: "".to_string(),
                time: Some(time),
                schema_fingerprint: schema_fingerprint.to_string(),
            },
            bytes: 1024,
            updated_at_secs: 0,
            slice_ordinal: 0,
            part_meta_start: 0,
            part_meta_len: 0,
            part_meta_summary: SegmentPartMetaSummary::Append,
            codec: crate::buffer::segment_file::PART_CODEC_ARROW,
            start,
            len: 1024,
        }
    }

    fn test_meta(index: Vec<SegmentPartitionIndexEntry>) -> SegmentFileMetadata {
        SegmentFileMetadata {
            created_at_secs: 0,
            total_bytes: index.iter().map(|idx| idx.bytes).sum(),
            num_partitions: index.len() as u32,
            offsets: StdHashMap::new(),
            index,
            body_sha256: [0u8; 32],
        }
    }

    struct SyntheticDiskBacklog {
        segment_path: PathBuf,
        meta: SegmentFileMetadata,
        entries: Vec<CompactionEntry>,
    }

    impl SyntheticDiskBacklog {
        fn entry_for_sink(&self, sink_ref: &str) -> CompactionEntry {
            self.entries
                .iter()
                .find(|entry| entry.idx.key.sink_ref == sink_ref)
                .cloned()
                .unwrap_or_else(|| panic!("missing synthetic WAL slice for {sink_ref}"))
        }

        fn work_for_sink(&self, sink_ref: &str) -> CompactionWork {
            let entries = vec![self.entry_for_sink(sink_ref)];
            let first = &entries[0];
            let txn = CompactionTransaction::new(
                first.idx.key.sink_ref.clone(),
                first.idx.key.namespace.clone(),
                first.idx.key.schema_fingerprint.clone(),
                crate::plugins::source_contract::WritePolicy::Append,
                SinkWriteSemantics::ExactOnce,
                entries.iter().map(|entry| entry.wal_ref.clone()).collect(),
                format!("synthetic-{}.parquet", first.wal_ref.segment_id),
            );
            CompactionWork {
                pipeline: skippr_lease::PipelineKey::new("t", "w", "synthetic").unwrap(),
                txn,
                entries,
            }
        }
    }

    fn synthetic_disk_backlog(
        base: &Path,
        segment_id: &str,
        sink_refs: &[&str],
    ) -> SyntheticDiskBacklog {
        synthetic_disk_backlog_with_batch(
            base,
            segment_id,
            sink_refs,
            "synthetic_backlog",
            make_batch(),
        )
    }

    fn synthetic_empty_disk_backlog(
        base: &Path,
        segment_id: &str,
        sink_refs: &[&str],
    ) -> SyntheticDiskBacklog {
        synthetic_disk_backlog_with_batch(
            base,
            segment_id,
            sink_refs,
            "synthetic_backlog",
            make_empty_batch(),
        )
    }

    fn synthetic_disk_backlog_with_batch(
        base: &Path,
        segment_id: &str,
        sink_refs: &[&str],
        namespace: &str,
        batch: RecordBatch,
    ) -> SyntheticDiskBacklog {
        let segf = SegmentFile::new(base, segment_id).unwrap();
        let mut batches = StdHashMap::new();
        let mut parts_meta = StdHashMap::new();
        for (index, sink_ref) in sink_refs.iter().enumerate() {
            let key = PartitionKey {
                sink_ref: (*sink_ref).to_string(),
                namespace: namespace.to_string(),
                partition: format!("slice-{index}"),
                time: Some(1_700_000_000),
                schema_fingerprint: "schema-v1".to_string(),
            };
            batches.insert(key.clone(), WalPayload::Arrow(vec![batch.clone()]));
            parts_meta.insert(key, (0, SystemTime::UNIX_EPOCH));
        }
        let offsets = StdHashMap::new();
        let part_meta_blobs = StdHashMap::new();
        let (meta, _rows, sha) = segf
            .write_snapshot(
                &offsets,
                &batches,
                &parts_meta,
                &part_meta_blobs,
                std::time::SystemTime::UNIX_EPOCH,
            )
            .unwrap();
        let _ = sha;

        let source = SegmentSource::Disk(segf.path.clone());
        let shared_meta = Arc::new(meta.clone());
        let entries = meta
            .index
            .iter()
            .cloned()
            .enumerate()
            .map(|(ordinal, idx)| {
                let wal_ref = WalPartRef {
                    segment_id: segment_id.to_string(),
                    source: SegmentSourceDescriptor::Disk {
                        path: segf.path.clone(),
                    },
                    start: idx.start,
                    len: idx.len,
                    key: idx.key.clone(),
                    cdc_meta_hash: None,
                    ordinal: idx.slice_ordinal,
                };
                CompactionEntry {
                    source: source.clone(),
                    meta: shared_meta.clone(),
                    ordinal,
                    idx,
                    wal_ref,
                    seq: 1,
                }
            })
            .collect();

        SyntheticDiskBacklog {
            segment_path: segf.path,
            meta,
            entries,
        }
    }

    enum SyntheticGroupedBehavior {
        Apply,
        Fail(&'static str),
        ApplyAfter(TokioDuration),
        Hang,
    }

    struct SyntheticGroupedSink {
        behavior: SyntheticGroupedBehavior,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl SyntheticGroupedSink {
        fn new(behavior: SyntheticGroupedBehavior) -> Self {
            Self {
                behavior,
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }
    }

    #[async_trait]
    impl DataSink for SyntheticGroupedSink {
        async fn sync(
            &self,
            _stream: SendableRecordBatchStream,
            _filename: String,
            _cdc_ctx: Option<&crate::plugins::cdc::SyncContext>,
        ) -> io::Result<()> {
            Ok(())
        }

        async fn sync_grouped(
            &self,
            mut reader: crate::plugins::GroupedBatchReader,
            _ctx: crate::plugins::GroupedSinkWriteContext<'_>,
        ) -> io::Result<SinkWriteOutcome> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            while reader.next_chunk().await?.is_some() {}
            match self.behavior {
                SyntheticGroupedBehavior::Apply => Ok(SinkWriteOutcome::Applied),
                SyntheticGroupedBehavior::Fail(message) => Err(io::Error::other(message)),
                SyntheticGroupedBehavior::ApplyAfter(delay) => {
                    tokio::time::sleep(delay).await;
                    Ok(SinkWriteOutcome::Applied)
                }
                SyntheticGroupedBehavior::Hang => std::future::pending().await,
            }
        }

        fn capability(&self) -> &'static crate::plugins::cdc::SinkCapability {
            &crate::plugins::cdc::sink_capabilities::SKIPPRLAKE
        }
    }

    #[test]
    fn grouped_compaction_key_ignores_unrelated_segment_contents() {
        let target_a = test_part("truck_status_idle", 1669334400, "schema-a", 0);
        let target_b = test_part("truck_status_idle", 1669334400, "schema-a", 4096);
        let meta_a = test_meta(vec![
            target_a.clone(),
            test_part("truck_rotation", 1669334400, "schema-b", 1024),
        ]);
        let meta_b = test_meta(vec![
            test_part("truck_geofence_enter", 1669334400, "schema-c", 2048),
            target_b.clone(),
        ]);

        let key_a = Buffers::grouping_key(
            &target_a,
            &Buffers::schema_fingerprint_for_group(&target_a, &meta_a),
        );
        let key_b = Buffers::grouping_key(
            &target_b,
            &Buffers::schema_fingerprint_for_group(&target_b, &meta_b),
        );

        assert_eq!(key_a, key_b);
    }

    #[test]
    fn grouped_compaction_key_separates_distinct_wal_partitions() {
        let mut part_a = test_part("cc_wat_source_pages_by_target_domain_index", 0, "schema", 0);
        part_a.key.partition =
            "p_crawl_id=cc_main_x/p_target_domain_hash_bucket=item_1".to_string();
        let mut part_b = test_part(
            "cc_wat_source_pages_by_target_domain_index",
            0,
            "schema",
            4096,
        );
        part_b.key.partition =
            "p_crawl_id=cc_main_x/p_target_domain_hash_bucket=item_2".to_string();
        let meta = test_meta(vec![part_a.clone(), part_b.clone()]);
        let key_a = Buffers::grouping_key(
            &part_a,
            &Buffers::schema_fingerprint_for_group(&part_a, &meta),
        );
        let key_b = Buffers::grouping_key(
            &part_b,
            &Buffers::schema_fingerprint_for_group(&part_b, &meta),
        );
        assert_ne!(key_a, key_b);
    }
    #[test]
    #[serial]
    fn test_flush_persists_live_segment_without_waiting_for_rotation() {
        let (_legacy_base, _guard) = setup_data_dir();
        reset_in_memory_segments();

        let config = Config::new().bind_pipeline("wal-commit");
        let offsets_db = Arc::new(Offsets::init(&config).unwrap());
        let _store = install_test_ingest_store(&config, offsets_db.clone());
        let base = crate::buffer::wal_store::ingest_segment_dir(&config)
            .expect("catalog handle installs segment dir");
        let offset_key = crate::helpers::offsets::OffsetKey {
            namespace: "ns".to_string(),
            partition: "object-1".to_string(),
        };
        let batch = make_batch();
        let schema = batch.schema();

        let ingest_batch = IngestBufferBatch {
            offsets: StdHashMap::from([(offset_key.clone(), 42_u64)]),
            sink_ref: "data_outputs.test".to_string(),
            _namespace: "ns".to_string(),
            _partition: "".to_string(),
            _time: Some(0),
            _schema_fingerprint: String::new(),
            schema,
            payload: WalPayload::Arrow(vec![batch]),
            cdc_rows: None,
            checkpoint_update: None,
        };

        Buffers::append_batches_to_live(vec![ingest_batch]).unwrap();
        assert_eq!(Buffers::segs_remaining(&config), 0);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(flush_all_segments_direct(&config, offsets_db.clone()))
            .unwrap();

        let seg_paths: Vec<PathBuf> = fs::read_dir(&base)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("seg"))
            .collect();

        assert_eq!(seg_paths.len(), 1);
        assert!(!seg_paths[0].with_extension("seg.commit").exists());
        assert_eq!(
            offsets_db
                .validate(&offset_key, crate::helpers::offsets::OffsetTypes::Closed, 1)
                .unwrap(),
            Some(true)
        );
        let line = offsets_db
            .snapshot_value(&offset_key)
            .unwrap()
            .expect("offset present")
            .line
            .get();
        assert_eq!(line, 42);
    }

    #[test]
    #[serial]
    fn scheduler_uses_indexed_cdc_summaries_without_full_segment_scans() {
        use crate::plugins::cdc::{MutationKind, WalPartMeta, WalRowMeta};

        const PARTS: usize = 8;
        let (base, _guard) = setup_data_dir();
        reset_in_memory_segments();
        crate::metrics::counters::reset_flush_metrics();

        let segf = SegmentFile::new(&base, "indexed-cdc").unwrap();
        let mut batches = StdHashMap::new();
        let mut parts_meta = StdHashMap::new();
        let mut part_meta_blobs = StdHashMap::new();
        for ordinal in 0..PARTS {
            let key = PartitionKey {
                sink_ref: "data_sinks.ds_datalake".to_string(),
                namespace: "indexed_cdc".to_string(),
                partition: format!("slice-{ordinal}"),
                time: Some(1_700_000_000),
                schema_fingerprint: "schema-v1".to_string(),
            };
            batches.insert(key.clone(), WalPayload::Arrow(vec![make_batch()]));
            parts_meta.insert(key.clone(), (1024, SystemTime::UNIX_EPOCH));
            let rows = (0..3)
                .map(|row| {
                    WalRowMeta::new(
                        MutationKind::Insert,
                        vec![ordinal as u8, row],
                        vec![ordinal as u8, row],
                    )
                })
                .collect();
            let meta = WalPartMeta::cdc(rows, 3).unwrap();
            part_meta_blobs.insert(key, bincode::serialize(&meta).unwrap());
        }
        let offsets = StdHashMap::new();
        let (meta, _rows, sha) = segf
            .write_snapshot(
                &offsets,
                &batches,
                &parts_meta,
                &part_meta_blobs,
                std::time::SystemTime::UNIX_EPOCH,
            )
            .unwrap();
        let _ = sha;
        assert_eq!(meta.index.len(), PARTS);
        assert!(meta
            .index
            .iter()
            .all(|index| index.part_meta_summary.is_cdc()));
        let config = Config::new().bind_pipeline("indexed-cdc");
        let source = SegmentSource::Disk(segf.path.clone());
        let id = source.segment_id().to_string();
        Buffers::segment_cache_register(&config, &id, source, meta).unwrap();

        SegmentFile::reset_full_part_meta_scan_count();
        let sink = SyntheticGroupedSink::new(SyntheticGroupedBehavior::Apply);
        let works = Buffers::next_compaction_transactions(
            &config,
            PARTS,
            true,
            &sink,
            &HashMap::new(),
            &HashSet::new(),
            PARTS,
        );
        assert_eq!(
            works.iter().map(|work| work.entries.len()).sum::<usize>(),
            PARTS
        );
        assert_eq!(SegmentFile::full_part_meta_scan_count(), 0);
        assert!(Buffers::next_compaction_transactions(
            &config,
            PARTS,
            true,
            &sink,
            &HashMap::new(),
            &HashSet::new(),
            PARTS,
        )
        .is_empty());
        let planner = crate::metrics::counters::flush_metrics_snapshot();
        assert_eq!(planner.compaction_planner_cycles_total, 2);
        assert_eq!(planner.compaction_planner_segments_examined_total, 1);
        assert_eq!(
            planner.compaction_planner_slices_examined_total,
            PARTS as u64
        );
        assert_eq!(planner.compaction_planner_ready_work_count, 0);

        reset_in_memory_segments();
    }

    #[test]
    #[serial]
    fn grouped_compaction_acks_before_tombstoning_after_sink_success() {
        let (base, _guard) = setup_data_dir();
        reset_in_memory_segments();
        let offsets_db = Arc::new(Offsets::init(&Config::new()).unwrap());
        let _store = install_test_ingest_store(&Config::new(), offsets_db);
        let backlog =
            synthetic_disk_backlog(&base, "successful-group", &["data_sinks.ds_datalake"]);
        let work = backlog.work_for_sink("data_sinks.ds_datalake");
        let segment_path = backlog.segment_path.clone();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_for_hook = observed.clone();
        let observer: GroupedCompactionTestObserver = Arc::new(move |event| {
            observed_for_hook.lock().unwrap().push(event);
            match event {
                GroupedCompactionTestEvent::SinkSucceeded => {
                    assert!(segment_path.exists());
                }
                GroupedCompactionTestEvent::ManifestAcked => {
                    assert!(segment_path.exists());
                }
                GroupedCompactionTestEvent::SlicesTombstoned => {}
            }
        });
        let sink: Arc<Box<dyn DataSink + Send + Sync>> = Arc::new(Box::new(
            SyntheticGroupedSink::new(SyntheticGroupedBehavior::Apply),
        ));
        let budget = Arc::new(FlushExecutionBudget::new(1, 1));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let compacted = runtime
            .block_on(GROUPED_COMPACTION_TEST_OBSERVER.scope(
                observer,
                Buffers::compact_grouped_work(&Config::new(), work, sink, budget),
            ))
            .unwrap();

        assert!(compacted);
        assert_eq!(
            *observed.lock().unwrap(),
            vec![
                GroupedCompactionTestEvent::SinkSucceeded,
                GroupedCompactionTestEvent::ManifestAcked,
                GroupedCompactionTestEvent::SlicesTombstoned,
            ]
        );
        reset_in_memory_segments();
    }

    #[test]
    #[serial]
    fn grouped_compaction_failure_preserves_slices_and_segment() {
        let (base, _guard) = setup_data_dir();
        reset_in_memory_segments();
        let offsets_db = Arc::new(Offsets::init(&Config::new()).unwrap());
        let _store = install_test_ingest_store(&Config::new(), offsets_db);
        let backlog = synthetic_disk_backlog(&base, "failed-group", &["data_sinks.ds_datalake"]);
        let work = backlog.work_for_sink("data_sinks.ds_datalake");
        let failure_key = format!("{}:{}", work.txn.sink_ref, work.txn.id);
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_for_hook = observed.clone();
        let observer: GroupedCompactionTestObserver = Arc::new(move |event| {
            observed_for_hook.lock().unwrap().push(event);
        });
        let sink: Arc<Box<dyn DataSink + Send + Sync>> = Arc::new(Box::new(
            SyntheticGroupedSink::new(SyntheticGroupedBehavior::Fail("synthetic sink failure")),
        ));
        let budget = Arc::new(FlushExecutionBudget::new(1, 1));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let error = runtime
            .block_on(GROUPED_COMPACTION_TEST_OBSERVER.scope(
                observer,
                Buffers::compact_grouped_work(&Config::new(), work, sink, budget),
            ))
            .unwrap_err();

        assert!(error.to_string().contains("synthetic sink failure"));
        assert!(observed.lock().unwrap().is_empty());
        assert!(backlog.segment_path.exists());
        COMPACT_FAILURES.remove(&failure_key);
        reset_in_memory_segments();
    }

    #[test]
    #[serial]
    fn grouped_compaction_skips_sink_when_wal_payload_is_missing() {
        let (base, _guard) = setup_data_dir();
        reset_in_memory_segments();
        let offsets_db = Arc::new(Offsets::init(&Config::new()).unwrap());
        let _store = install_test_ingest_store(&Config::new(), offsets_db);
        let backlog = synthetic_disk_backlog(&base, "missing-payload", &["data_sinks.ds_datalake"]);
        let work = backlog.work_for_sink("data_sinks.ds_datalake");
        fs::remove_file(&backlog.segment_path).unwrap();
        let sink = SyntheticGroupedSink::new(SyntheticGroupedBehavior::Apply);
        let calls = sink.calls.clone();
        let sink: Arc<Box<dyn DataSink + Send + Sync>> = Arc::new(Box::new(sink));
        let budget = Arc::new(FlushExecutionBudget::new(1, 1));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let compacted = runtime
            .block_on(Buffers::compact_grouped_work(
                &Config::new(),
                work,
                sink,
                budget,
            ))
            .unwrap();

        assert!(!compacted);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!backlog.segment_path.exists());
        reset_in_memory_segments();
    }

    #[test]
    #[serial]
    fn grouped_compaction_acks_readable_empty_wal_without_sink() {
        let (base, _guard) = setup_data_dir();
        reset_in_memory_segments();
        let offsets_db = Arc::new(Offsets::init(&Config::new()).unwrap());
        let _store = install_test_ingest_store(&Config::new(), offsets_db);
        let backlog =
            synthetic_empty_disk_backlog(&base, "empty-payload", &["data_sinks.ds_datalake"]);
        let work = backlog.work_for_sink("data_sinks.ds_datalake");
        let sink = SyntheticGroupedSink::new(SyntheticGroupedBehavior::Apply);
        let calls = sink.calls.clone();
        let sink: Arc<Box<dyn DataSink + Send + Sync>> = Arc::new(Box::new(sink));
        let budget = Arc::new(FlushExecutionBudget::new(1, 1));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let compacted = runtime
            .block_on(Buffers::compact_grouped_work(
                &Config::new(),
                work,
                sink,
                budget,
            ))
            .unwrap();

        assert!(compacted);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        reset_in_memory_segments();
    }

    #[test]
    #[serial]
    fn missing_payload_manifest_does_not_starve_other_compaction_groups() {
        let (base, _guard) = setup_data_dir();
        reset_in_memory_segments();
        let doomed = synthetic_disk_backlog_with_batch(
            &base,
            "doomed-payload",
            &["data_sinks.ds_datalake"],
            "doomed_ns",
            make_batch(),
        );
        let healthy = synthetic_disk_backlog_with_batch(
            &base,
            "healthy-payload",
            &["data_sinks.ds_datalake"],
            "healthy_ns",
            make_batch(),
        );
        let config = Config::new().bind_pipeline("synthetic");
        let doomed_source = SegmentSource::Disk(doomed.segment_path.clone());
        let doomed_id = doomed_source.segment_id().to_string();
        Buffers::segment_cache_register(&config, &doomed_id, doomed_source, doomed.meta.clone())
            .unwrap();
        let healthy_source = SegmentSource::Disk(healthy.segment_path.clone());
        let healthy_id = healthy_source.segment_id().to_string();
        Buffers::segment_cache_register(&config, &healthy_id, healthy_source, healthy.meta.clone())
            .unwrap();
        compaction_index().install_manifests(Vec::new());
        compaction_index().upsert_manifest(doomed.work_for_sink("data_sinks.ds_datalake").txn);
        fs::remove_file(&doomed.segment_path).unwrap();
        let sink = SyntheticGroupedSink::new(SyntheticGroupedBehavior::Apply);
        let works = Buffers::next_compaction_transactions(
            &config,
            4,
            true,
            &sink,
            &HashMap::new(),
            &HashSet::new(),
            4,
        );
        assert!(
            works.iter().any(|work| work
                .entries
                .iter()
                .any(|entry| { entry.source.segment_id() == "healthy-payload" })),
            "healthy WAL group must still be planned when a missing-payload manifest is present"
        );
        assert!(works.iter().all(|work| {
            !work
                .entries
                .iter()
                .any(|entry| entry.source.segment_id() == "doomed-payload")
        }));
        reset_in_memory_segments();
    }

    fn paused_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
    }

    #[test]
    #[serial]
    fn hung_grouped_sink_times_out_at_the_deadline_and_keeps_slices() {
        let (base, _guard) = setup_data_dir();
        reset_in_memory_segments();
        let offsets_db = Arc::new(Offsets::init(&Config::new()).unwrap());
        let _store = install_test_ingest_store(&Config::new(), offsets_db);
        let backlog = synthetic_disk_backlog(&base, "hung-group", &["data_sinks.ds_datalake"]);
        let work = backlog.work_for_sink("data_sinks.ds_datalake");
        let failure_key = format!("{}:{}", work.txn.sink_ref, work.txn.id);
        let sink: Arc<Box<dyn DataSink + Send + Sync>> = Arc::new(Box::new(
            SyntheticGroupedSink::new(SyntheticGroupedBehavior::Hang),
        ));
        let budget = Arc::new(FlushExecutionBudget::new(1, 1));
        let timeout = Buffers::grouped_compaction_timeout();

        let (error, elapsed) = paused_runtime().block_on(async {
            let started = tokio::time::Instant::now();
            let error = Buffers::compact_grouped_work(&Config::new(), work, sink, budget)
                .await
                .unwrap_err();
            (error, started.elapsed())
        });

        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(elapsed >= timeout && elapsed < timeout + TokioDuration::from_secs(1));
        assert!(backlog.segment_path.exists());
        COMPACT_FAILURES.remove(&failure_key);
        reset_in_memory_segments();
    }

    #[test]
    #[serial]
    fn grouped_sink_finishing_inside_the_deadline_completes_bookkeeping() {
        let (base, _guard) = setup_data_dir();
        reset_in_memory_segments();
        let offsets_db = Arc::new(Offsets::init(&Config::new()).unwrap());
        let _store = install_test_ingest_store(&Config::new(), offsets_db);
        let backlog = synthetic_disk_backlog(&base, "slow-group", &["data_sinks.ds_datalake"]);
        let work = backlog.work_for_sink("data_sinks.ds_datalake");
        let timeout = Buffers::grouped_compaction_timeout();
        let sink: Arc<Box<dyn DataSink + Send + Sync>> =
            Arc::new(Box::new(SyntheticGroupedSink::new(
                SyntheticGroupedBehavior::ApplyAfter(timeout - TokioDuration::from_millis(1)),
            )));
        let budget = Arc::new(FlushExecutionBudget::new(1, 1));

        let compacted = paused_runtime().block_on(Buffers::compaction_job_future(
            Config::new(),
            work,
            sink,
            budget,
        ));

        assert!(compacted);
        reset_in_memory_segments();
    }

    fn persist_named_test_segment(
        handle: &crate::buffer::wal_handle::PipelineWalHandle,
        segment_id: &str,
    ) {
        let key = PartitionKey {
            sink_ref: "out".into(),
            namespace: "ns".into(),
            partition: String::new(),
            time: Some(0),
            schema_fingerprint: "schema".into(),
        };
        let schema = arrow_schema::Schema::new(vec![arrow_schema::Field::new(
            "v",
            arrow_schema::DataType::Int32,
            false,
        )]);
        let batch = RecordBatch::try_new(
            Arc::new(schema),
            vec![Arc::new(arrow::array::Int32Array::from(vec![1, 2, 3]))],
        )
        .unwrap();
        let mut batches = HashMap::new();
        batches.insert(key.clone(), WalPayload::Arrow(vec![batch]));
        let mut parts_meta = HashMap::new();
        parts_meta.insert(key, (0, SystemTime::now()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime
            .block_on(handle.persist_segment(
                segment_id,
                &HashMap::new(),
                &batches,
                &parts_meta,
                &HashMap::new(),
                &HashMap::new(),
                std::time::SystemTime::UNIX_EPOCH,
            ))
            .unwrap();
    }

    #[test]
    #[serial]
    fn wal_catalog_hydrate_is_single_flight_while_metrics_ticks() {
        let (_legacy_base, _guard) = setup_data_dir();
        reset_in_memory_segments();
        let offsets_db = Arc::new(Offsets::init(&Config::new()).unwrap());
        let _store = install_test_ingest_store(&Config::new(), offsets_db);
        let handle = crate::buffer::wal_store::ingest_wal_handle().expect("handle");
        persist_named_test_segment(&handle, "hydrate-single-flight");
        SEGMENT_CACHE.clear();
        compaction_index().clear_all();
        HYDRATE_BEGIN_COUNT.store(0, AtomicOrdering::SeqCst);
        HYDRATE_COMPLETE_COUNT.store(0, AtomicOrdering::SeqCst);
        HYDRATE_IN_FLIGHT.store(0, AtomicOrdering::SeqCst);
        HYDRATE_MAX_IN_FLIGHT.store(0, AtomicOrdering::SeqCst);
        HYDRATE_TEST_DELAY_MS.store(250, AtomicOrdering::SeqCst);

        let startup = std::thread::spawn({
            let handle = handle.clone();
            move || Buffers::hydrate_from_catalog(&handle, &Config::new())
        });
        let wait_started = Instant::now();
        while HYDRATE_BEGIN_COUNT.load(AtomicOrdering::SeqCst) == 0 {
            assert!(
                wait_started.elapsed() < std::time::Duration::from_secs(2),
                "wal_startup hydrate never logged begin"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    Buffers::hydrate_planner(&Config::new());
                    let _ = Buffers::reclaimable_wal_partition_count(&Config::new());
                    let _ = Buffers::wal_pressure_snapshot(&Config::new());
                });
            }
        });
        startup.join().expect("wal_startup hydrate thread");

        assert_eq!(
            HYDRATE_BEGIN_COUNT.load(AtomicOrdering::SeqCst),
            1,
            "metrics/planner ticks must not start another catalog hydrate"
        );
        assert_eq!(
            HYDRATE_COMPLETE_COUNT.load(AtomicOrdering::SeqCst),
            1,
            "wal_startup hydrate must complete once"
        );
        assert_eq!(
            HYDRATE_MAX_IN_FLIGHT.load(AtomicOrdering::SeqCst),
            1,
            "at most one catalog hydrate may run at a time"
        );
        assert!(
            compaction_index().manifests_loaded(),
            "hydrate complete must install manifests so the compactor can start"
        );
        reset_in_memory_segments();
    }

    #[test]
    #[serial]
    fn hydrate_from_catalog_serializes_overlapping_refreshers() {
        let (_legacy_base, _guard) = setup_data_dir();
        reset_in_memory_segments();
        let offsets_db = Arc::new(Offsets::init(&Config::new()).unwrap());
        let _store = install_test_ingest_store(&Config::new(), offsets_db);
        let handle = crate::buffer::wal_store::ingest_wal_handle().expect("handle");
        persist_named_test_segment(&handle, "hydrate-serialize");
        SEGMENT_CACHE.clear();
        compaction_index().clear_all();
        HYDRATE_BEGIN_COUNT.store(0, AtomicOrdering::SeqCst);
        HYDRATE_COMPLETE_COUNT.store(0, AtomicOrdering::SeqCst);
        HYDRATE_IN_FLIGHT.store(0, AtomicOrdering::SeqCst);
        HYDRATE_MAX_IN_FLIGHT.store(0, AtomicOrdering::SeqCst);
        HYDRATE_TEST_DELAY_MS.store(80, AtomicOrdering::SeqCst);

        std::thread::scope(|scope| {
            for _ in 0..4 {
                let handle = handle.clone();
                scope.spawn(move || {
                    Buffers::hydrate_from_catalog(&handle, &Config::new());
                });
            }
        });

        assert_eq!(HYDRATE_BEGIN_COUNT.load(AtomicOrdering::SeqCst), 4);
        assert_eq!(HYDRATE_COMPLETE_COUNT.load(AtomicOrdering::SeqCst), 4);
        assert_eq!(
            HYDRATE_MAX_IN_FLIGHT.load(AtomicOrdering::SeqCst),
            1,
            "catalog refreshers must wait, not overlap"
        );
        reset_in_memory_segments();
    }

    #[test]
    #[serial]
    fn hydrate_from_catalog_registers_live_disk_segment() {
        let (_legacy_base, _guard) = setup_data_dir();
        reset_in_memory_segments();
        let config = Config::new().bind_pipeline("wal-commit");
        let offsets_db = Arc::new(Offsets::init(&config).unwrap());
        let _store = install_test_ingest_store(&config, offsets_db);
        let handle = crate::buffer::wal_store::ingest_wal_handle().expect("handle");
        let key = PartitionKey {
            sink_ref: "out".into(),
            namespace: "ns".into(),
            partition: String::new(),
            time: Some(0),
            schema_fingerprint: "schema".into(),
        };
        let schema = arrow_schema::Schema::new(vec![arrow_schema::Field::new(
            "v",
            arrow_schema::DataType::Int32,
            false,
        )]);
        let batch = RecordBatch::try_new(
            Arc::new(schema),
            vec![Arc::new(arrow::array::Int32Array::from(vec![1, 2, 3]))],
        )
        .unwrap();
        let mut batches = HashMap::new();
        batches.insert(key.clone(), WalPayload::Arrow(vec![batch]));
        let mut parts_meta = HashMap::new();
        parts_meta.insert(key, (0, SystemTime::now()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime
            .block_on(handle.persist_segment(
                "hydrate-seg",
                &HashMap::new(),
                &batches,
                &parts_meta,
                &HashMap::new(),
                &HashMap::new(),
                std::time::SystemTime::UNIX_EPOCH,
            ))
            .unwrap();
        SEGMENT_CACHE.clear();
        compaction_index().clear_all();
        Buffers::hydrate_from_catalog(&handle, &config);
        assert!(
            SEGMENT_CACHE.contains_key("hydrate-seg"),
            "hydrate must register live catalog payloads into SEGMENT_CACHE"
        );
        assert!(Buffers::indexed_wal_ref_count() > 0);
        reset_in_memory_segments();
    }

    #[test]
    #[serial]
    fn work_from_manifest_loads_leftover_disk_when_segment_row_is_missing() {
        let (_legacy_base, _guard) = setup_data_dir();
        reset_in_memory_segments();
        let offsets_db = Arc::new(Offsets::init(&Config::new()).unwrap());
        let _store = install_test_ingest_store(&Config::new(), offsets_db);
        let handle = crate::buffer::wal_store::ingest_wal_handle().expect("handle");
        let key = PartitionKey {
            sink_ref: "out".into(),
            namespace: "ns".into(),
            partition: String::new(),
            time: Some(0),
            schema_fingerprint: "schema".into(),
        };
        let schema = arrow_schema::Schema::new(vec![arrow_schema::Field::new(
            "v",
            arrow_schema::DataType::Int32,
            false,
        )]);
        let batch = RecordBatch::try_new(
            Arc::new(schema),
            vec![Arc::new(arrow::array::Int32Array::from(vec![1, 2, 3]))],
        )
        .unwrap();
        let mut batches = HashMap::new();
        batches.insert(key.clone(), WalPayload::Arrow(vec![batch]));
        let mut parts_meta = HashMap::new();
        parts_meta.insert(key, (0, SystemTime::now()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime
            .block_on(handle.persist_segment(
                "leftoverseg",
                &HashMap::new(),
                &batches,
                &parts_meta,
                &HashMap::new(),
                &HashMap::new(),
                std::time::SystemTime::UNIX_EPOCH,
            ))
            .unwrap();
        let path = handle
            .live_disk_payload_paths()
            .unwrap()
            .into_iter()
            .next()
            .expect("leftover disk payload");
        let meta = SegmentFile::read_index_path(&path).unwrap();
        let idx = meta.index.first().expect("slice");
        let wal_ref = WalPartRef {
            segment_id: "leftoverseg".into(),
            source: SegmentSourceDescriptor::Disk { path: path.clone() },
            start: idx.start,
            len: idx.len,
            key: idx.key.clone(),
            cdc_meta_hash: idx.part_meta_summary.canonical_hash(),
            ordinal: idx.slice_ordinal,
        };
        let txn = CompactionTransaction::new(
            idx.key.sink_ref.clone(),
            idx.key.namespace.clone(),
            idx.key.schema_fingerprint.clone(),
            crate::plugins::source_contract::WritePolicy::Append,
            SinkWriteSemantics::ExactOnce,
            vec![wal_ref],
            "out.parquet".into(),
        );
        let id = skippr_lease::SegmentId::new("leftoverseg").unwrap();
        let mut drop_row = skippr_wal_catalog::CatalogTxn::new();
        drop_row
            .delete(
                skippr_wal_catalog::CatalogKey::Segment(id),
                skippr_wal_catalog::DeleteCond::Exists,
            )
            .unwrap();
        crate::buffer::wal_handle::flushing_commit(handle.catalog(), &drop_row, handle.fence())
            .unwrap();
        SEGMENT_CACHE.clear();
        compaction_index().clear_all();
        let output = SyntheticGroupedSink::new(SyntheticGroupedBehavior::Apply);
        let work =
            Buffers::work_from_manifest(&Config::new().bind_pipeline("synthetic"), txn, &output);
        assert!(
            work.is_some(),
            "leftover compact must resume from disk when CompactionRow survives SIGKILL without a SegmentRow"
        );
        reset_in_memory_segments();
    }

    #[test]
    #[serial]
    fn work_from_manifest_loads_rewritten_payload_when_compaction_path_is_stale() {
        let (_legacy_base, _guard) = setup_data_dir();
        reset_in_memory_segments();
        let offsets_db = Arc::new(Offsets::init(&Config::new()).unwrap());
        let _store = install_test_ingest_store(&Config::new(), offsets_db);
        let handle = crate::buffer::wal_store::ingest_wal_handle().expect("handle");
        let key = PartitionKey {
            sink_ref: "out".into(),
            namespace: "ns".into(),
            partition: String::new(),
            time: Some(0),
            schema_fingerprint: "schema".into(),
        };
        let schema = arrow_schema::Schema::new(vec![arrow_schema::Field::new(
            "v",
            arrow_schema::DataType::Int32,
            false,
        )]);
        let batch = RecordBatch::try_new(
            Arc::new(schema),
            vec![Arc::new(arrow::array::Int32Array::from(vec![1, 2, 3]))],
        )
        .unwrap();
        let mut batches = HashMap::new();
        batches.insert(key.clone(), WalPayload::Arrow(vec![batch]));
        let mut parts_meta = HashMap::new();
        parts_meta.insert(key, (0, SystemTime::now()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let persisted = runtime
            .block_on(handle.persist_segment(
                "rewriteseg",
                &HashMap::new(),
                &batches,
                &parts_meta,
                &HashMap::new(),
                &HashMap::new(),
                std::time::SystemTime::UNIX_EPOCH,
            ))
            .unwrap();
        let old_path = handle
            .live_disk_payload_paths()
            .unwrap()
            .into_iter()
            .next()
            .expect("rewrite disk payload");
        let new_path = old_path.with_file_name("rewriteseg-migrating.seg");
        fs::copy(&old_path, &new_path).unwrap();
        handle
            .replace_payload(
                "rewriteseg",
                skippr_wal_catalog::PayloadLocation::Disk {
                    path: new_path.to_string_lossy().into_owned(),
                },
                &persisted.meta,
                persisted.sha256,
            )
            .unwrap();
        fs::remove_file(&old_path).unwrap();
        let meta = SegmentFile::read_index_path(&new_path).unwrap();
        let idx = meta.index.first().expect("slice");
        let wal_ref = WalPartRef {
            segment_id: "rewriteseg".into(),
            source: SegmentSourceDescriptor::Disk {
                path: old_path.clone(),
            },
            start: idx.start,
            len: idx.len,
            key: idx.key.clone(),
            cdc_meta_hash: idx.part_meta_summary.canonical_hash(),
            ordinal: idx.slice_ordinal,
        };
        let txn = CompactionTransaction::new(
            idx.key.sink_ref.clone(),
            idx.key.namespace.clone(),
            idx.key.schema_fingerprint.clone(),
            crate::plugins::source_contract::WritePolicy::Append,
            SinkWriteSemantics::ExactOnce,
            vec![wal_ref],
            "out.parquet".into(),
        );
        SEGMENT_CACHE.clear();
        compaction_index().clear_all();
        Buffers::hydrate_from_catalog(&handle, &Config::new());
        let output = SyntheticGroupedSink::new(SyntheticGroupedBehavior::Apply);
        let work =
            Buffers::work_from_manifest(&Config::new().bind_pipeline("synthetic"), txn, &output);
        assert!(
            work.is_some(),
            "leftover compact must follow SegmentRow after migrate rewrite moves the payload"
        );
        reset_in_memory_segments();
    }

    #[test]
    fn hydrate_from_catalog_does_not_admit_payload() {
        let src = include_str!("ingest_buffer.rs");
        let start = src
            .find("pub(crate) fn hydrate_from_catalog")
            .expect("hydrate_from_catalog");
        let body = src[start..]
            .split("fn segment_cache_register_from_write")
            .next()
            .expect("hydrate body");
        assert!(
            !body.contains("admit_payload"),
            "hydrate must use wal#idx# / read_index_path, not SHA admit"
        );
        assert!(
            body.contains("register_catalog_row"),
            "hydrate registers catalog payloads through register_catalog_row"
        );
        let register = src
            .split("fn register_catalog_row")
            .nth(1)
            .expect("register_catalog_row");
        assert!(register.contains("load_or_build_index_meta"));
    }

    #[test]
    fn cache_miss_keeps_catalog_compaction_row() {
        let src = include_str!("ingest_buffer.rs");
        assert!(!src.contains(concat!("gone from ", "disk")));
        assert!(src.contains("catalog row kept"));
        let work_fn = src
            .split("fn work_from_manifest")
            .nth(1)
            .unwrap()
            .split("fn manifest_refs_in_flight")
            .next()
            .unwrap();
        assert!(
            !work_fn.contains("remove_compaction_row"),
            "planner resume must not delete CompactionRow on cache miss"
        );
        assert!(
            work_fn.contains("cached_segment_for_manifest_ref"),
            "planner resume must load leftover disk payload when SEGMENT_CACHE misses"
        );
        assert!(!src.contains(concat!("already ", "reclaimed")));
    }
}

#[cfg(test)]
mod compaction_semantics_tests {
    use super::*;
    use crate::buffer::compaction_transaction::{
        SegmentSourceDescriptor, SinkWriteSemantics, WalPartRef,
    };
    use crate::plugins::cdc::sink_capabilities;
    use crate::plugins::DataSink;
    use async_trait::async_trait;
    use datafusion::execution::SendableRecordBatchStream;
    use std::collections::HashMap;

    struct MockMultiSink {
        primary: &'static crate::plugins::cdc::SinkCapability,
        by_ref: HashMap<String, &'static crate::plugins::cdc::SinkCapability>,
    }

    #[async_trait]
    impl DataSink for MockMultiSink {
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

        fn capability(&self) -> &'static crate::plugins::cdc::SinkCapability {
            self.primary
        }

        fn capability_for_sink_ref(
            &self,
            sink_ref: &str,
        ) -> Option<&'static crate::plugins::cdc::SinkCapability> {
            self.by_ref.get(sink_ref).copied()
        }
    }

    fn test_entry(sink_ref: &str) -> CompactionEntry {
        let key = PartitionKey {
            sink_ref: sink_ref.to_string(),
            namespace: "ns".to_string(),
            partition: String::new(),
            time: Some(0),
            schema_fingerprint: "fp".to_string(),
        };
        let idx = SegmentPartitionIndexEntry {
            key: key.clone(),
            bytes: 100,
            updated_at_secs: 0,
            slice_ordinal: 0,
            part_meta_start: 0,
            part_meta_len: 0,
            part_meta_summary: SegmentPartMetaSummary::Append,
            codec: crate::buffer::segment_file::PART_CODEC_ARROW,
            start: 0,
            len: 100,
        };
        let wal_ref = WalPartRef {
            segment_id: "seg-1".to_string(),
            source: SegmentSourceDescriptor::Disk {
                path: PathBuf::from("/tmp/test.seg"),
            },
            start: 0,
            len: 100,
            key,
            cdc_meta_hash: None,
            ordinal: 0,
        };
        CompactionEntry {
            source: SegmentSource::Disk(PathBuf::from("/tmp/test.seg")),
            meta: Arc::new(SegmentFileMetadata {
                created_at_secs: 0,
                total_bytes: 100,
                num_partitions: 1,
                offsets: HashMap::new(),
                index: vec![idx.clone()],
                body_sha256: [0u8; 32],
            }),
            ordinal: 0,
            idx,
            wal_ref,
            seq: 1,
        }
    }

    fn mock_router_sink() -> MockMultiSink {
        MockMultiSink {
            primary: &sink_capabilities::SKIPPRLAKE,
            by_ref: HashMap::from([
                (
                    "data_sinks.ds_datalake".to_string(),
                    &sink_capabilities::SKIPPRLAKE,
                ),
                (
                    "deadletter_sinks.ds_deadletters".to_string(),
                    &sink_capabilities::ATHENA,
                ),
            ]),
        }
    }

    #[test]
    fn grouped_write_semantics_athena_not_exact_once() {
        use crate::buffer::compaction_transaction::SinkWriteSemantics;
        use crate::plugins::cdc::sink_capabilities;
        assert_eq!(
            Buffers::grouped_write_semantics(&sink_capabilities::ATHENA),
            SinkWriteSemantics::IdempotentAtLeastOnce
        );
        assert_eq!(
            Buffers::grouped_write_semantics(&sink_capabilities::SKIPPRLAKE),
            SinkWriteSemantics::ExactOnce
        );
    }

    #[test]
    fn build_compaction_work_uses_per_sink_semantics() {
        let output = mock_router_sink();
        let config = Config::new().bind_pipeline("synthetic");
        let iceberg = Buffers::build_compaction_work(
            vec![test_entry("data_sinks.ds_datalake")],
            String::new(),
            &output,
            &config,
        )
        .expect("iceberg work");
        assert_eq!(iceberg.txn.semantics, SinkWriteSemantics::ExactOnce);
        assert_eq!(iceberg.pipeline.pipeline(), "synthetic");

        let athena = Buffers::build_compaction_work(
            vec![test_entry("deadletter_sinks.ds_deadletters")],
            String::new(),
            &output,
            &config,
        )
        .expect("athena work");
        assert_eq!(
            athena.txn.semantics,
            SinkWriteSemantics::IdempotentAtLeastOnce
        );
        assert_eq!(athena.pipeline.pipeline(), "synthetic");
    }

    #[test]
    fn build_compaction_work_skips_unknown_sink_ref() {
        let output = mock_router_sink();
        assert!(Buffers::build_compaction_work(
            vec![test_entry("missing.sink")],
            String::new(),
            &output,
            &Config::new().bind_pipeline("synthetic"),
        )
        .is_none());
    }

    #[test]
    fn compaction_cdc_contracts_key_from_config_pipeline() {
        let src = include_str!("ingest_buffer.rs");
        assert!(src.contains("pipeline_cdc_contracts(&work.pipeline)"));
        assert!(src.contains("crate::pipeline_backend::pipeline_key(config)"));
        assert!(!src.contains(concat!("ingest_wal_handle()?", ".key()")));
    }

    #[test]
    fn patch_manifest_semantics_upgrades_stale_exact_once_for_athena() {
        let output = mock_router_sink();
        let refs = vec![WalPartRef {
            segment_id: "seg-1".to_string(),
            source: SegmentSourceDescriptor::Disk {
                path: PathBuf::from("/tmp/test.seg"),
            },
            start: 0,
            len: 100,
            key: PartitionKey {
                sink_ref: "deadletter_sinks.ds_deadletters".to_string(),
                namespace: "ns".to_string(),
                partition: String::new(),
                time: Some(0),
                schema_fingerprint: "fp".to_string(),
            },
            cdc_meta_hash: None,
            ordinal: 0,
        }];
        let txn = CompactionTransaction::new(
            "deadletter_sinks.ds_deadletters".to_string(),
            "ns".to_string(),
            "fp".to_string(),
            crate::plugins::source_contract::WritePolicy::Append,
            SinkWriteSemantics::ExactOnce,
            refs,
            "out.parquet".to_string(),
        );
        let patched = Buffers::patch_manifest_semantics(txn, &output).expect("patched");
        assert_eq!(patched.semantics, SinkWriteSemantics::IdempotentAtLeastOnce);
    }

    #[test]
    #[serial_test::serial]
    fn wal_write_metrics_record_persisted_bytes() {
        let bytes_before = metrics_hot::WAL_WRITE_BYTES_TOTAL.load(AtomicOrdering::Relaxed);
        let rows_before = metrics_hot::WAL_WRITE_ROWS_TOTAL.load(AtomicOrdering::Relaxed);

        record_wal_write_metrics(7, 4096);

        assert_eq!(
            metrics_hot::WAL_WRITE_BYTES_TOTAL.load(AtomicOrdering::Relaxed),
            bytes_before + 4096
        );
        assert_eq!(
            metrics_hot::WAL_WRITE_ROWS_TOTAL.load(AtomicOrdering::Relaxed),
            rows_before + 7
        );
    }
}

#[cfg(test)]
mod clustered_flush_retry_tests {
    #[test]
    fn clustered_quorum_loss_does_not_restore_live_for_source_retry() {
        let src = include_str!("ingest_buffer.rs");
        let restore = concat!("restore_after_", "failed_flush");
        assert!(!src.contains(restore));
        assert!(src.contains("concatenate those retries into one segment"));
    }
}

/// Force-flush all segments to WAL files regardless of thresholds.
pub async fn flush_all_segments(
    config: &Config,
    offsets_db: Arc<Offsets>,
) -> Result<(), ArrowError> {
    crate::buffer::wal_writer::flush_and_drain(config, offsets_db).await
}

/// Force-flush all segments without going through the WAL writer command queue.
/// Used by the writer itself and as a fallback before the writer has started.
pub(crate) async fn flush_all_segments_direct(
    config: &Config,
    offsets_db: Arc<Offsets>,
) -> Result<(), ArrowError> {
    let (rows, uploaded_bytes) =
        Buffers::flush_live_segment_to_wal(config, offsets_db.as_ref()).await?;

    record_wal_write_metrics(rows, uploaded_bytes);
    WAL_BYTES_TOTAL.fetch_add(uploaded_bytes, std::sync::atomic::Ordering::Relaxed);

    Ok(())
}
