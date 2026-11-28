use crate::helpers::configuration::Config;
use once_cell::sync::Lazy;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Minimum wall time before bytes/s (or throughput trend) is treated as meaningful.
/// Shorter spans yield unstable divisions when many samples land in one burst.
pub const MIN_THROUGHPUT_RATE_WINDOW: Duration = Duration::from_millis(100);

/// Bytes per second over `elapsed`, or zero if elapsed is shorter than `min_elapsed`.
pub fn rolling_rate_bytes_per_sec_for_elapsed(
    elapsed: Duration,
    total_bytes: u64,
    min_elapsed: Duration,
) -> u64 {
    if elapsed < min_elapsed {
        return 0;
    }
    let secs = elapsed.as_secs_f64();
    if secs <= 0.0 {
        return 0;
    }
    (total_bytes as f64 / secs) as u64
}

/// Rolling-window ingest rate: `total_bytes` since `oldest` until `now`.
pub fn rolling_rate_bytes_per_sec(
    oldest: Instant,
    now: Instant,
    total_bytes: u64,
    min_elapsed: Duration,
) -> u64 {
    rolling_rate_bytes_per_sec_for_elapsed(
        now.saturating_duration_since(oldest),
        total_bytes,
        min_elapsed,
    )
}

/// Delta in reported bytes/s per second of wall time; zero if sample span is too short.
pub fn throughput_trend_per_sec_for_span(
    span: Duration,
    oldest_bps: u64,
    newest_bps: u64,
    min_span: Duration,
) -> f64 {
    if span < min_span {
        return 0.0;
    }
    let time_diff = span.as_secs_f64();
    if time_diff <= 0.0 {
        return 0.0;
    }
    (newest_bps as f64 - oldest_bps as f64) / time_diff
}

pub fn throughput_trend_per_sec(
    oldest_time: Instant,
    newest_time: Instant,
    oldest_bps: u64,
    newest_bps: u64,
    min_span: Duration,
) -> f64 {
    throughput_trend_per_sec_for_span(
        newest_time.saturating_duration_since(oldest_time),
        oldest_bps,
        newest_bps,
        min_span,
    )
}

const TUNE_INTERVAL: Duration = Duration::from_secs(1);
const RETRY_BACKOFF_X100: u64 = 50;
const HIGH_UPLOAD_LATENCY_MS: u64 = 30_000;
const HIGH_SINK_COMMIT_MS: u64 = 60_000;
const HIGH_SINK_WAIT_MS: u64 = 1_000;
/// A single grouped sink write older than this means the remote sink is not
/// keeping up; shed sink/upload concurrency before the job timeout fires.
const HIGH_SINK_WRITE_AGE_MS: u64 = 120_000;
const HIGH_WAL_ACK_MS: u64 = 250;
const HIGH_WAL_PERSIST_MS: u64 = 500;
/// Consecutive Quiet samples (telemetry). Does not gate leftover compact width.
const QUIET_SAMPLES_BEFORE_GROWTH: u32 = 5;
/// Samples to hold leftover width after a safeguard backoff.
const GROWTH_COOLDOWN_SAMPLES: u32 = 10;
/// Keep treating compaction as backlogged after a transient empty ready queue.
const BACKLOG_GRACE_SAMPLES: u32 = 15;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlushMode {
    Ingest,
    Paused,
    Drain,
}

pub fn flush_mode(paused: bool, drain: bool) -> FlushMode {
    if paused {
        FlushMode::Paused
    } else if drain {
        FlushMode::Drain
    } else {
        FlushMode::Ingest
    }
}

static FLUSH_DRAIN: AtomicBool = AtomicBool::new(false);

pub fn set_flush_drain(drain: bool) {
    FLUSH_DRAIN.store(drain, Ordering::Relaxed);
}

pub fn current_flush_mode() -> FlushMode {
    flush_mode(
        crate::data_dir_ingest_paused(),
        FLUSH_DRAIN.load(Ordering::Relaxed),
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BudgetReason {
    Initial,
    EnvironmentCaps,
    Idle,
    HealthyDrain,
    HighRss,
    LowAvailableMemory,
    HighRunQueue,
    S3Retry,
    GlueThrottle,
    UploadLatency,
    SinkContention,
    OpportunisticHeadroom,
    IngestPressure,
    BacklogGrace,
    SinkWriteAge,
}

impl BudgetReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::EnvironmentCaps => "environment_caps",
            Self::Idle => "idle",
            Self::HealthyDrain => "healthy_drain",
            Self::HighRss => "high_rss",
            Self::LowAvailableMemory => "low_available_memory",
            Self::HighRunQueue => "high_run_queue",
            Self::S3Retry => "s3_retry",
            Self::GlueThrottle => "glue_throttle",
            Self::UploadLatency => "upload_latency",
            Self::SinkContention => "sink_contention",
            Self::OpportunisticHeadroom => "opportunistic_headroom",
            Self::IngestPressure => "ingest_pressure",
            Self::BacklogGrace => "backlog_grace",
            Self::SinkWriteAge => "sink_write_age",
        }
    }

    fn code(self) -> usize {
        match self {
            Self::Initial => 0,
            Self::EnvironmentCaps => 1,
            Self::Idle => 3,
            Self::HealthyDrain => 4,
            Self::HighRss => 5,
            Self::LowAvailableMemory => 6,
            Self::HighRunQueue => 7,
            Self::S3Retry => 9,
            Self::GlueThrottle => 10,
            Self::UploadLatency => 11,
            Self::SinkContention => 12,
            Self::OpportunisticHeadroom => 13,
            Self::IngestPressure => 14,
            Self::BacklogGrace => 15,
            Self::SinkWriteAge => 16,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IngestPressureClass {
    Quiet = 0,
    Neutral = 1,
    Pressured = 2,
}

impl IngestPressureClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Quiet => "quiet",
            Self::Neutral => "neutral",
            Self::Pressured => "pressured",
        }
    }

    fn code(self) -> usize {
        self as usize
    }
}

/// Hysteresis carried across one-second tuner samples.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FlushBudgetPolicyState {
    pub quiet_streak: u32,
    pub growth_cooldown_remaining: u32,
    pub backlog_grace_remaining: u32,
}

impl FlushBudgetPolicyState {
    /// Zero cooldown so a single sample may take leftover / machine width.
    pub fn primed_for_growth() -> Self {
        Self {
            quiet_streak: 0,
            growth_cooldown_remaining: 0,
            backlog_grace_remaining: 0,
        }
    }
}

/// Published native `sink_sessions` floor. Tuner, flush budget, and host share this.
pub const SINK_SESSIONS_MIN: usize = 2;
/// Published native `sink_sessions` ceiling (`memory_gib / 2`, then this clamp).
pub const SINK_SESSIONS_MAX: usize = 16;

/// One immutable generation of every concurrency limit used by the flush pipeline.
///
/// The scheduler reads this value once per cycle. The atomics in `metrics::counters`
/// are compatibility mirrors for runtime sinks and plugins during this release.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FlushBudgetSnapshot {
    pub scheduler_jobs: usize,
    pub decode_jobs: usize,
    pub sink_sessions: usize,
    pub upload_sessions: usize,
    pub multipart_parts: usize,
    pub catalog_operations: usize,
    pub generation: u64,
    pub reason: BudgetReason,
}

impl Default for FlushBudgetSnapshot {
    fn default() -> Self {
        Self {
            scheduler_jobs: 1,
            decode_jobs: 1,
            sink_sessions: 1,
            upload_sessions: 1,
            multipart_parts: 1,
            catalog_operations: 1,
            generation: 0,
            reason: BudgetReason::Initial,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FlushBudgetCaps {
    pub num_cpus: usize,
    pub scheduler_jobs: usize,
    pub decode_jobs: usize,
    pub sink_sessions: usize,
    pub upload_sessions: usize,
    pub multipart_parts: usize,
    pub catalog_operations: usize,
}

impl FlushBudgetCaps {
    pub fn for_machine(num_cpus: usize, total_memory_bytes: Option<u64>) -> Self {
        let num_cpus = num_cpus.max(2);
        let memory_gib = total_memory_bytes
            .map(|bytes| (bytes / (1024 * 1024 * 1024)).max(1).min(usize::MAX as u64) as usize);
        let scheduler_jobs = num_cpus.saturating_mul(2).clamp(2, 128);
        let decode_jobs = memory_gib
            .map(|gib| num_cpus.min(gib.saturating_mul(2)))
            .unwrap_or(num_cpus)
            .clamp(1, 128);
        let sink_sessions = memory_gib
            .map(|gib| (gib / 2).clamp(SINK_SESSIONS_MIN, SINK_SESSIONS_MAX))
            .unwrap_or(SINK_SESSIONS_MIN);
        let upload_sessions = memory_gib
            .map(|gib| gib.saturating_mul(2))
            .unwrap_or(4)
            .min(num_cpus.saturating_mul(2).clamp(4, 256));
        let multipart_parts = memory_gib
            .map(|gib| (gib / 4).clamp(2, 8))
            .unwrap_or(4)
            .min(num_cpus.clamp(2, 8));
        let catalog_operations = (num_cpus / 8).clamp(2, 16);

        Self {
            num_cpus,
            scheduler_jobs,
            decode_jobs,
            sink_sessions: sink_sessions.max(SINK_SESSIONS_MIN),
            upload_sessions: upload_sessions.max(1),
            multipart_parts: multipart_parts.max(1),
            catalog_operations,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FlushBudgetSignals {
    pub mode: Option<FlushMode>,
    pub has_backlog: bool,
    pub active_ingest: usize,
    pub queued_ingest: usize,
    pub scheduler_ready_depth: usize,
    pub cpu_active_tasks: usize,
    pub run_queue: Option<f64>,
    pub process_rss_bytes: Option<u64>,
    pub total_memory_bytes: Option<u64>,
    pub available_memory_bytes: Option<u64>,
    pub decode_permit_wait_ms: Option<u64>,
    pub sink_permit_wait_ms: Option<u64>,
    pub runtime_sink_waiters: usize,
    pub uploads_in_flight: usize,
    pub upload_latency_ms: Option<u64>,
    pub sink_commit_ms: Option<u64>,
    pub oldest_sink_write_ms: Option<u64>,
    pub s3_retries: u64,
    pub s3_retry_ema_x100: u64,
    pub glue_retries: u64,
    pub glue_retry_ema_x100: u64,
    pub wal_writer_pending: usize,
    pub wal_writer_capacity: usize,
    pub wal_persist_avg_ms: Option<u64>,
    pub wal_ack_avg_ms: Option<u64>,
    pub source_bytes_per_sec: u64,
    pub wal_write_bytes_per_sec: u64,
}

impl FlushBudgetSignals {
    fn mode(self) -> FlushMode {
        self.mode.unwrap_or(FlushMode::Ingest)
    }
}

fn leftover_compact_jobs(signals: FlushBudgetSignals, caps: FlushBudgetCaps) -> usize {
    if matches!(signals.mode(), FlushMode::Drain | FlushMode::Paused) || signals.active_ingest == 0
    {
        caps.scheduler_jobs.max(1)
    } else {
        caps.num_cpus
            .saturating_sub(signals.active_ingest)
            .max(1)
            .min(caps.scheduler_jobs)
    }
}

fn with_compact_width(
    current: FlushBudgetSnapshot,
    caps: FlushBudgetCaps,
    cpu_jobs: usize,
) -> FlushBudgetSnapshot {
    cap_snapshot(
        FlushBudgetSnapshot {
            scheduler_jobs: cpu_jobs.max(1),
            decode_jobs: cpu_jobs.min(caps.decode_jobs).max(1),
            sink_sessions: caps.sink_sessions.max(SINK_SESSIONS_MIN),
            upload_sessions: caps.upload_sessions.max(1),
            multipart_parts: caps.multipart_parts.max(1),
            catalog_operations: caps.catalog_operations.max(1),
            generation: current.generation,
            reason: current.reason,
        },
        caps,
    )
}

fn cap_snapshot(mut snapshot: FlushBudgetSnapshot, caps: FlushBudgetCaps) -> FlushBudgetSnapshot {
    snapshot.scheduler_jobs = snapshot.scheduler_jobs.clamp(1, caps.scheduler_jobs.max(1));
    snapshot.decode_jobs = snapshot.decode_jobs.clamp(1, caps.decode_jobs.max(1));
    snapshot.sink_sessions = snapshot
        .sink_sessions
        .clamp(SINK_SESSIONS_MIN, caps.sink_sessions.max(SINK_SESSIONS_MIN));
    snapshot.upload_sessions = snapshot
        .upload_sessions
        .clamp(1, caps.upload_sessions.max(1));
    snapshot.multipart_parts = snapshot
        .multipart_parts
        .clamp(1, caps.multipart_parts.max(1));
    snapshot.catalog_operations = snapshot
        .catalog_operations
        .clamp(1, caps.catalog_operations.max(1));
    snapshot
}

fn same_limits(a: FlushBudgetSnapshot, b: FlushBudgetSnapshot) -> bool {
    a.scheduler_jobs == b.scheduler_jobs
        && a.decode_jobs == b.decode_jobs
        && a.sink_sessions == b.sink_sessions
        && a.upload_sessions == b.upload_sessions
        && a.multipart_parts == b.multipart_parts
        && a.catalog_operations == b.catalog_operations
}

fn finish_decision(
    current: FlushBudgetSnapshot,
    mut next: FlushBudgetSnapshot,
    reason: BudgetReason,
) -> FlushBudgetSnapshot {
    if same_limits(current, next) {
        return current;
    }
    next.generation = current.generation.saturating_add(1);
    next.reason = reason;
    next
}

fn multiplicative_backoff(snapshot: FlushBudgetSnapshot) -> FlushBudgetSnapshot {
    FlushBudgetSnapshot {
        scheduler_jobs: (snapshot.scheduler_jobs / 2).max(1),
        decode_jobs: (snapshot.decode_jobs / 2).max(1),
        sink_sessions: (snapshot.sink_sessions / 2).max(SINK_SESSIONS_MIN),
        upload_sessions: (snapshot.upload_sessions / 2).max(1),
        multipart_parts: (snapshot.multipart_parts / 2).max(1),
        catalog_operations: (snapshot.catalog_operations / 2).max(1),
        ..snapshot
    }
}

fn multiplicative_sink_upload_backoff(snapshot: FlushBudgetSnapshot) -> FlushBudgetSnapshot {
    FlushBudgetSnapshot {
        sink_sessions: (snapshot.sink_sessions / 2).max(SINK_SESSIONS_MIN),
        upload_sessions: (snapshot.upload_sessions / 2).max(1),
        multipart_parts: (snapshot.multipart_parts / 2).max(1),
        catalog_operations: (snapshot.catalog_operations / 2).max(1),
        ..snapshot
    }
}

fn additive_idle_decrease(snapshot: FlushBudgetSnapshot) -> FlushBudgetSnapshot {
    FlushBudgetSnapshot {
        scheduler_jobs: snapshot.scheduler_jobs.saturating_sub(1).max(1),
        decode_jobs: snapshot.decode_jobs.saturating_sub(1).max(1),
        sink_sessions: snapshot
            .sink_sessions
            .saturating_sub(1)
            .max(SINK_SESSIONS_MIN),
        upload_sessions: snapshot.upload_sessions.saturating_sub(1).max(1),
        multipart_parts: snapshot.multipart_parts.saturating_sub(1).max(1),
        catalog_operations: snapshot.catalog_operations.saturating_sub(1).max(1),
        ..snapshot
    }
}

fn ratio_at_least(value: u64, total: u64, percent: u64) -> bool {
    total > 0 && value.saturating_mul(100) >= total.saturating_mul(percent)
}

fn ratio_at_most(value: u64, total: u64, percent: u64) -> bool {
    total > 0 && value.saturating_mul(100) <= total.saturating_mul(percent)
}

/// Ingest-tick backlog for the flush tuner. Does not hydrate the planner.
///
/// A started compactor whose planner is still empty is backlog so Idle cannot
/// collapse the seeded compact width before hydrate. After load, force-reclaimable
/// WAL keeps that width. In-flight / ready counters short-circuit without the
/// index lock.
pub(crate) fn ingest_tick_has_backlog(
    compactor_started: bool,
    planner_loaded: bool,
    inflight_or_ready: bool,
    reclaimable: bool,
) -> bool {
    inflight_or_ready || (compactor_started && !planner_loaded) || (planner_loaded && reclaimable)
}

fn memory_healthy(signals: FlushBudgetSignals) -> bool {
    match (
        signals.available_memory_bytes,
        signals.process_rss_bytes,
        signals.total_memory_bytes,
    ) {
        (Some(available), Some(rss), Some(total)) => {
            ratio_at_least(available, total, 25) && ratio_at_most(rss, total, 60)
        }
        (Some(available), _, None) => available >= 2 * 1024 * 1024 * 1024,
        (_, Some(rss), Some(total)) => ratio_at_most(rss, total, 60),
        _ => false,
    }
}

fn load_healthy(signals: FlushBudgetSignals, caps: FlushBudgetCaps) -> bool {
    signals
        .run_queue
        .map(|load| load <= caps.num_cpus as f64 * 0.90)
        .unwrap_or(true)
}

fn retries_healthy(signals: FlushBudgetSignals) -> bool {
    signals.s3_retries == 0
        && signals.glue_retries == 0
        && signals.s3_retry_ema_x100 < RETRY_BACKOFF_X100
        && signals.glue_retry_ema_x100 < RETRY_BACKOFF_X100
}

fn wal_writer_pressured(signals: FlushBudgetSignals) -> bool {
    let queue_saturated = signals.wal_writer_capacity > 0
        && signals.wal_writer_pending.saturating_mul(2) >= signals.wal_writer_capacity;
    let latency_pressured = signals.wal_writer_pending > 0
        && (signals
            .wal_ack_avg_ms
            .is_some_and(|latency| latency >= HIGH_WAL_ACK_MS)
            || signals
                .wal_persist_avg_ms
                .is_some_and(|latency| latency >= HIGH_WAL_PERSIST_MS));
    queue_saturated || latency_pressured
}

/// WAL persist is falling behind. A full COPY admission queue is not pressure.
fn ingest_pressured(signals: FlushBudgetSignals) -> bool {
    wal_writer_pressured(signals)
}

fn classify_pressure(signals: FlushBudgetSignals, caps: FlushBudgetCaps) -> IngestPressureClass {
    if ingest_pressured(signals) {
        IngestPressureClass::Pressured
    } else if memory_healthy(signals) && load_healthy(signals, caps) && retries_healthy(signals) {
        IngestPressureClass::Quiet
    } else {
        IngestPressureClass::Neutral
    }
}

fn mark_backoff_cooldown(policy: &mut FlushBudgetPolicyState) {
    policy.quiet_streak = 0;
    policy.growth_cooldown_remaining = GROWTH_COOLDOWN_SAMPLES;
}

fn finish_with_policy(
    current: FlushBudgetSnapshot,
    next: FlushBudgetSnapshot,
    reason: BudgetReason,
    policy: FlushBudgetPolicyState,
) -> (FlushBudgetSnapshot, FlushBudgetPolicyState) {
    (finish_decision(current, next, reason), policy)
}

/// Leftover cores while ingest is busy; the whole machine on Drain, Paused, or idle ingest.
/// Dest I/O stays at machine caps. Missing signals never become synthetic zeroes.
pub fn compute_flush_budget(
    current: FlushBudgetSnapshot,
    caps: FlushBudgetCaps,
    signals: FlushBudgetSignals,
    mut policy: FlushBudgetPolicyState,
) -> (FlushBudgetSnapshot, FlushBudgetPolicyState) {
    let observed_backlog = signals.has_backlog;
    if observed_backlog {
        policy.backlog_grace_remaining = BACKLOG_GRACE_SAMPLES;
    } else if policy.backlog_grace_remaining > 0 {
        policy.backlog_grace_remaining = policy.backlog_grace_remaining.saturating_sub(1);
    }
    let effective_backlog = observed_backlog || policy.backlog_grace_remaining > 0;
    let using_backlog_grace = !observed_backlog && policy.backlog_grace_remaining > 0;

    let pressure = classify_pressure(signals, caps);
    let pressured = pressure == IngestPressureClass::Pressured;
    if pressured {
        policy.quiet_streak = 0;
    } else if pressure == IngestPressureClass::Quiet {
        policy.quiet_streak = policy
            .quiet_streak
            .saturating_add(1)
            .min(QUIET_SAMPLES_BEFORE_GROWTH);
    } else {
        policy.quiet_streak = 0;
    }

    let env_capped = cap_snapshot(current, caps);
    if !same_limits(current, env_capped) {
        return finish_with_policy(current, env_capped, BudgetReason::EnvironmentCaps, policy);
    }

    if let (Some(rss), Some(total)) = (signals.process_rss_bytes, signals.total_memory_bytes) {
        if ratio_at_least(rss, total, 75) {
            mark_backoff_cooldown(&mut policy);
            return finish_with_policy(
                current,
                multiplicative_backoff(current),
                BudgetReason::HighRss,
                policy,
            );
        }
    }
    if let (Some(available), Some(total)) =
        (signals.available_memory_bytes, signals.total_memory_bytes)
    {
        if ratio_at_most(available, total, 15) {
            mark_backoff_cooldown(&mut policy);
            return finish_with_policy(
                current,
                multiplicative_backoff(current),
                BudgetReason::LowAvailableMemory,
                policy,
            );
        }
    }
    if signals
        .run_queue
        .is_some_and(|load| load > caps.num_cpus as f64 * 1.25)
    {
        mark_backoff_cooldown(&mut policy);
        return finish_with_policy(
            current,
            multiplicative_backoff(current),
            BudgetReason::HighRunQueue,
            policy,
        );
    }
    if signals.s3_retries > 0 || signals.s3_retry_ema_x100 >= RETRY_BACKOFF_X100 {
        mark_backoff_cooldown(&mut policy);
        return finish_with_policy(
            current,
            multiplicative_backoff(current),
            BudgetReason::S3Retry,
            policy,
        );
    }
    if signals.glue_retries > 0 || signals.glue_retry_ema_x100 >= RETRY_BACKOFF_X100 {
        mark_backoff_cooldown(&mut policy);
        return finish_with_policy(
            current,
            multiplicative_backoff(current),
            BudgetReason::GlueThrottle,
            policy,
        );
    }
    if signals
        .upload_latency_ms
        .is_some_and(|latency| latency >= HIGH_UPLOAD_LATENCY_MS)
    {
        mark_backoff_cooldown(&mut policy);
        return finish_with_policy(
            current,
            multiplicative_backoff(current),
            BudgetReason::UploadLatency,
            policy,
        );
    }
    if signals
        .sink_commit_ms
        .is_some_and(|latency| latency >= HIGH_SINK_COMMIT_MS)
        && (signals
            .sink_permit_wait_ms
            .is_some_and(|wait| wait >= HIGH_SINK_WAIT_MS)
            || signals.runtime_sink_waiters > 0)
    {
        mark_backoff_cooldown(&mut policy);
        return finish_with_policy(
            current,
            multiplicative_backoff(current),
            BudgetReason::SinkContention,
            policy,
        );
    }
    if signals
        .oldest_sink_write_ms
        .is_some_and(|age| age >= HIGH_SINK_WRITE_AGE_MS)
    {
        mark_backoff_cooldown(&mut policy);
        return finish_with_policy(
            current,
            multiplicative_sink_upload_backoff(current),
            BudgetReason::SinkWriteAge,
            policy,
        );
    }

    if !effective_backlog && matches!(signals.mode(), FlushMode::Ingest) {
        return finish_with_policy(
            current,
            additive_idle_decrease(current),
            BudgetReason::Idle,
            policy,
        );
    }

    if policy.growth_cooldown_remaining > 0 {
        policy.growth_cooldown_remaining = policy.growth_cooldown_remaining.saturating_sub(1);
        if using_backlog_grace && current.reason != BudgetReason::BacklogGrace {
            let mut held = current;
            held.reason = BudgetReason::BacklogGrace;
            return (held, policy);
        }
        return (current, policy);
    }

    if pressured {
        let cpu = leftover_compact_jobs(signals, caps);
        let next = with_compact_width(current, caps, (cpu / 2).max(1));
        return finish_with_policy(current, next, BudgetReason::IngestPressure, policy);
    }

    let cpu = leftover_compact_jobs(signals, caps);
    let next = with_compact_width(current, caps, cpu);
    let reason = if matches!(signals.mode(), FlushMode::Drain | FlushMode::Paused)
        || signals.active_ingest == 0
    {
        BudgetReason::HealthyDrain
    } else {
        BudgetReason::OpportunisticHeadroom
    };
    finish_with_policy(current, next, reason, policy)
}

#[derive(Clone, Copy, Debug, Default)]
struct TelemetryTotals {
    s3_retries: u64,
    glue_retries: u64,
    uploads: u64,
    upload_latency_ns: u64,
    decode_acquires: u64,
    decode_wait_ns: u64,
    sink_acquires: u64,
    sink_wait_ns: u64,
    runtime_sink_acquires: u64,
    runtime_sink_wait_ns: u64,
    sink_commits: u64,
    sink_commit_ns: u64,
    source_bytes: u64,
    wal_write_bytes: u64,
}

impl TelemetryTotals {
    fn capture() -> Self {
        use crate::metrics::counters;
        Self {
            s3_retries: counters::S3_WAL_RETRIES_TOTAL.load(Ordering::Relaxed),
            glue_retries: counters::GLUE_RETRIES_TOTAL.load(Ordering::Relaxed),
            uploads: counters::UPLOADS_TOTAL.load(Ordering::Relaxed),
            upload_latency_ns: counters::UPLOAD_LATENCY_NS_TOTAL.load(Ordering::Relaxed),
            decode_acquires: counters::COMPACTION_DECODE_PERMIT_ACQUIRES_TOTAL
                .load(Ordering::Relaxed),
            decode_wait_ns: counters::COMPACTION_DECODE_PERMIT_WAIT_NS_TOTAL
                .load(Ordering::Relaxed),
            sink_acquires: counters::COMPACTION_SINK_PERMIT_ACQUIRES_TOTAL.load(Ordering::Relaxed),
            sink_wait_ns: counters::COMPACTION_SINK_PERMIT_WAIT_NS_TOTAL.load(Ordering::Relaxed),
            runtime_sink_acquires: counters::RUNTIME_SINK_POOL_ACQUIRES_TOTAL
                .load(Ordering::Relaxed),
            runtime_sink_wait_ns: counters::RUNTIME_SINK_POOL_ACQUIRE_WAIT_NS_TOTAL
                .load(Ordering::Relaxed),
            sink_commits: counters::SINK_APPLY_CALLS_TOTAL.load(Ordering::Relaxed),
            sink_commit_ns: counters::SINK_APPLY_DURATION_NS_TOTAL.load(Ordering::Relaxed),
            source_bytes: counters::SOURCE_BYTES_TOTAL.load(Ordering::Relaxed),
            wal_write_bytes: counters::WAL_WRITE_BYTES_TOTAL.load(Ordering::Relaxed),
        }
    }
}

struct FlushTunerState {
    initialized: bool,
    current: FlushBudgetSnapshot,
    caps: FlushBudgetCaps,
    previous: TelemetryTotals,
    last_tuned: Option<Instant>,
    s3_retry_ema_x100: u64,
    glue_retry_ema_x100: u64,
    policy: FlushBudgetPolicyState,
    last_pressure: IngestPressureClass,
}

impl Default for FlushTunerState {
    fn default() -> Self {
        Self {
            initialized: false,
            current: FlushBudgetSnapshot::default(),
            caps: FlushBudgetCaps::for_machine(2, None),
            previous: TelemetryTotals::default(),
            last_tuned: None,
            s3_retry_ema_x100: 0,
            glue_retry_ema_x100: 0,
            policy: FlushBudgetPolicyState::default(),
            last_pressure: IngestPressureClass::Neutral,
        }
    }
}

static FLUSH_TUNER: Lazy<Mutex<FlushTunerState>> =
    Lazy::new(|| Mutex::new(FlushTunerState::default()));

fn env_cap(name: &str, log_deprecation: bool) -> Option<usize> {
    let value = Config::getenv(name, "")
        .parse::<usize>()
        .ok()
        .filter(|value| *value > 0)?;
    if log_deprecation {
        warn!(
            "tune: {}={} is deprecated as a fixed concurrency; treating it as a hard upper bound",
            name, value
        );
    }
    Some(value)
}

fn min_env_caps(default: usize, names: &[&str], log_deprecation: bool) -> usize {
    names
        .iter()
        .filter_map(|name| env_cap(name, log_deprecation))
        .fold(default, usize::min)
        .max(1)
}

fn caps_from_env(
    num_cpus: usize,
    total_memory_bytes: Option<u64>,
    log_deprecation: bool,
) -> FlushBudgetCaps {
    let mut caps = FlushBudgetCaps::for_machine(num_cpus, total_memory_bytes);
    let wal_cap = min_env_caps(
        caps.scheduler_jobs,
        &[
            "WAL_COMPACTION_CONCURRENCY_MAX",
            "WAL_COMPACTION_CONCURRENCY",
        ],
        log_deprecation,
    );
    caps.scheduler_jobs = caps.scheduler_jobs.min(wal_cap);
    caps.decode_jobs = caps.decode_jobs.min(wal_cap);

    let upload_cap = min_env_caps(
        caps.upload_sessions,
        &["UPLOAD_CONCURRENCY_MAX", "UPLOAD_CONCURRENCY"],
        log_deprecation,
    );
    caps.upload_sessions = caps.upload_sessions.min(upload_cap);
    caps.multipart_parts = caps.multipart_parts.min(upload_cap);

    caps.catalog_operations = min_env_caps(
        caps.catalog_operations,
        &[
            "ATHENA_GLUE_CP_MAX",
            "ATHENA_GLUE_CONTROL_PLANE_CONCURRENCY",
        ],
        log_deprecation,
    )
    .min(32);
    caps
}

fn seed_budget(caps: FlushBudgetCaps) -> FlushBudgetSnapshot {
    let mut snapshot = FlushBudgetSnapshot {
        generation: 1,
        reason: BudgetReason::EnvironmentCaps,
        ..FlushBudgetSnapshot::default()
    };
    snapshot = with_compact_width(
        snapshot,
        caps,
        leftover_compact_jobs(
            FlushBudgetSignals {
                mode: Some(FlushMode::Ingest),
                active_ingest: 0,
                ..FlushBudgetSignals::default()
            },
            caps,
        ),
    );
    snapshot.generation = 1;
    snapshot.reason = BudgetReason::EnvironmentCaps;
    snapshot
}

fn publish_compatibility_mirrors(
    snapshot: FlushBudgetSnapshot,
    policy: FlushBudgetPolicyState,
    pressure: IngestPressureClass,
    source_bytes_per_sec: u64,
    wal_write_bytes_per_sec: u64,
) {
    use crate::metrics::counters;
    counters::WAL_COMPACTION_CONCURRENCY_TARGET.store(snapshot.scheduler_jobs, Ordering::Relaxed);
    counters::WAL_COMPACTIONS_PER_SINK_TARGET.store(snapshot.sink_sessions, Ordering::Relaxed);
    counters::RUNTIME_SINK_POOL_TARGET.store(snapshot.sink_sessions, Ordering::Relaxed);
    counters::UPLOAD_CONCURRENCY_TARGET.store(snapshot.upload_sessions, Ordering::Relaxed);
    counters::MULTIPART_PART_CONCURRENCY_TARGET.store(snapshot.multipart_parts, Ordering::Relaxed);
    counters::ATHENA_GLUE_CP_TARGET.store(snapshot.catalog_operations, Ordering::Relaxed);
    counters::FLUSH_BUDGET_GENERATION.store(snapshot.generation as usize, Ordering::Relaxed);
    counters::FLUSH_BUDGET_REASON_CODE.store(snapshot.reason.code(), Ordering::Relaxed);
    counters::FLUSH_BUDGET_PRESSURE_CLASS.store(pressure.code(), Ordering::Relaxed);
    counters::FLUSH_BUDGET_QUIET_STREAK.store(policy.quiet_streak as usize, Ordering::Relaxed);
    counters::FLUSH_BUDGET_GROWTH_COOLDOWN
        .store(policy.growth_cooldown_remaining as usize, Ordering::Relaxed);
    counters::FLUSH_BUDGET_BACKLOG_GRACE
        .store(policy.backlog_grace_remaining as usize, Ordering::Relaxed);
    counters::FLUSH_BUDGET_SOURCE_BYTES_PER_SEC.store(source_bytes_per_sec, Ordering::Relaxed);
    counters::FLUSH_BUDGET_WAL_WRITE_BYTES_PER_SEC
        .store(wal_write_bytes_per_sec, Ordering::Relaxed);
    crate::catalog_budget::set_process_catalog_operation_budget(snapshot.catalog_operations);
}

fn memory_signals() -> (Option<u64>, Option<u64>, Option<u64>) {
    let rss = memory_stats::memory_stats().map(|usage| usage.physical_mem as u64);
    #[cfg(target_os = "linux")]
    {
        let mut total = None;
        let mut available = None;
        if let Ok(contents) = std::fs::read_to_string("/proc/meminfo") {
            for line in contents.lines() {
                let mut parts = line.split_whitespace();
                match (parts.next(), parts.next()) {
                    (Some("MemTotal:"), Some(kib)) => {
                        total = kib.parse::<u64>().ok().map(|value| value * 1024);
                    }
                    (Some("MemAvailable:"), Some(kib)) => {
                        available = kib.parse::<u64>().ok().map(|value| value * 1024);
                    }
                    _ => {}
                }
            }
        }
        return (rss, total, available);
    }
    #[cfg(target_os = "macos")]
    {
        let mut total = 0_u64;
        let mut size = std::mem::size_of::<u64>();
        let name = b"hw.memsize\0";
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr().cast(),
                (&mut total as *mut u64).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        return (rss, (rc == 0 && total > 0).then_some(total), None);
    }
    #[allow(unreachable_code)]
    (rss, None, None)
}

fn run_queue() -> Option<f64> {
    #[cfg(unix)]
    {
        let mut loads = [0.0_f64; 3];
        let count = unsafe { libc::getloadavg(loads.as_mut_ptr(), loads.len() as i32) };
        return (count > 0).then_some(loads[0]);
    }
    #[allow(unreachable_code)]
    None
}

fn ema_x100(previous: u64, delta: u64) -> u64 {
    previous
        .saturating_mul(80)
        .saturating_add(delta.saturating_mul(100).saturating_mul(20))
        / 100
}

fn delta_average_ms(
    total_count: u64,
    previous_count: u64,
    total_ns: u64,
    previous_ns: u64,
) -> Option<u64> {
    let count = total_count.saturating_sub(previous_count);
    (count > 0).then(|| {
        total_ns
            .saturating_sub(previous_ns)
            .saturating_div(count)
            .saturating_div(1_000_000)
    })
}

/// Idempotently seed the measured budget and all compatibility mirrors.
pub fn apply_env_caps() {
    if FLUSH_TUNER
        .lock()
        .expect("flush tuner mutex poisoned")
        .initialized
    {
        return;
    }
    let num_cpus = num_cpus::get().max(2);
    let (_, total_memory_bytes, _) = memory_signals();
    let caps = caps_from_env(num_cpus, total_memory_bytes, true);
    let mut state = FLUSH_TUNER.lock().expect("flush tuner mutex poisoned");
    if state.initialized {
        return;
    }
    state.caps = caps;
    state.current = seed_budget(caps);
    state.previous = TelemetryTotals::capture();
    state.s3_retry_ema_x100 =
        crate::metrics::counters::S3_WAL_RETRY_EMA_X100.load(Ordering::Relaxed);
    state.glue_retry_ema_x100 =
        crate::metrics::counters::GLUE_RETRY_EMA_X100.load(Ordering::Relaxed);
    state.last_tuned = Some(Instant::now());
    state.initialized = true;
    publish_compatibility_mirrors(state.current, state.policy, state.last_pressure, 0, 0);
    info!(
        "flush_budget generation={} reason={} scheduler={} decode={} sink_sessions={} upload_sessions={} multipart_parts={} catalog={} leftover_cores={}",
        state.current.generation,
        state.current.reason.as_str(),
        state.current.scheduler_jobs,
        state.current.decode_jobs,
        state.current.sink_sessions,
        state.current.upload_sessions,
        state.current.multipart_parts,
        state.current.catalog_operations,
        leftover_compact_jobs(
            FlushBudgetSignals {
                mode: Some(FlushMode::Ingest),
                active_ingest: 0,
                ..FlushBudgetSignals::default()
            },
            state.caps,
        ),
    );
}

pub fn current_flush_budget() -> FlushBudgetSnapshot {
    FLUSH_TUNER
        .lock()
        .expect("flush tuner mutex poisoned")
        .current
}

/// Measure one interval and atomically publish one new budget generation.
///
/// Retry deltas bypass the one-second cadence so remote throttling backs off
/// promptly. Compact CPU width is leftover cores (or the whole machine when
/// ingest is idle / Drain / Paused), not an AIMD ramp.
pub fn update_flush_budget(
    has_backlog: bool,
    ingest_sample: Option<(usize, usize)>,
) -> FlushBudgetSnapshot {
    let mode = current_flush_mode();
    apply_env_caps();
    let totals = TelemetryTotals::capture();
    let now = Instant::now();
    let mut state = FLUSH_TUNER.lock().expect("flush tuner mutex poisoned");
    let s3_retries = totals.s3_retries.saturating_sub(state.previous.s3_retries);
    let glue_retries = totals
        .glue_retries
        .saturating_sub(state.previous.glue_retries);
    let urgent_retry = s3_retries > 0 || glue_retries > 0;
    if !urgent_retry
        && state
            .last_tuned
            .is_some_and(|last| now.saturating_duration_since(last) < TUNE_INTERVAL)
    {
        return state.current;
    }

    state.s3_retry_ema_x100 = ema_x100(state.s3_retry_ema_x100, s3_retries);
    state.glue_retry_ema_x100 = ema_x100(state.glue_retry_ema_x100, glue_retries);
    crate::metrics::counters::set_s3_wal_retry_ema_x100(state.s3_retry_ema_x100);
    crate::metrics::counters::set_glue_retry_ema_x100(state.glue_retry_ema_x100);

    let interval_secs = state
        .last_tuned
        .map(|last| now.saturating_duration_since(last).as_secs_f64().max(1.0))
        .unwrap_or(1.0);
    let source_bytes_per_sec = (totals
        .source_bytes
        .saturating_sub(state.previous.source_bytes) as f64
        / interval_secs) as u64;
    let wal_write_bytes_per_sec = (totals
        .wal_write_bytes
        .saturating_sub(state.previous.wal_write_bytes) as f64
        / interval_secs) as u64;

    let (rss, total_memory, available_memory) = memory_signals();
    let (active_ingest, queued_ingest) = ingest_sample.unwrap_or_else(|| {
        (
            crate::metrics::counters::ACTIVE_THREADS.load(Ordering::Relaxed),
            crate::metrics::counters::QUEUE_LENGTH.load(Ordering::Relaxed),
        )
    });
    let compaction_active =
        crate::metrics::counters::COMPACTION_ACTIVE_JOBS.load(Ordering::Relaxed);
    let compaction_sink_wait = delta_average_ms(
        totals.sink_acquires,
        state.previous.sink_acquires,
        totals.sink_wait_ns,
        state.previous.sink_wait_ns,
    );
    let runtime_sink_wait = delta_average_ms(
        totals.runtime_sink_acquires,
        state.previous.runtime_sink_acquires,
        totals.runtime_sink_wait_ns,
        state.previous.runtime_sink_wait_ns,
    );
    let wal_persist_avg_ms = {
        let avg = crate::buffer::wal_writer::persist_avg_ms();
        (avg > 0.0).then_some(avg.round() as u64)
    };
    let wal_ack_avg_ms = {
        let avg = crate::buffer::wal_writer::ack_avg_ms();
        (avg > 0.0).then_some(avg.round() as u64)
    };
    let signals = FlushBudgetSignals {
        mode: Some(mode),
        has_backlog,
        active_ingest,
        queued_ingest,
        scheduler_ready_depth: crate::metrics::counters::COMPACTION_PLANNER_READY_WORK_COUNT
            .load(Ordering::Relaxed),
        cpu_active_tasks: active_ingest.saturating_add(compaction_active),
        run_queue: run_queue(),
        process_rss_bytes: rss,
        total_memory_bytes: total_memory,
        available_memory_bytes: available_memory,
        decode_permit_wait_ms: delta_average_ms(
            totals.decode_acquires,
            state.previous.decode_acquires,
            totals.decode_wait_ns,
            state.previous.decode_wait_ns,
        ),
        sink_permit_wait_ms: match (compaction_sink_wait, runtime_sink_wait) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        },
        runtime_sink_waiters: crate::metrics::counters::RUNTIME_SINK_POOL_WAITER_COUNT
            .load(Ordering::Relaxed),
        uploads_in_flight: crate::metrics::counters::UPLOADS_IN_FLIGHT.load(Ordering::Relaxed),
        upload_latency_ms: delta_average_ms(
            totals.uploads,
            state.previous.uploads,
            totals.upload_latency_ns,
            state.previous.upload_latency_ns,
        ),
        sink_commit_ms: delta_average_ms(
            totals.sink_commits,
            state.previous.sink_commits,
            totals.sink_commit_ns,
            state.previous.sink_commit_ns,
        ),
        oldest_sink_write_ms: crate::buffer::compaction_progress::oldest_sink_write_age()
            .map(|age| u64::try_from(age.as_millis()).unwrap_or(u64::MAX)),
        s3_retries,
        s3_retry_ema_x100: state.s3_retry_ema_x100,
        glue_retries,
        glue_retry_ema_x100: state.glue_retry_ema_x100,
        wal_writer_pending: crate::buffer::wal_writer::pending_count(),
        wal_writer_capacity: crate::buffer::wal_writer::queue_capacity(),
        wal_persist_avg_ms,
        wal_ack_avg_ms,
        source_bytes_per_sec,
        wal_write_bytes_per_sec,
    };
    let pressure = classify_pressure(signals, state.caps);
    let previous = state.current;
    let (next, next_policy) = compute_flush_budget(previous, state.caps, signals, state.policy);
    state.policy = next_policy;
    state.last_pressure = pressure;
    state.previous = totals;
    state.last_tuned = Some(now);
    let limits_changed = !same_limits(previous, next);
    let reason_changed = previous.reason != next.reason;
    if limits_changed {
        state.current = next;
        publish_compatibility_mirrors(
            next,
            state.policy,
            pressure,
            source_bytes_per_sec,
            wal_write_bytes_per_sec,
        );
        info!(
            "flush_budget generation={} reason={} pressure={} mode={:?} scheduler={}->{} decode={}->{} sink_sessions={}->{} upload_sessions={}->{} multipart_parts={}->{} catalog={}->{} leftover_cores={} quiet_streak={} cooldown={} backlog_grace={} active_ingest={} queued_ingest={} ready={} cpu_active_tasks={} run_queue={:?} rss_bytes={:?} total_memory_bytes={:?} available_memory_bytes={:?} decode_wait_ms={:?} sink_wait_ms={:?} upload_latency_ms={:?} sink_commit_ms={:?} oldest_sink_write_ms={:?} wal_pending={} wal_ack_ms={:?} source_bps={} wal_write_bps={} s3_retries={} s3_retry_ema_x100={} glue_retries={} glue_retry_ema_x100={}",
            next.generation,
            next.reason.as_str(),
            pressure.as_str(),
            mode,
            previous.scheduler_jobs,
            next.scheduler_jobs,
            previous.decode_jobs,
            next.decode_jobs,
            previous.sink_sessions,
            next.sink_sessions,
            previous.upload_sessions,
            next.upload_sessions,
            previous.multipart_parts,
            next.multipart_parts,
            previous.catalog_operations,
            next.catalog_operations,
            leftover_compact_jobs(signals, state.caps),
            state.policy.quiet_streak,
            state.policy.growth_cooldown_remaining,
            state.policy.backlog_grace_remaining,
            signals.active_ingest,
            signals.queued_ingest,
            signals.scheduler_ready_depth,
            signals.cpu_active_tasks,
            signals.run_queue,
            signals.process_rss_bytes,
            signals.total_memory_bytes,
            signals.available_memory_bytes,
            signals.decode_permit_wait_ms,
            signals.sink_permit_wait_ms,
            signals.upload_latency_ms,
            signals.sink_commit_ms,
            signals.oldest_sink_write_ms,
            signals.wal_writer_pending,
            signals.wal_ack_avg_ms,
            source_bytes_per_sec,
            wal_write_bytes_per_sec,
            signals.s3_retries,
            signals.s3_retry_ema_x100,
            signals.glue_retries,
            signals.glue_retry_ema_x100,
        );
    } else {
        if reason_changed {
            state.current = next;
            crate::metrics::counters::FLUSH_BUDGET_REASON_CODE
                .store(next.reason.code(), Ordering::Relaxed);
            crate::metrics::counters::FLUSH_BUDGET_GENERATION
                .store(next.generation as usize, Ordering::Relaxed);
        }
        // Publish hysteresis telemetry without clobbering concurrency targets that
        // tests or operators may have overridden via the compatibility mirrors.
        use crate::metrics::counters;
        counters::FLUSH_BUDGET_PRESSURE_CLASS.store(pressure.code(), Ordering::Relaxed);
        counters::FLUSH_BUDGET_QUIET_STREAK
            .store(state.policy.quiet_streak as usize, Ordering::Relaxed);
        counters::FLUSH_BUDGET_GROWTH_COOLDOWN.store(
            state.policy.growth_cooldown_remaining as usize,
            Ordering::Relaxed,
        );
        counters::FLUSH_BUDGET_BACKLOG_GRACE.store(
            state.policy.backlog_grace_remaining as usize,
            Ordering::Relaxed,
        );
        counters::FLUSH_BUDGET_SOURCE_BYTES_PER_SEC.store(source_bytes_per_sec, Ordering::Relaxed);
        counters::FLUSH_BUDGET_WAL_WRITE_BYTES_PER_SEC
            .store(wal_write_bytes_per_sec, Ordering::Relaxed);
    }
    state.current
}

/// Inputs for chunk size computation
pub struct ChunkSizeInputs {
    pub current_chunk_size: usize,
    pub active_cores: usize,
    pub num_cpus: usize,
    pub queue_length: usize,
    pub max_queue_length: usize,
    pub avail_mem_mib_opt: Option<usize>,
    pub max_chunk_size: usize,
}

/// Compute the next optimal chunk size based on CPU saturation, queue occupancy and memory limits.
pub fn compute_optimal_chunk_size(inputs: &ChunkSizeInputs) -> usize {
    let optimal_chunk_size_min = 4_000_000usize;
    let mut adjustment_factor = 1.0;

    // Queue occupancy guidance
    let occupancy = if inputs.max_queue_length == 0 {
        0.0
    } else {
        (inputs.queue_length as f32) / (inputs.max_queue_length as f32)
    };
    if inputs.active_cores >= inputs.num_cpus && occupancy >= 0.9 {
        adjustment_factor = 1.1;
    } else if inputs.active_cores < inputs.num_cpus && occupancy < 0.8 {
        adjustment_factor = 0.9;
    }

    let mut next = (inputs.current_chunk_size as f64 * adjustment_factor) as usize;
    if next < optimal_chunk_size_min {
        next = optimal_chunk_size_min;
    }

    // Memory-based clamp
    let denom = (inputs.num_cpus * 2).max(2);
    if let Some(avail_mib) = inputs.avail_mem_mib_opt {
        let budget_bytes = ((avail_mib as usize).saturating_mul(1024 * 1024)) / 5; // 20%
        let dyn_cap = (budget_bytes / denom).max(optimal_chunk_size_min);
        let dyn_cap = std::cmp::min(dyn_cap, inputs.max_chunk_size);
        if next > dyn_cap {
            next = dyn_cap;
        }
    } else {
        if next > inputs.max_chunk_size {
            next = inputs.max_chunk_size;
        }
    }
    next
}

/// Update throughput history, compute trend, compute and return next chunk size.
/// Returns (optimal_chunk_size, throughput_trend_per_sec).
pub fn tune_chunk_size(
    current_chunk_size: usize,
    active_cores: usize,
    queue_length: usize,
    num_cpus: usize,
    max_queue_length: usize,
    current_throughput: u64,
    max_chunk_size: usize,
    avail_mem_mib_opt: Option<usize>,
    throughput_history: &mut VecDeque<(Instant, u64)>,
) -> (usize, f64) {
    let now = Instant::now();
    // Maintain history (last 10 samples)
    throughput_history.push_back((now, current_throughput));
    while throughput_history.len() > 10 {
        throughput_history.pop_front();
    }
    // Compute trend
    let trend = if throughput_history.len() < 2 {
        0.0
    } else {
        let oldest = throughput_history.front().unwrap();
        let newest = throughput_history.back().unwrap();
        throughput_trend_per_sec(
            oldest.0,
            newest.0,
            oldest.1,
            newest.1,
            MIN_THROUGHPUT_RATE_WINDOW,
        )
    };
    // Compute next size
    let inputs = ChunkSizeInputs {
        current_chunk_size,
        active_cores,
        num_cpus,
        queue_length,
        max_queue_length,
        avail_mem_mib_opt,
        max_chunk_size,
    };
    let next = compute_optimal_chunk_size(&inputs);
    (next, trend)
}

#[cfg(test)]
mod throughput_window_tests {
    use super::{
        rolling_rate_bytes_per_sec_for_elapsed, throughput_trend_per_sec_for_span,
        MIN_THROUGHPUT_RATE_WINDOW,
    };
    use std::time::Duration;

    #[test]
    fn rolling_rate_zero_when_elapsed_below_min() {
        assert_eq!(
            rolling_rate_bytes_per_sec_for_elapsed(
                Duration::from_millis(10),
                1_000_000_000,
                MIN_THROUGHPUT_RATE_WINDOW,
            ),
            0
        );
    }

    #[test]
    fn rolling_rate_matches_bytes_over_seconds_when_above_min() {
        assert_eq!(
            rolling_rate_bytes_per_sec_for_elapsed(
                Duration::from_secs(2),
                100,
                MIN_THROUGHPUT_RATE_WINDOW,
            ),
            50
        );
    }

    #[test]
    fn rolling_rate_nonzero_at_exact_min_window() {
        assert_eq!(
            rolling_rate_bytes_per_sec_for_elapsed(
                MIN_THROUGHPUT_RATE_WINDOW,
                10_000,
                MIN_THROUGHPUT_RATE_WINDOW,
            ),
            100_000
        );
    }

    #[test]
    fn trend_zero_when_span_below_min() {
        assert_eq!(
            throughput_trend_per_sec_for_span(
                Duration::from_micros(500),
                0,
                1_000_000_000_000,
                MIN_THROUGHPUT_RATE_WINDOW,
            ),
            0.0
        );
    }

    #[test]
    fn trend_is_delta_over_time_when_span_sufficient() {
        let t = throughput_trend_per_sec_for_span(
            Duration::from_millis(500),
            100,
            600,
            MIN_THROUGHPUT_RATE_WINDOW,
        );
        assert!((t - 1000.0).abs() < 1e-6);
    }
}

#[cfg(test)]
mod tuning_tests {
    use super::{
        caps_from_env, compute_flush_budget, ingest_tick_has_backlog, leftover_compact_jobs,
        BudgetReason, FlushBudgetCaps, FlushBudgetPolicyState, FlushBudgetSignals,
        FlushBudgetSnapshot, FlushMode, BACKLOG_GRACE_SAMPLES, GROWTH_COOLDOWN_SAMPLES,
    };
    use serial_test::serial;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn caps() -> FlushBudgetCaps {
        FlushBudgetCaps::for_machine(64, Some(128 * GIB))
    }

    fn caps16() -> FlushBudgetCaps {
        FlushBudgetCaps::for_machine(16, Some(128 * GIB))
    }

    fn current() -> FlushBudgetSnapshot {
        FlushBudgetSnapshot {
            scheduler_jobs: 8,
            decode_jobs: 8,
            sink_sessions: 8,
            upload_sessions: 8,
            multipart_parts: 4,
            catalog_operations: 4,
            generation: 10,
            reason: BudgetReason::Initial,
        }
    }

    fn current16() -> FlushBudgetSnapshot {
        FlushBudgetSnapshot {
            scheduler_jobs: 8,
            decode_jobs: 8,
            sink_sessions: 4,
            upload_sessions: 8,
            multipart_parts: 2,
            catalog_operations: 2,
            generation: 10,
            reason: BudgetReason::Initial,
        }
    }

    fn decide(
        current: FlushBudgetSnapshot,
        caps: FlushBudgetCaps,
        signals: FlushBudgetSignals,
    ) -> FlushBudgetSnapshot {
        compute_flush_budget(current, caps, signals, FlushBudgetPolicyState::default()).0
    }

    fn healthy_drain() -> FlushBudgetSignals {
        FlushBudgetSignals {
            mode: Some(FlushMode::Drain),
            has_backlog: true,
            scheduler_ready_depth: 32,
            cpu_active_tasks: 8,
            run_queue: Some(8.0),
            process_rss_bytes: Some(32 * GIB),
            total_memory_bytes: Some(128 * GIB),
            available_memory_bytes: Some(80 * GIB),
            ..FlushBudgetSignals::default()
        }
    }

    fn quiet_ingest() -> FlushBudgetSignals {
        FlushBudgetSignals {
            mode: Some(FlushMode::Ingest),
            has_backlog: true,
            active_ingest: 1,
            queued_ingest: 0,
            scheduler_ready_depth: 32,
            cpu_active_tasks: 9,
            run_queue: Some(8.0),
            process_rss_bytes: Some(32 * GIB),
            total_memory_bytes: Some(128 * GIB),
            available_memory_bytes: Some(80 * GIB),
            ..FlushBudgetSignals::default()
        }
    }

    #[test]
    fn copy_full_queue_is_not_ingest_pressure() {
        let caps = caps16();
        let signals = FlushBudgetSignals {
            mode: Some(FlushMode::Ingest),
            has_backlog: true,
            active_ingest: 16,
            queued_ingest: 16,
            scheduler_ready_depth: 2490,
            cpu_active_tasks: 16,
            run_queue: Some(8.0),
            process_rss_bytes: Some(24 * GIB),
            total_memory_bytes: Some(128 * GIB),
            available_memory_bytes: Some(96 * GIB),
            ..FlushBudgetSignals::default()
        };
        let next = decide(current16(), caps, signals);
        assert_eq!(next.scheduler_jobs, 1);
        assert_eq!(next.decode_jobs, 1);
        assert_eq!(next.upload_sessions, caps.upload_sessions);
        assert_eq!(next.multipart_parts, caps.multipart_parts);
        assert_eq!(next.sink_sessions, caps.sink_sessions);
        assert_ne!(next.reason, BudgetReason::IngestPressure);
        assert_eq!(leftover_compact_jobs(signals, caps), 1);
    }

    #[test]
    fn leftover_cores_are_immediate_compact_width() {
        let caps = caps16();
        let signals = FlushBudgetSignals {
            mode: Some(FlushMode::Ingest),
            has_backlog: true,
            active_ingest: 2,
            queued_ingest: 16,
            scheduler_ready_depth: 2490,
            cpu_active_tasks: 2,
            run_queue: Some(8.0),
            process_rss_bytes: Some(24 * GIB),
            total_memory_bytes: Some(128 * GIB),
            available_memory_bytes: Some(96 * GIB),
            ..FlushBudgetSignals::default()
        };
        let next = decide(current16(), caps, signals);
        assert_eq!(next.scheduler_jobs, 14);
        assert_eq!(next.decode_jobs, 14);
        assert_eq!(next.multipart_parts, caps.multipart_parts);
        assert_eq!(next.upload_sessions, caps.upload_sessions);
        assert_eq!(next.reason, BudgetReason::OpportunisticHeadroom);
    }

    #[test]
    fn ingest_tick_has_backlog_truth_table() {
        assert!(!ingest_tick_has_backlog(false, false, false, false));
        assert!(ingest_tick_has_backlog(true, false, false, false));
        assert!(ingest_tick_has_backlog(false, true, false, true));
        assert!(!ingest_tick_has_backlog(false, true, false, false));
        assert!(ingest_tick_has_backlog(false, false, true, false));
        assert!(ingest_tick_has_backlog(true, true, true, false));
    }

    fn seeded() -> FlushBudgetSnapshot {
        FlushBudgetSnapshot {
            scheduler_jobs: 2,
            decode_jobs: 2,
            sink_sessions: 2,
            upload_sessions: 4,
            multipart_parts: 2,
            catalog_operations: 2,
            generation: 1,
            reason: BudgetReason::EnvironmentCaps,
        }
    }

    fn ingest_idle_signals(has_backlog: bool) -> FlushBudgetSignals {
        FlushBudgetSignals {
            mode: Some(FlushMode::Ingest),
            has_backlog,
            active_ingest: 1,
            queued_ingest: 0,
            scheduler_ready_depth: 0,
            cpu_active_tasks: 1,
            run_queue: Some(8.0),
            process_rss_bytes: Some(32 * GIB),
            total_memory_bytes: Some(128 * GIB),
            available_memory_bytes: Some(80 * GIB),
            ..FlushBudgetSignals::default()
        }
    }

    #[test]
    fn ingest_tick_without_backlog_idles_seeded_scheduler() {
        let next = decide(seeded(), caps(), ingest_idle_signals(false));
        assert_eq!(next.scheduler_jobs, 1);
        assert_eq!(next.reason, BudgetReason::Idle);
    }

    #[test]
    fn ingest_tick_with_unhydrated_compactor_uses_leftover_not_idle() {
        let has_backlog = ingest_tick_has_backlog(true, false, false, false);
        let signals = ingest_idle_signals(has_backlog);
        let caps = caps();
        let next = decide(seeded(), caps, signals);
        assert_eq!(next.scheduler_jobs, leftover_compact_jobs(signals, caps));
        assert_ne!(next.reason, BudgetReason::Idle);
    }

    #[test]
    fn drain_takes_the_machine_in_one_tick() {
        let caps = caps();
        let next = decide(current(), caps, healthy_drain());
        assert_eq!(next.scheduler_jobs, caps.scheduler_jobs);
        assert_eq!(next.decode_jobs, caps.decode_jobs);
        assert_eq!(next.sink_sessions, caps.sink_sessions);
        assert_eq!(next.upload_sessions, caps.upload_sessions);
        assert_eq!(next.multipart_parts, caps.multipart_parts);
        assert_eq!(next.reason, BudgetReason::HealthyDrain);
    }

    #[test]
    fn idle_ingest_with_backlog_takes_the_machine() {
        let caps = caps16();
        let mut signals = FlushBudgetSignals {
            mode: Some(FlushMode::Ingest),
            has_backlog: true,
            active_ingest: 0,
            queued_ingest: 0,
            scheduler_ready_depth: 2490,
            cpu_active_tasks: 0,
            run_queue: Some(1.0),
            process_rss_bytes: Some(24 * GIB),
            total_memory_bytes: Some(128 * GIB),
            available_memory_bytes: Some(96 * GIB),
            ..FlushBudgetSignals::default()
        };
        let next = decide(current16(), caps, signals);
        assert_eq!(next.scheduler_jobs, caps.scheduler_jobs);
        assert_eq!(next.decode_jobs, caps.decode_jobs);
        assert_eq!(next.reason, BudgetReason::HealthyDrain);
        signals.mode = Some(FlushMode::Drain);
        signals.active_ingest = 8;
        let drained = decide(current16(), caps, signals);
        assert_eq!(drained.scheduler_jobs, caps.scheduler_jobs);
        assert_eq!(drained.decode_jobs, caps.decode_jobs);
    }

    #[test]
    fn quiet_ingest_with_backlog_uses_leftover_cores() {
        let before = current();
        let caps = caps();
        let signals = quiet_ingest();
        let next = decide(before, caps, signals);
        assert_eq!(next.scheduler_jobs, leftover_compact_jobs(signals, caps));
        assert_eq!(next.sink_sessions, caps.sink_sessions);
        assert_eq!(next.reason, BudgetReason::OpportunisticHeadroom);
    }

    #[test]
    fn queued_ingest_does_not_pin_compact_or_halve_uploads() {
        let caps = caps();
        let grown = FlushBudgetSnapshot {
            scheduler_jobs: 16,
            decode_jobs: 16,
            sink_sessions: 8,
            upload_sessions: 16,
            ..current()
        };
        let signals = FlushBudgetSignals {
            mode: Some(FlushMode::Ingest),
            has_backlog: true,
            active_ingest: 1,
            queued_ingest: 3,
            scheduler_ready_depth: 32,
            run_queue: Some(8.0),
            process_rss_bytes: Some(24 * GIB),
            total_memory_bytes: Some(128 * GIB),
            available_memory_bytes: Some(96 * GIB),
            ..FlushBudgetSignals::default()
        };
        let next = decide(grown, caps, signals);
        assert_eq!(next.scheduler_jobs, leftover_compact_jobs(signals, caps));
        assert_eq!(next.upload_sessions, caps.upload_sessions);
        assert_eq!(next.multipart_parts, caps.multipart_parts);
        assert_ne!(next.reason, BudgetReason::IngestPressure);
    }

    #[test]
    fn wal_writer_pressure_shrinks_cpu_compact_not_upload_pool() {
        let caps = caps();
        let before = current();
        let mut signals = quiet_ingest();
        signals.wal_writer_capacity = 8;
        signals.wal_writer_pending = 8;
        signals.wal_ack_avg_ms = Some(super::HIGH_WAL_ACK_MS);
        let next = decide(before, caps, signals);
        assert_eq!(next.reason, BudgetReason::IngestPressure);
        let leftover = leftover_compact_jobs(signals, caps);
        assert_eq!(next.scheduler_jobs, (leftover / 2).max(1));
        assert_eq!(
            next.decode_jobs,
            (leftover / 2).max(1).min(caps.decode_jobs)
        );
        assert_eq!(next.upload_sessions, caps.upload_sessions);
        assert_eq!(next.multipart_parts, caps.multipart_parts);
        assert_eq!(next.sink_sessions, caps.sink_sessions);
        assert_eq!(next.catalog_operations, caps.catalog_operations);
    }

    #[test]
    fn s3_retry_beats_wal_pressure_and_does_not_restore_dest_caps() {
        let before = current();
        let mut signals = quiet_ingest();
        signals.wal_writer_capacity = 8;
        signals.wal_writer_pending = 8;
        signals.s3_retries = 1;
        let next = decide(before, caps(), signals);
        assert_eq!(next.reason, BudgetReason::S3Retry);
        assert_eq!(next.scheduler_jobs, (before.scheduler_jobs / 2).max(1));
        assert_eq!(next.upload_sessions, (before.upload_sessions / 2).max(1));
        assert_ne!(next.upload_sessions, caps().upload_sessions);
    }

    #[test]
    fn cooldown_after_s3_holds_dest_even_when_wal_is_pressured() {
        let caps = caps();
        let quiet = quiet_ingest();
        let mut retried = quiet;
        retried.s3_retries = 1;
        let (backed, policy) =
            compute_flush_budget(current(), caps, retried, FlushBudgetPolicyState::default());
        assert_eq!(backed.reason, BudgetReason::S3Retry);
        let mut wal = quiet;
        wal.wal_writer_capacity = 8;
        wal.wal_writer_pending = 8;
        let (held, _) = compute_flush_budget(backed, caps, wal, policy);
        assert_eq!(held.upload_sessions, backed.upload_sessions);
        assert_eq!(held.scheduler_jobs, backed.scheduler_jobs);
        assert_ne!(held.reason, BudgetReason::IngestPressure);
    }

    #[test]
    fn drain_without_backlog_takes_the_machine_not_idle() {
        let caps = caps();
        let mut signals = healthy_drain();
        signals.has_backlog = false;
        signals.scheduler_ready_depth = 0;
        let next = decide(current(), caps, signals);
        assert_eq!(next.scheduler_jobs, caps.scheduler_jobs);
        assert_eq!(next.reason, BudgetReason::HealthyDrain);
        assert_ne!(next.reason, BudgetReason::Idle);
    }

    #[test]
    fn paused_takes_the_machine_in_one_tick() {
        let caps = caps();
        let mut signals = healthy_drain();
        signals.mode = Some(FlushMode::Paused);
        signals.active_ingest = 8;
        let next = decide(current(), caps, signals);
        assert_eq!(next.scheduler_jobs, caps.scheduler_jobs);
        assert_eq!(next.decode_jobs, caps.decode_jobs);
        assert_eq!(next.reason, BudgetReason::HealthyDrain);
    }

    #[test]
    fn leftover_occupancy_without_run_queue_keeps_leftover_width() {
        let caps = caps16();
        let signals = FlushBudgetSignals {
            mode: Some(FlushMode::Ingest),
            has_backlog: true,
            active_ingest: 2,
            scheduler_ready_depth: 2490,
            cpu_active_tasks: 16,
            run_queue: None,
            process_rss_bytes: Some(24 * GIB),
            total_memory_bytes: Some(128 * GIB),
            available_memory_bytes: Some(96 * GIB),
            ..FlushBudgetSignals::default()
        };
        let next = decide(current16(), caps, signals);
        assert_eq!(next.scheduler_jobs, 14);
        assert_eq!(next.decode_jobs, 14);
        assert_eq!(next.reason, BudgetReason::OpportunisticHeadroom);
    }

    #[test]
    fn drain_in_rss_dead_band_still_takes_leftover_width() {
        let caps = caps();
        let mut signals = healthy_drain();
        signals.process_rss_bytes = Some(90 * GIB);
        signals.available_memory_bytes = Some(38 * GIB);
        let next = decide(current(), caps, signals);
        assert_eq!(next.scheduler_jobs, caps.scheduler_jobs);
        assert_eq!(next.reason, BudgetReason::HealthyDrain);
        assert_ne!(next.reason, BudgetReason::HighRss);
    }

    #[test]
    fn high_rss_backs_off_multiplicatively() {
        let mut signals = healthy_drain();
        signals.process_rss_bytes = Some(100 * GIB);
        let next = decide(current(), caps(), signals);
        assert_eq!(next.scheduler_jobs, 4);
        assert_eq!(next.decode_jobs, 4);
        assert_eq!(next.sink_sessions, 4);
        assert_eq!(next.reason, BudgetReason::HighRss);
    }

    #[test]
    fn high_run_queue_backs_off_multiplicatively() {
        let mut signals = healthy_drain();
        signals.run_queue = Some(96.0);
        let next = decide(current(), caps(), signals);
        assert_eq!(next.scheduler_jobs, 4);
        assert_eq!(next.reason, BudgetReason::HighRunQueue);
    }

    #[test]
    fn high_task_count_with_healthy_run_queue_does_not_back_off() {
        let before = current();
        let mut signals = healthy_drain();
        signals.cpu_active_tasks = 128;
        signals.run_queue = Some(8.0);
        let caps = caps();
        let next = decide(before, caps, signals);
        assert_eq!(next.reason, BudgetReason::HealthyDrain);
        assert_eq!(next.scheduler_jobs, caps.scheduler_jobs);
        assert_eq!(next.sink_sessions, caps.sink_sessions);
    }

    #[test]
    fn high_task_count_without_run_queue_takes_machine_on_drain() {
        let mut signals = healthy_drain();
        signals.cpu_active_tasks = 64;
        signals.run_queue = None;
        let caps = caps();
        let next = decide(current(), caps, signals);
        assert_eq!(next.scheduler_jobs, caps.scheduler_jobs);
        assert_eq!(next.reason, BudgetReason::HealthyDrain);
    }

    #[test]
    fn flush_mode_paused_wins_over_drain() {
        assert_eq!(super::flush_mode(true, true), FlushMode::Paused);
        assert_eq!(super::flush_mode(true, false), FlushMode::Paused);
        assert_eq!(super::flush_mode(false, true), FlushMode::Drain);
        assert_eq!(super::flush_mode(false, false), FlushMode::Ingest);
    }

    #[test]
    #[serial]
    fn current_flush_mode_follows_drain_flag() {
        super::set_flush_drain(false);
        crate::set_data_dir_ingest_paused(false);
        assert_eq!(super::current_flush_mode(), FlushMode::Ingest);
        super::set_flush_drain(true);
        assert_eq!(super::current_flush_mode(), FlushMode::Drain);
        super::set_flush_drain(false);
        assert_eq!(super::current_flush_mode(), FlushMode::Ingest);
    }

    #[test]
    fn s3_retry_backs_off_all_flush_stages() {
        let mut signals = healthy_drain();
        signals.s3_retries = 1;
        let next = decide(current(), caps(), signals);
        assert_eq!(next.scheduler_jobs, 4);
        assert_eq!(next.multipart_parts, 2);
        assert_eq!(next.reason, BudgetReason::S3Retry);
    }

    #[test]
    fn glue_retry_backs_off_catalog_and_producers() {
        let mut signals = healthy_drain();
        signals.glue_retry_ema_x100 = 50;
        let next = decide(current(), caps(), signals);
        assert_eq!(next.catalog_operations, 2);
        assert_eq!(next.scheduler_jobs, 4);
        assert_eq!(next.reason, BudgetReason::GlueThrottle);
    }

    #[test]
    fn upload_latency_and_sink_contention_still_back_off() {
        let mut upload = healthy_drain();
        upload.upload_latency_ms = Some(30_000);
        assert_eq!(
            decide(current(), caps(), upload).reason,
            BudgetReason::UploadLatency
        );

        let mut sink = healthy_drain();
        sink.sink_commit_ms = Some(60_000);
        sink.sink_permit_wait_ms = Some(1_000);
        assert_eq!(
            decide(current(), caps(), sink).reason,
            BudgetReason::SinkContention
        );
    }

    #[test]
    fn old_in_flight_sink_write_halves_sink_and_upload_sessions() {
        let before = current();
        let mut signals = healthy_drain();
        signals.oldest_sink_write_ms = Some(super::HIGH_SINK_WRITE_AGE_MS);
        let next = decide(before, caps(), signals);
        assert_eq!(next.reason, BudgetReason::SinkWriteAge);
        assert_eq!(
            next.sink_sessions,
            (before.sink_sessions / 2).max(super::SINK_SESSIONS_MIN)
        );
        assert_eq!(next.upload_sessions, (before.upload_sessions / 2).max(1));
        assert_eq!(next.scheduler_jobs, before.scheduler_jobs);

        signals.oldest_sink_write_ms = Some(super::HIGH_SINK_WRITE_AGE_MS - 1);
        assert_eq!(
            decide(before, caps(), signals).reason,
            BudgetReason::HealthyDrain
        );
        assert_eq!(
            decide(before, caps(), signals).scheduler_jobs,
            caps().scheduler_jobs
        );
    }

    #[test]
    fn backlog_grace_prevents_idle_oscillation() {
        let grown = FlushBudgetSnapshot {
            scheduler_jobs: 3,
            decode_jobs: 3,
            sink_sessions: 3,
            upload_sessions: 3,
            multipart_parts: 2,
            catalog_operations: 2,
            ..current()
        };
        let policy = FlushBudgetPolicyState::primed_for_growth();
        let with_backlog = quiet_ingest();
        let (held, policy) = compute_flush_budget(grown, caps(), with_backlog, policy);
        assert!(held.scheduler_jobs >= grown.scheduler_jobs);

        let mut empty = quiet_ingest();
        empty.has_backlog = false;
        empty.scheduler_ready_depth = 0;
        let (next, policy) = compute_flush_budget(held, caps(), empty, policy);
        assert_eq!(next.scheduler_jobs, held.scheduler_jobs);
        assert!(policy.backlog_grace_remaining > 0);
        assert_ne!(next.reason, BudgetReason::Idle);

        let policy = FlushBudgetPolicyState {
            backlog_grace_remaining: 0,
            ..FlushBudgetPolicyState::default()
        };
        let (idled, _) = compute_flush_budget(held, caps(), empty, policy);
        assert_eq!(idled.reason, BudgetReason::Idle);
        assert_eq!(
            idled.scheduler_jobs,
            held.scheduler_jobs.saturating_sub(1).max(1)
        );
        let _ = BACKLOG_GRACE_SAMPLES;
    }

    #[test]
    fn cooldown_holds_after_s3_retry_then_leftover_width_returns() {
        let caps = caps();
        let mut current = current();
        let quiet = quiet_ingest();
        let (grown, policy) =
            compute_flush_budget(current, caps, quiet, FlushBudgetPolicyState::default());
        assert_eq!(grown.reason, BudgetReason::OpportunisticHeadroom);
        current = grown;

        let mut retried = quiet;
        retried.s3_retries = 1;
        let (backed, mut policy) = compute_flush_budget(current, caps, retried, policy);
        assert_eq!(backed.reason, BudgetReason::S3Retry);
        assert_eq!(policy.growth_cooldown_remaining, GROWTH_COOLDOWN_SAMPLES);
        current = backed;

        for _ in 0..GROWTH_COOLDOWN_SAMPLES {
            let (next, next_policy) = compute_flush_budget(current, caps, quiet, policy);
            assert!(
                next.scheduler_jobs <= current.scheduler_jobs,
                "cooldown must not grow"
            );
            current = next;
            policy = next_policy;
        }
        assert_eq!(policy.growth_cooldown_remaining, 0);
        let (regrown, _) = compute_flush_budget(current, caps, quiet, policy);
        assert_eq!(regrown.scheduler_jobs, leftover_compact_jobs(quiet, caps));
        assert_eq!(regrown.reason, BudgetReason::OpportunisticHeadroom);
    }

    struct EnvGuard {
        values: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvGuard {
        fn clear(names: &[&'static str]) -> Self {
            let values = names
                .iter()
                .map(|name| {
                    let old = std::env::var_os(name);
                    std::env::remove_var(name);
                    (*name, old)
                })
                .collect();
            Self { values }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, value) in self.values.drain(..) {
                if let Some(value) = value {
                    std::env::set_var(name, value);
                } else {
                    std::env::remove_var(name);
                }
            }
        }
    }

    #[test]
    #[serial]
    fn caps_from_env_mins_scheduler_upload_and_catalog() {
        const NAMES: &[&str] = &[
            "WAL_COMPACTION_CONCURRENCY_MAX",
            "WAL_COMPACTION_CONCURRENCY",
            "UPLOAD_CONCURRENCY_MAX",
            "UPLOAD_CONCURRENCY",
            "ATHENA_GLUE_CP_MAX",
            "ATHENA_GLUE_CONTROL_PLANE_CONCURRENCY",
        ];
        let _guard = EnvGuard::clear(NAMES);
        std::env::set_var("WAL_COMPACTION_CONCURRENCY_MAX", "9");
        std::env::set_var("WAL_COMPACTION_CONCURRENCY", "7");
        std::env::set_var("UPLOAD_CONCURRENCY_MAX", "10");
        std::env::set_var("UPLOAD_CONCURRENCY", "6");
        std::env::set_var("ATHENA_GLUE_CP_MAX", "5");
        std::env::set_var("ATHENA_GLUE_CONTROL_PLANE_CONCURRENCY", "3");

        let caps = caps_from_env(64, Some(128 * GIB), false);
        assert_eq!(caps.scheduler_jobs, 7);
        assert_eq!(caps.decode_jobs, 7);
        assert_eq!(caps.sink_sessions, 16);
        assert_eq!(caps.upload_sessions, 6);
        assert_eq!(caps.multipart_parts, 6);
        assert_eq!(caps.catalog_operations, 3);
        let caps_fn = include_str!("tuner.rs")
            .split("fn caps_from_env")
            .nth(1)
            .expect("caps_from_env")
            .split("fn seed_budget")
            .next()
            .expect("seed_budget");
        assert!(!caps_fn.contains("WAL_COMPACTIONS_PER_SINK"));
        assert!(!caps_fn.contains("RUNTIME_SINK"));
        let publish = include_str!("tuner.rs")
            .split("fn publish_compatibility_mirrors")
            .nth(1)
            .expect("publish_compatibility_mirrors")
            .split("fn memory_signals")
            .next()
            .expect("memory_signals");
        assert!(
            publish.contains("set_process_catalog_operation_budget(snapshot.catalog_operations)")
        );
    }

    #[test]
    fn drain_does_not_aimd_toward_full_width() {
        let caps = caps();
        let next = decide(current(), caps, healthy_drain());
        assert_eq!(next.scheduler_jobs, caps.scheduler_jobs);
        assert_eq!(next.decode_jobs, caps.decode_jobs);
        assert_eq!(next.upload_sessions, caps.upload_sessions);
        assert_eq!(next.multipart_parts, caps.multipart_parts);
    }

    #[test]
    fn backoff_honours_absolute_minima() {
        let minimum = FlushBudgetSnapshot {
            scheduler_jobs: 1,
            decode_jobs: 1,
            sink_sessions: super::SINK_SESSIONS_MIN,
            upload_sessions: 1,
            multipart_parts: 1,
            catalog_operations: 1,
            ..current()
        };
        let mut signals = healthy_drain();
        signals.s3_retries = 1;
        assert_eq!(decide(minimum, caps(), signals), minimum);
    }

    #[test]
    fn published_sink_sessions_never_drop_below_floor() {
        let caps = caps();
        let at_floor = FlushBudgetSnapshot {
            sink_sessions: super::SINK_SESSIONS_MIN,
            ..current()
        };
        let mut signals = healthy_drain();
        signals.oldest_sink_write_ms = Some(super::HIGH_SINK_WRITE_AGE_MS);
        let next = decide(at_floor, caps, signals);
        assert_eq!(next.sink_sessions, super::SINK_SESSIONS_MIN);

        let below = FlushBudgetSnapshot {
            sink_sessions: 1,
            ..current()
        };
        assert_eq!(
            super::cap_snapshot(below, caps).sink_sessions,
            super::SINK_SESSIONS_MIN
        );
        assert_eq!(
            super::multiplicative_backoff(at_floor).sink_sessions,
            super::SINK_SESSIONS_MIN
        );
        assert_eq!(
            super::additive_idle_decrease(at_floor).sink_sessions,
            super::SINK_SESSIONS_MIN
        );
    }

    #[test]
    fn four_vcpu_16_gib_uses_four_multipart_parts() {
        let caps = FlushBudgetCaps::for_machine(4, Some(16 * GIB));
        assert_eq!(caps.multipart_parts, 4);
        assert_eq!(caps.sink_sessions, 8);
        let eight = FlushBudgetCaps::for_machine(8, Some(32 * GIB));
        assert_eq!(eight.multipart_parts, 8);
        assert_eq!(eight.sink_sessions, 16);
        let small = FlushBudgetCaps::for_machine(2, Some(8 * GIB));
        assert_eq!(small.multipart_parts, 2);
        assert_eq!(small.sink_sessions, 4);
        let unknown_memory = FlushBudgetCaps::for_machine(8, None);
        assert_eq!(unknown_memory.sink_sessions, 2);
        let caps_src = include_str!("tuner.rs")
            .split("fn for_machine")
            .nth(1)
            .expect("for_machine")
            .split("let upload_sessions")
            .next()
            .expect("upload_sessions");
        assert!(caps_src.contains("SINK_SESSIONS_MIN"));
        assert!(!caps_src.contains("unwrap_or(4)"));
    }

    #[test]
    fn reference_64_core_128_gib_caps_are_bounded() {
        let caps = caps();
        assert_eq!(caps.num_cpus, 64);
        assert_eq!(caps.scheduler_jobs, 128);
        assert_eq!(caps.decode_jobs, 64);
        assert_eq!(caps.sink_sessions, 16);
        assert_eq!(caps.upload_sessions, 128);
        assert_eq!(caps.multipart_parts, 8);
        assert_eq!(caps.catalog_operations, 8);
    }

    #[test]
    fn seed_budget_starts_at_machine_width() {
        let caps = caps();
        let seed = super::seed_budget(caps);
        assert_eq!(seed.scheduler_jobs, caps.scheduler_jobs);
        assert_eq!(seed.decode_jobs, caps.decode_jobs);
        assert_eq!(seed.upload_sessions, caps.upload_sessions);
        assert_eq!(seed.reason, BudgetReason::EnvironmentCaps);
    }
}
