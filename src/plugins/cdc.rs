use crate::serdes::output_format::OutputFormat;
use serde_derive::{Deserialize, Serialize};
use skippr_lease::PipelineKey;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, RwLock};

#[derive(Clone, Debug, Default)]
pub struct CdcContracts {
    pub default: Option<NamespaceContract>,
    pub namespaces: BTreeMap<String, NamespaceContract>,
}

impl CdcContracts {
    pub fn for_namespace(&self, ns: &str) -> Option<NamespaceContract> {
        self.namespaces.get(ns).cloned().or_else(|| {
            self.default.clone().map(|mut contract| {
                contract.namespace = ns.to_string();
                contract
            })
        })
    }

    pub fn is_empty(&self) -> bool {
        self.default.is_none() && self.namespaces.is_empty()
    }
}

fn keys_contract(namespace: String, business_key_columns: Vec<String>) -> NamespaceContract {
    NamespaceContract {
        namespace,
        business_key_columns,
        effective_guarantee: EffectiveGuarantee::CdcEncoded,
        order_token_semantics: OrderTokenSemantics::SourceDefined,
        null_key_policy: NullKeyPolicy::Reject,
        requires_skippr_system_columns: true,
    }
}

/// The only business-key resolver. Named empty keys use source columns, else default.
pub fn resolve_business_keys(
    default_keys: &[String],
    named: &BTreeMap<String, Vec<String>>,
    source_key_columns: &HashMap<String, Vec<String>>,
) -> CdcContracts {
    let default = if default_keys.is_empty() {
        None
    } else {
        Some(keys_contract(String::new(), default_keys.to_vec()))
    };
    let mut namespaces = BTreeMap::new();
    for (namespace, yaml_keys) in named {
        let keys = if yaml_keys.is_empty() {
            source_key_columns
                .get(namespace)
                .cloned()
                .unwrap_or_else(|| default_keys.to_vec())
        } else {
            yaml_keys.clone()
        };
        if keys.is_empty() {
            continue;
        }
        namespaces.insert(namespace.clone(), keys_contract(namespace.clone(), keys));
    }
    CdcContracts {
        default,
        namespaces,
    }
}

#[derive(Debug)]
pub enum CdcMapError {
    Poisoned,
    EmptyContracts,
}

impl fmt::Display for CdcMapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Poisoned => write!(f, "CDC contract map lock poisoned"),
            Self::EmptyContracts => write!(
                f,
                "CDC pipeline has no business keys after resolve_contracts"
            ),
        }
    }
}

impl std::error::Error for CdcMapError {}

fn map_lock_result<T, G>(result: Result<G, std::sync::PoisonError<T>>) -> Result<G, CdcMapError> {
    result.map_err(|_| CdcMapError::Poisoned)
}

static PIPELINE_CDC_CONTRACTS: std::sync::LazyLock<
    RwLock<HashMap<PipelineKey, Arc<CdcContracts>>>,
> = std::sync::LazyLock::new(|| RwLock::new(HashMap::new()));

static PIPELINE_INGEST_PHASE: std::sync::LazyLock<RwLock<HashMap<PipelineKey, SourceIngestPhase>>> =
    std::sync::LazyLock::new(|| RwLock::new(HashMap::new()));

pub fn install_pipeline_ingest_phase(
    key: PipelineKey,
    phase: SourceIngestPhase,
) -> Result<(), CdcMapError> {
    let mut guard = map_lock_result(PIPELINE_INGEST_PHASE.write())?;
    guard.insert(key, phase);
    Ok(())
}

pub fn remove_pipeline_ingest_phase(key: &PipelineKey) -> Result<(), CdcMapError> {
    let mut guard = map_lock_result(PIPELINE_INGEST_PHASE.write())?;
    guard.remove(key);
    Ok(())
}

/// Missing phase is LiveStream: fail closed toward immediate commit.
pub fn pipeline_ingest_phase(key: &PipelineKey) -> Result<SourceIngestPhase, CdcMapError> {
    let guard = map_lock_result(PIPELINE_INGEST_PHASE.read())?;
    Ok(guard
        .get(key)
        .copied()
        .unwrap_or(SourceIngestPhase::LiveStream))
}

/// Promote to live on the first live-CDC mutation. Snapshot mutations and
/// append-only batches never demote a live pipeline.
pub fn observe_pipeline_ingest_mutations(
    key: PipelineKey,
    mutations: &[MutationKind],
) -> Result<SourceIngestPhase, CdcMapError> {
    if mutations.iter().copied().any(MutationKind::is_live_cdc) {
        install_pipeline_ingest_phase(key, SourceIngestPhase::LiveStream)?;
        return Ok(SourceIngestPhase::LiveStream);
    }
    let current = pipeline_ingest_phase(&key)?;
    if current == SourceIngestPhase::LiveStream {
        return Ok(current);
    }
    if mutations
        .iter()
        .all(|mutation| *mutation == MutationKind::Snapshot)
        && !mutations.is_empty()
    {
        install_pipeline_ingest_phase(key, SourceIngestPhase::SnapshotOrFiniteBatch)?;
        return Ok(SourceIngestPhase::SnapshotOrFiniteBatch);
    }
    Ok(current)
}

pub fn install_pipeline_cdc_contracts(
    key: PipelineKey,
    contracts: CdcContracts,
) -> Result<(), CdcMapError> {
    let mut guard = map_lock_result(PIPELINE_CDC_CONTRACTS.write())?;
    guard.insert(key, Arc::new(contracts));
    Ok(())
}

pub fn remove_pipeline_cdc_contracts(key: &PipelineKey) -> Result<(), CdcMapError> {
    let mut guard = map_lock_result(PIPELINE_CDC_CONTRACTS.write())?;
    guard.remove(key);
    Ok(())
}

pub fn pipeline_cdc_contracts(key: &PipelineKey) -> Result<Option<Arc<CdcContracts>>, CdcMapError> {
    let guard = map_lock_result(PIPELINE_CDC_CONTRACTS.read())?;
    Ok(guard.get(key).cloned())
}

fn stamp_guarantees(existing: &CdcContracts, mut next: CdcContracts) -> CdcContracts {
    if let (Some(prev), Some(cur)) = (existing.default.as_ref(), next.default.as_mut()) {
        cur.effective_guarantee = prev.effective_guarantee;
    }
    for (namespace, contract) in next.namespaces.iter_mut() {
        if let Some(prev) = existing.namespaces.get(namespace) {
            contract.effective_guarantee = prev.effective_guarantee;
        }
    }
    next
}

/// Re-resolve keys after runtime `source_contracts` publish; keep prior guarantees.
pub fn reinstall_resolved_contracts(
    key: PipelineKey,
    resolved: CdcContracts,
) -> Result<(), CdcMapError> {
    if resolved.is_empty() {
        return Err(CdcMapError::EmptyContracts);
    }
    let stamped = match pipeline_cdc_contracts(&key)? {
        Some(existing) => stamp_guarantees(&existing, resolved),
        None => resolved,
    };
    install_pipeline_cdc_contracts(key, stamped)
}

// ---------------------------------------------------------------------------
// Checkpoint authority model
// ---------------------------------------------------------------------------

/// Classifies the provenance of a checkpoint value so callers can distinguish
/// WAL-authoritative ownership state from advisory operational hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckpointAuthority {
    /// Derived from a committed WAL segment (catalog row + payload bytes).
    /// This is the sole proof that Skippr durably owns the corresponding
    /// source events. Recovery rebuilds these from committed segments.
    WalOwnership,
    /// Written out-of-band for operational performance (e.g. S3 list
    /// short-circuiting). May advance ahead of WAL commits. Must never
    /// be the only proof of source event ownership.
    AdvisoryHint,
}

// ---------------------------------------------------------------------------
// Generic checkpoint envelope
// ---------------------------------------------------------------------------

/// Versioned, source-agnostic checkpoint envelope stored in the checkpoint DB.
///
/// Each source plugin defines its own typed payload and serialization rules.
/// The core only stores and returns opaque bytes plus enough metadata to reject
/// incompatible or stale payload versions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointEnvelope {
    pub authority: CheckpointAuthority,
    pub kind: CheckpointKind,
    pub payload_version: u32,
    pub payload_bytes: Vec<u8>,
}

/// The family of checkpoint being stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckpointKind {
    /// Steady-state source resume position.
    SourceResume,
    /// Bootstrap / initial-snapshot progress marker.
    BootstrapProgress,
    /// Source-specific anchor metadata (e.g. log position captured before
    /// snapshot for gap-free handoff).
    BootstrapAnchor,
    /// Advisory source-side progress hint (e.g. S3 list-filter state).
    AdvisoryProgress,
}

// ---------------------------------------------------------------------------
// Per-source checkpoint payloads
// ---------------------------------------------------------------------------

/// Postgres checkpoint — stores the WAL LSN for resume.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostgresCheckpoint {
    pub lsn: u64,
    pub slot_name: String,
}

/// MySQL checkpoint — stores binlog file and position.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MysqlCheckpoint {
    pub binlog_file: String,
    pub binlog_position: u64,
}

/// MongoDB checkpoint — stores the resume token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MongodbCheckpoint {
    pub resume_token: Vec<u8>,
}

/// DynamoDB checkpoint — stores stream position per shard.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DynamodbCheckpoint {
    pub table_name: String,
    pub stream_arn: String,
    pub shard_id: String,
    pub sequence_number: String,
}

/// Kafka checkpoint — stores topic/partition/offset.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KafkaCheckpoint {
    pub topic: String,
    pub partition: i32,
    pub offset: i64,
}

impl CheckpointEnvelope {
    /// Build a checkpoint envelope from a typed payload.
    pub fn from_payload<T: serde::Serialize>(
        authority: CheckpointAuthority,
        kind: CheckpointKind,
        payload_version: u32,
        payload: &T,
    ) -> Result<Self, bincode::Error> {
        Ok(Self {
            authority,
            kind,
            payload_version,
            payload_bytes: bincode::serialize(payload)?,
        })
    }

    pub fn wal_owned_source_resume<T: serde::Serialize>(
        payload_version: u32,
        payload: &T,
    ) -> Result<Self, bincode::Error> {
        Self::from_payload(
            CheckpointAuthority::WalOwnership,
            CheckpointKind::SourceResume,
            payload_version,
            payload,
        )
    }

    pub fn bootstrap_anchor<T: serde::Serialize>(
        payload_version: u32,
        payload: &T,
    ) -> Result<Self, bincode::Error> {
        Self::from_payload(
            CheckpointAuthority::AdvisoryHint,
            CheckpointKind::BootstrapAnchor,
            payload_version,
            payload,
        )
    }

    pub fn advisory_hint<T: serde::Serialize>(
        kind: CheckpointKind,
        payload_version: u32,
        payload: &T,
    ) -> Result<Self, bincode::Error> {
        Self::from_payload(
            CheckpointAuthority::AdvisoryHint,
            kind,
            payload_version,
            payload,
        )
    }

    /// Deserialize the payload into the expected type.
    pub fn into_payload<T: serde::de::DeserializeOwned>(&self) -> Result<T, bincode::Error> {
        bincode::deserialize(&self.payload_bytes)
    }
}

// ---------------------------------------------------------------------------
// Mutation fidelity
// ---------------------------------------------------------------------------

/// The kind of mutation a source event represents.
/// Preserved with full fidelity in the WAL. Sinks may collapse
/// `Snapshot`, `Insert`, and `Update` into upserts at apply time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MutationKind {
    Snapshot,
    Insert,
    Update,
    Delete,
}

impl MutationKind {
    /// Debezium envelope `op` (`c`/`u`/`d`/`r`). Unknown codes fail closed.
    pub fn try_from_debezium_op(op: &str) -> Result<Self, String> {
        match op {
            "c" => Ok(Self::Insert),
            "u" => Ok(Self::Update),
            "d" => Ok(Self::Delete),
            "r" => Ok(Self::Snapshot),
            other => Err(format!(
                "unknown Debezium op {other:?}; expected c, u, d, or r"
            )),
        }
    }

    pub fn as_debezium_op(self) -> &'static str {
        match self {
            Self::Insert => "c",
            Self::Update => "u",
            Self::Delete => "d",
            Self::Snapshot => "r",
        }
    }

    fn is_update_or_delete(self) -> bool {
        matches!(self, Self::Update | Self::Delete)
    }

    fn is_live_cdc(self) -> bool {
        matches!(self, Self::Insert | Self::Update | Self::Delete)
    }
}

/// Compacted sink write phase. Snapshot may batch Iceberg `fast_append`;
/// LiveCdc commits immediately. Derived fail-closed — never defaulted on the wire.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SyncPhase {
    Snapshot,
    LiveCdc,
}

/// Source ingest phase used to derive [`SyncPhase`]. Starts as snapshot/finite
/// batch and promotes to live on the first Insert/Update/Delete WAL mutation.
/// Never demotes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SourceIngestPhase {
    SnapshotOrFiniteBatch,
    LiveStream,
}

/// Snapshot only when the batch is snapshot/append-only (zero Update/Delete)
/// and the source is in snapshot or finite-batch phase. LiveCdc otherwise.
pub fn derive_sync_phase(
    mutations: &[MutationKind],
    append_only: bool,
    source_phase: SourceIngestPhase,
) -> SyncPhase {
    if mutations
        .iter()
        .copied()
        .any(MutationKind::is_update_or_delete)
    {
        return SyncPhase::LiveCdc;
    }
    match source_phase {
        SourceIngestPhase::LiveStream => {
            if !append_only
                && !mutations.is_empty()
                && mutations
                    .iter()
                    .all(|mutation| *mutation == MutationKind::Snapshot)
            {
                SyncPhase::Snapshot
            } else {
                SyncPhase::LiveCdc
            }
        }
        SourceIngestPhase::SnapshotOrFiniteBatch => {
            if append_only {
                SyncPhase::Snapshot
            } else if mutations.is_empty() {
                SyncPhase::LiveCdc
            } else {
                SyncPhase::Snapshot
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Source order model
// ---------------------------------------------------------------------------

/// Declares how a source's `order_token` values relate to each other.
/// Exact-once final-state sinks require either `GlobalTotalOrder` or
/// `StableKeyScopedOrder`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceOrderModel {
    /// All events from this source can be placed in a single total order.
    /// Any two `order_token` values are directly comparable regardless of
    /// business key or partition.
    GlobalTotalOrder,
    /// All mutations for a given business key remain inside a stable
    /// comparable scope, so `order_token` values are meaningful per-key
    /// even without a single global order across the whole source.
    StableKeyScopedOrder,
    /// Source cannot produce a clean comparable `order_token` for
    /// final-state reconciliation. CDC-encoded sinks may still land
    /// events, but exact-once final-state sinks must reject this source.
    UnsupportedForFinalState,
}

// ---------------------------------------------------------------------------
// WAL row metadata
// ---------------------------------------------------------------------------

/// Old row the source already holds. The old key is this row's business key.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BeforeImage {
    pub key: Vec<u8>,
    #[serde(default)]
    pub row: Vec<u8>,
}

/// One `BeforeImage` constructor. Plugins pass source key parts and the old row bytes.
pub fn before_image(parts: &[(&[u8], &[u8])], row: Vec<u8>) -> BeforeImage {
    BeforeImage {
        key: skippr_cdc::encode_business_key(parts),
        row,
    }
}

/// Per-row CDC metadata carried as a sidecar blob in each WAL `PART`.
/// Aligned 1:1 with the Arrow IPC row order in the same partition.
/// The source builds this with [`WalRowMeta::new`]. It cannot stamp
/// `ingest_batch_id`; the WAL write does.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalRowMeta {
    pub mutation: MutationKind,
    /// Source-defined equality token for intake exact-once identity.
    /// Two events with the same `event_id` are the same source event.
    pub event_id: Vec<u8>,
    /// Source-defined comparable token for stale-write rejection.
    /// Must be lexicographically sortable within the source's declared
    /// `SourceOrderModel` scope.
    pub order_token: Vec<u8>,
    /// Source transaction id, when the plugin sent one.
    #[serde(default)]
    pub source_transaction_id: Option<Vec<u8>>,
    /// Old row, when the source sent one.
    #[serde(default)]
    pub before: Option<BeforeImage>,
    /// Assigned by the WAL write. Sources leave this unset.
    #[serde(default)]
    ingest_batch_id: u64,
}

impl WalRowMeta {
    pub fn new(mutation: MutationKind, event_id: Vec<u8>, order_token: Vec<u8>) -> Self {
        Self {
            mutation,
            event_id,
            order_token,
            source_transaction_id: None,
            before: None,
            ingest_batch_id: 0,
        }
    }

    pub fn stamp_source_transaction_id(&mut self, id: Vec<u8>) {
        self.source_transaction_id = Some(id);
    }

    pub fn with_source_transaction_id(mut self, id: Vec<u8>) -> Self {
        self.stamp_source_transaction_id(id);
        self
    }

    pub fn with_before(mut self, before: BeforeImage) -> Self {
        self.before = Some(before);
        self
    }

    pub fn ingest_batch_id(&self) -> u64 {
        self.ingest_batch_id
    }

    pub(crate) fn stamp_ingest_batch_id(&mut self, id: u64) {
        self.ingest_batch_id = id;
    }
}

/// `WalRowMeta` once the row has a WAL address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdcEvent {
    pub mutation: MutationKind,
    pub event_id: Vec<u8>,
    pub order: Vec<u8>,
    pub tie: Option<skippr_cdc::Tie>,
    pub ingest_batch_id: u64,
    pub source_transaction_id: Option<Vec<u8>>,
    pub before: Option<BeforeImage>,
}

impl CdcEvent {
    /// Read/compact constructor. Ingest does not call this.
    pub fn from_wal(meta: &WalRowMeta, tie: skippr_cdc::Tie) -> Self {
        Self {
            mutation: meta.mutation,
            event_id: meta.event_id.clone(),
            order: meta.order_token.clone(),
            tie: Some(tie),
            ingest_batch_id: meta.ingest_batch_id,
            source_transaction_id: meta.source_transaction_id.clone(),
            before: meta.before.clone(),
        }
    }

    pub fn stored_winner(&self) -> Option<skippr_cdc::StoredWinner> {
        Some(skippr_cdc::StoredWinner {
            order: self.order.clone(),
            tie: self.tie?,
        })
    }
}

/// Copy the update's tie onto both halves after `from_wal`. The delete keeps
/// the parent event id. The insert id is `derived_insert_event_id`.
pub fn project_pk_change(event: CdcEvent, new_key: &[u8]) -> Vec<CdcEvent> {
    let Some(before) = event.before.as_ref() else {
        return vec![event];
    };
    if event.mutation != MutationKind::Update || before.key == new_key {
        return vec![event];
    }
    let tie = event.tie;
    let parent = event.event_id.clone();
    let mut delete = event.clone();
    delete.mutation = MutationKind::Delete;
    delete.tie = tie;
    delete.before = None;
    let mut insert = event;
    insert.mutation = MutationKind::Insert;
    insert.event_id = skippr_cdc::derived_insert_event_id(&parent);
    insert.tie = tie;
    insert.before = None;
    vec![delete, insert]
}

/// Distinct reject log. Not an ordinary ingest error. No entity field.
pub fn log_update_without_before(new_key: &[u8], event_id: &[u8]) {
    tracing::error!(
        target: "skippr.cdc.before_image",
        new_key = %hex::encode(new_key),
        event_id = %hex::encode(event_id),
        reason = "no before-image",
        "CDC update rejected: no before-image"
    );
}

pub fn admit_wal_row(meta: &WalRowMeta, new_key: &[u8]) -> Result<(), WalPartMetaError> {
    if meta.mutation == MutationKind::Update && meta.before.is_none() {
        log_update_without_before(new_key, &meta.event_id);
        return Err(WalPartMetaError::UpdateMissingBefore {
            event_id: meta.event_id.clone(),
        });
    }
    Ok(())
}

/// Per-partition CDC metadata blob written alongside each WAL `PART`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalPartMeta {
    pub kind: WalPartKind,
    pub row_count: u64,
    pub rows: Vec<WalRowMeta>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalPartMetaError {
    EmptyCdcRows,
    RowCountMismatch { expected: u64, actual: u64 },
    CdcRowsOnAppend,
    EmptyOrderToken,
    OrderTokenWidthChanged { expected: usize, actual: usize },
    UpdateMissingBefore { event_id: Vec<u8> },
}

impl fmt::Display for WalPartMetaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyCdcRows => write!(f, "CDC WAL partition requires at least one row"),
            Self::RowCountMismatch { expected, actual } => write!(
                f,
                "CDC WAL metadata row count mismatch: expected {expected}, got {actual}"
            ),
            Self::CdcRowsOnAppend => write!(f, "append WAL partition must not carry CDC rows"),
            Self::EmptyOrderToken => write!(f, "CDC order token must be non-empty"),
            Self::OrderTokenWidthChanged { expected, actual } => write!(
                f,
                "CDC order token width changed from {expected} to {actual}"
            ),
            Self::UpdateMissingBefore { event_id } => write!(
                f,
                "CDC update rejected: no before-image event_id={}",
                hex::encode(event_id)
            ),
        }
    }
}

impl std::error::Error for WalPartMetaError {}

impl WalPartMeta {
    pub fn cdc(rows: Vec<WalRowMeta>, arrow_row_count: u64) -> Result<Self, WalPartMetaError> {
        if rows.is_empty() {
            return Err(WalPartMetaError::EmptyCdcRows);
        }
        let actual = rows.len() as u64;
        if actual != arrow_row_count {
            return Err(WalPartMetaError::RowCountMismatch {
                expected: arrow_row_count,
                actual,
            });
        }
        let width = rows[0].order_token.len();
        if width == 0 {
            return Err(WalPartMetaError::EmptyOrderToken);
        }
        for row in &rows {
            if row.order_token.is_empty() {
                return Err(WalPartMetaError::EmptyOrderToken);
            }
            if row.order_token.len() != width {
                return Err(WalPartMetaError::OrderTokenWidthChanged {
                    expected: width,
                    actual: row.order_token.len(),
                });
            }
        }
        Ok(Self {
            kind: WalPartKind::Cdc,
            row_count: arrow_row_count,
            rows,
        })
    }

    pub fn cdc_stamped(
        mut rows: Vec<WalRowMeta>,
        arrow_row_count: u64,
        ingest_batch_id: u64,
    ) -> Result<Self, WalPartMetaError> {
        for row in &mut rows {
            row.stamp_ingest_batch_id(ingest_batch_id);
        }
        Self::cdc(rows, arrow_row_count)
    }

    pub fn append(row_count: u64) -> Self {
        Self {
            kind: WalPartKind::Append,
            row_count,
            rows: Vec::new(),
        }
    }

    pub fn validate(&self) -> Result<(), WalPartMetaError> {
        match self.kind {
            WalPartKind::Append if self.rows.is_empty() => Ok(()),
            WalPartKind::Append => Err(WalPartMetaError::CdcRowsOnAppend),
            WalPartKind::Cdc => {
                if self.rows.is_empty() {
                    return Err(WalPartMetaError::EmptyCdcRows);
                }
                let actual = self.rows.len() as u64;
                if self.row_count != actual {
                    return Err(WalPartMetaError::RowCountMismatch {
                        expected: self.row_count,
                        actual,
                    });
                }
                Ok(())
            }
        }
    }

    pub fn validate_arrow_row_count(&self, arrow_row_count: u64) -> Result<(), WalPartMetaError> {
        self.validate()?;
        if self.row_count != arrow_row_count {
            return Err(WalPartMetaError::RowCountMismatch {
                expected: self.row_count,
                actual: arrow_row_count,
            });
        }
        Ok(())
    }
}

/// Distinguishes legacy append-mode partitions from CDC-aware partitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WalPartKind {
    /// Legacy append mode. `rows` is empty and Arrow payload is unchanged.
    Append,
    /// CDC mode. `rows.len() == row_count` and metadata is aligned 1:1
    /// with row order in the Arrow IPC stream.
    Cdc,
}

// ---------------------------------------------------------------------------
// Source capability declarations
// ---------------------------------------------------------------------------

/// Exhaustive source capability descriptor. Every source connector must
/// declare one of these at compile time. The runtime planner uses it to
/// validate compatibility with the selected sink and namespace contract.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceCapability {
    pub name: &'static str,
    pub guarantee_tier: SourceGuaranteeTier,
    pub checkpoint_style: SourceCheckpointStyle,
    pub bootstrap_style: SourceBootstrapStyle,
    pub order_model: SourceOrderModel,
    pub supports_deletes: bool,
    pub event_id_semantics: EventIdSemantics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceGuaranteeTier {
    SnapshotThenLogExactOnce,
    LogStreamExactOnce,
    EventIdentityEligible,
    IncrementalOnly,
    UserSuppliedIdentityOnly,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceCheckpointStyle {
    /// Source provides a log-native resume position (LSN, offset, etc.).
    LogNative,
    /// Source uses cursor-based incremental queries.
    CursorBased,
    /// Source uses object/path identity (files, S3 keys).
    ObjectIdentity,
    /// Source uses message-level identity (SQS message id, etc.).
    MessageIdentity,
    /// Source has no meaningful checkpoint.
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceBootstrapStyle {
    /// Source can produce an anchored snapshot tied to a log resume point.
    AnchoredSnapshot,
    /// Source performs a full scan without log anchoring.
    FullScan,
    /// Source is stream-only with no snapshot capability.
    StreamOnly,
    /// Source does not support bootstrap.
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventIdSemantics {
    /// Source provides a native log position as event identity.
    LogPosition,
    /// Source provides stable message-level identity.
    MessageId,
    /// Source provides object/path identity.
    ObjectPath,
    /// Caller must supply identity; source has none.
    UserSupplied,
    /// No meaningful event identity.
    None,
}

// ---------------------------------------------------------------------------
// Sink capability declarations
// ---------------------------------------------------------------------------

/// Exhaustive sink capability descriptor. Every sink connector must declare
/// one of these at compile time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SinkCapability {
    pub name: &'static str,
    /// Immutable adapter limit for concurrent sessions sharing one plugin instance.
    pub max_sessions_per_child: usize,
    pub guarantee_tier: SinkGuaranteeTier,
    pub can_manage_skippr_columns: bool,
    pub can_maintain_tombstone_tables: bool,
    pub can_compare_order_tokens: bool,
    pub supports_transactions: bool,
    pub retry_semantics: crate::buffer::compaction_transaction::SinkRetrySemantics,
    pub grouping_support: crate::buffer::compaction_transaction::SinkGroupingSupport,
    #[serde(skip, default = "OutputFormat::native_formats")]
    pub supported_formats: &'static [OutputFormat],
    #[serde(skip, default)]
    pub default_format: Option<OutputFormat>,
}

impl SinkCapability {
    pub fn resolve_format(
        &self,
        configured: Option<&str>,
        pipeline: crate::pipeline_type::PipelineType,
        source: Option<crate::serdes::input_format::InputFormat>,
    ) -> Result<Option<OutputFormat>, String> {
        crate::serdes::output_format::resolve_output_format(
            self.name,
            self.supported_formats,
            self.default_format,
            configured,
            pipeline,
            source,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SinkGuaranteeTier {
    /// Full insert/update/delete reconciliation with exactly-once visible
    /// results via per-slice transactions or deterministic idempotent merge.
    ExactOnceCdcEligible,
    /// Can faithfully land CDC payloads but does not natively reconcile
    /// final table state.
    CdcEncodedOnly,
    /// Append-only; no CDC support.
    AppendOnly,
    /// Must never claim any CDC support.
    Unsupported,
}

// ---------------------------------------------------------------------------
// Namespace contract
// ---------------------------------------------------------------------------

/// Per-namespace contract that ties source, sink, and schema together.
/// The `effective_guarantee` is derived from source/sink capabilities, never
/// from user config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NamespaceContract {
    pub namespace: String,
    pub business_key_columns: Vec<String>,
    pub effective_guarantee: EffectiveGuarantee,
    #[serde(default)]
    pub order_token_semantics: OrderTokenSemantics,
    #[serde(default)]
    pub null_key_policy: NullKeyPolicy,
    #[serde(default)]
    pub requires_skippr_system_columns: bool,
}

/// The strongest CDC semantics the runtime will enforce for this pipeline.
/// Derived deterministically from the source/sink capability pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EffectiveGuarantee {
    ExactOnceFinalState,
    CdcEncoded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderTokenSemantics {
    TotalOrder,
    KeyScopedOrder,
    SourceDefined,
}

impl Default for OrderTokenSemantics {
    fn default() -> Self {
        OrderTokenSemantics::SourceDefined
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NullKeyPolicy {
    Reject,
    AllowEncodedOnly,
}

impl Default for NullKeyPolicy {
    fn default() -> Self {
        NullKeyPolicy::Reject
    }
}

// ---------------------------------------------------------------------------
// Guarantee derivation and validation
// ---------------------------------------------------------------------------

/// Result of deriving and validating the effective guarantee.
#[derive(Debug)]
pub enum CompatibilityResult {
    /// The pair supports CDC and all prerequisites are met.
    Compatible(EffectiveGuarantee),
    /// The pair cannot satisfy its strongest achievable CDC mode.
    Incompatible(Vec<String>),
}

/// Derive the strongest guarantee the source/sink pair supports, then
/// validate that all prerequisites are met. Fails fast with explicit reasons
/// when the pair cannot satisfy its own maximum achievable CDC semantics.
pub fn derive_and_validate(
    source: &SourceCapability,
    sink: &SinkCapability,
    namespace: &str,
    business_key_columns: &[String],
) -> CompatibilityResult {
    let source_can_cdc = matches!(
        source.guarantee_tier,
        SourceGuaranteeTier::SnapshotThenLogExactOnce
            | SourceGuaranteeTier::LogStreamExactOnce
            | SourceGuaranteeTier::EventIdentityEligible
    );

    if !source_can_cdc {
        return CompatibilityResult::Incompatible(vec![format!(
            "source '{}' (tier {:?}) cannot produce CDC metadata",
            source.name, source.guarantee_tier
        )]);
    }

    let sink_can_cdc = matches!(
        sink.guarantee_tier,
        SinkGuaranteeTier::ExactOnceCdcEligible | SinkGuaranteeTier::CdcEncodedOnly
    );

    if !sink_can_cdc {
        return CompatibilityResult::Incompatible(vec![format!(
            "sink '{}' (tier {:?}) cannot accept CDC payloads",
            sink.name, sink.guarantee_tier
        )]);
    }

    let source_exact_once = matches!(
        source.guarantee_tier,
        SourceGuaranteeTier::SnapshotThenLogExactOnce | SourceGuaranteeTier::LogStreamExactOnce
    );
    let source_order_ok = source.order_model != SourceOrderModel::UnsupportedForFinalState;
    let sink_exact_once = sink.guarantee_tier == SinkGuaranteeTier::ExactOnceCdcEligible
        && sink.can_manage_skippr_columns
        && sink.can_maintain_tombstone_tables
        && sink.can_compare_order_tokens;

    if source_exact_once && source_order_ok && sink_exact_once {
        if business_key_columns.is_empty() {
            return CompatibilityResult::Incompatible(vec![format!(
                "namespace '{}' requires business_key_columns for ExactOnceFinalState \
                 (source '{}' + sink '{}' are both exact-once capable)",
                namespace, source.name, sink.name
            )]);
        }
        return CompatibilityResult::Compatible(EffectiveGuarantee::ExactOnceFinalState);
    }

    CompatibilityResult::Compatible(EffectiveGuarantee::CdcEncoded)
}

// ---------------------------------------------------------------------------
// Sync context
// ---------------------------------------------------------------------------

/// Context passed to `DataSink::sync` when the partition carries CDC metadata.
/// Presence means CDC apply. Absence means append. Apply sinks call
/// [`SyncContext::require_contract`]; changelog sinks encode mutations
/// without collapsing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncContext {
    pub part_meta: WalPartMeta,
    /// Namespace contract with business keys. Required for CDC apply
    /// (warehouse, Iceberg, ClickHouse). Changelog sinks may leave this
    /// unset and encode mutation/token/tie on every change.
    pub contract: Option<NamespaceContract>,
    /// WAL address ties, 1:1 with `part_meta.rows`. Compact stamps these after
    /// `from_wal`. `(seq, ordinal, row)`.
    pub ties: Vec<(u64, u32, u64)>,
}

impl SyncContext {
    /// CDC apply (warehouse, Iceberg, ClickHouse) requires business keys.
    /// Changelog sinks do not call this.
    pub fn require_contract(&self) -> Result<&NamespaceContract, std::io::Error> {
        match self.contract.as_ref() {
            Some(contract) if !contract.business_key_columns.is_empty() => Ok(contract),
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "CDC apply requires a namespace contract with business_key_columns",
            )),
        }
    }

    pub fn mutations(&self) -> impl Iterator<Item = MutationKind> + '_ {
        self.part_meta.rows.iter().map(|row| row.mutation)
    }

    pub fn row_tie(&self, idx: usize) -> Result<skippr_cdc::Tie, String> {
        let (seq, ordinal, row) = self
            .ties
            .get(idx)
            .copied()
            .ok_or_else(|| format!("CDC tie missing at index {idx}"))?;
        Ok(skippr_cdc::Tie { seq, ordinal, row })
    }

    pub fn decoded_ties(&self) -> Result<Vec<skippr_cdc::Tie>, String> {
        if self.part_meta.kind == WalPartKind::Cdc && self.ties.len() != self.part_meta.rows.len() {
            return Err(format!(
                "CDC ties {} do not match rows {}",
                self.ties.len(),
                self.part_meta.rows.len()
            ));
        }
        Ok(self
            .ties
            .iter()
            .copied()
            .map(|(seq, ordinal, row)| skippr_cdc::Tie { seq, ordinal, row })
            .collect())
    }
}

pub fn derive_sync_phase_from_ctx(
    cdc_ctx: Option<&SyncContext>,
    source_phase: SourceIngestPhase,
) -> SyncPhase {
    match cdc_ctx {
        None => derive_sync_phase(&[], true, source_phase),
        Some(ctx) => {
            let mutations: Vec<MutationKind> = ctx.mutations().collect();
            derive_sync_phase(&mutations, false, source_phase)
        }
    }
}

// ---------------------------------------------------------------------------
// Sink apply types
// ---------------------------------------------------------------------------

pub use skippr_cdc::{
    beats, collapse, derived_insert_event_id, encode_business_key, stored_incumbent, winner_of_set,
    Collapse, StoredWinner, Tie,
};

/// Fold a `from_wal` event against a stored incumbent.
pub fn collapse_event(
    event: CdcEvent,
    incumbent: Option<&StoredWinner>,
    incumbent_tombstone: bool,
    key: Vec<u8>,
) -> Collapse {
    let incoming = event
        .stored_winner()
        .expect("from_wal assigns a tie before collapse");
    collapse(
        &incoming,
        event.mutation == MutationKind::Delete,
        incumbent,
        incumbent_tombstone,
        key,
    )
}

// ---------------------------------------------------------------------------
// Per-connector capability declarations
// ---------------------------------------------------------------------------

pub mod source_capabilities {
    use super::*;

    pub const POSTGRES: SourceCapability = SourceCapability {
        name: "Postgres",
        guarantee_tier: SourceGuaranteeTier::SnapshotThenLogExactOnce,
        checkpoint_style: SourceCheckpointStyle::LogNative,
        bootstrap_style: SourceBootstrapStyle::AnchoredSnapshot,
        order_model: SourceOrderModel::GlobalTotalOrder,
        supports_deletes: true,
        event_id_semantics: EventIdSemantics::LogPosition,
    };

    pub const MYSQL: SourceCapability = SourceCapability {
        name: "Mysql",
        guarantee_tier: SourceGuaranteeTier::SnapshotThenLogExactOnce,
        checkpoint_style: SourceCheckpointStyle::LogNative,
        bootstrap_style: SourceBootstrapStyle::AnchoredSnapshot,
        order_model: SourceOrderModel::GlobalTotalOrder,
        supports_deletes: true,
        event_id_semantics: EventIdSemantics::LogPosition,
    };

    pub const MSSQL: SourceCapability = SourceCapability {
        name: "Mssql",
        guarantee_tier: SourceGuaranteeTier::IncrementalOnly,
        checkpoint_style: SourceCheckpointStyle::None,
        bootstrap_style: SourceBootstrapStyle::FullScan,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::None,
    };

    pub const MONGODB: SourceCapability = SourceCapability {
        name: "Mongodb",
        guarantee_tier: SourceGuaranteeTier::SnapshotThenLogExactOnce,
        checkpoint_style: SourceCheckpointStyle::LogNative,
        bootstrap_style: SourceBootstrapStyle::AnchoredSnapshot,
        order_model: SourceOrderModel::StableKeyScopedOrder,
        supports_deletes: true,
        event_id_semantics: EventIdSemantics::LogPosition,
    };

    pub const DYNAMODB: SourceCapability = SourceCapability {
        name: "Dynamodb",
        guarantee_tier: SourceGuaranteeTier::SnapshotThenLogExactOnce,
        checkpoint_style: SourceCheckpointStyle::LogNative,
        bootstrap_style: SourceBootstrapStyle::AnchoredSnapshot,
        order_model: SourceOrderModel::StableKeyScopedOrder,
        supports_deletes: true,
        event_id_semantics: EventIdSemantics::LogPosition,
    };

    pub const DELTA_LAKE: SourceCapability = SourceCapability {
        name: "DeltaLake",
        guarantee_tier: SourceGuaranteeTier::SnapshotThenLogExactOnce,
        checkpoint_style: SourceCheckpointStyle::LogNative,
        bootstrap_style: SourceBootstrapStyle::AnchoredSnapshot,
        order_model: SourceOrderModel::GlobalTotalOrder,
        supports_deletes: true,
        event_id_semantics: EventIdSemantics::LogPosition,
    };

    pub const KAFKA: SourceCapability = SourceCapability {
        name: "Kafka",
        guarantee_tier: SourceGuaranteeTier::LogStreamExactOnce,
        checkpoint_style: SourceCheckpointStyle::LogNative,
        bootstrap_style: SourceBootstrapStyle::StreamOnly,
        order_model: SourceOrderModel::StableKeyScopedOrder,
        supports_deletes: true,
        event_id_semantics: EventIdSemantics::LogPosition,
    };

    pub const KINESIS: SourceCapability = SourceCapability {
        name: "Kinesis",
        guarantee_tier: SourceGuaranteeTier::LogStreamExactOnce,
        checkpoint_style: SourceCheckpointStyle::LogNative,
        bootstrap_style: SourceBootstrapStyle::StreamOnly,
        order_model: SourceOrderModel::StableKeyScopedOrder,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::LogPosition,
    };

    pub const SQS: SourceCapability = SourceCapability {
        name: "Sqs",
        guarantee_tier: SourceGuaranteeTier::EventIdentityEligible,
        checkpoint_style: SourceCheckpointStyle::MessageIdentity,
        bootstrap_style: SourceBootstrapStyle::StreamOnly,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::MessageId,
    };

    pub const SNS: SourceCapability = SourceCapability {
        name: "Sns",
        guarantee_tier: SourceGuaranteeTier::EventIdentityEligible,
        checkpoint_style: SourceCheckpointStyle::MessageIdentity,
        bootstrap_style: SourceBootstrapStyle::StreamOnly,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::MessageId,
    };

    pub const EVENTBRIDGE: SourceCapability = SourceCapability {
        name: "Eventbridge",
        guarantee_tier: SourceGuaranteeTier::EventIdentityEligible,
        checkpoint_style: SourceCheckpointStyle::MessageIdentity,
        bootstrap_style: SourceBootstrapStyle::StreamOnly,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::MessageId,
    };

    pub const FILE: SourceCapability = SourceCapability {
        name: "File",
        guarantee_tier: SourceGuaranteeTier::IncrementalOnly,
        checkpoint_style: SourceCheckpointStyle::ObjectIdentity,
        bootstrap_style: SourceBootstrapStyle::FullScan,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::ObjectPath,
    };

    pub const S3: SourceCapability = SourceCapability {
        name: "S3",
        guarantee_tier: SourceGuaranteeTier::IncrementalOnly,
        checkpoint_style: SourceCheckpointStyle::ObjectIdentity,
        bootstrap_style: SourceBootstrapStyle::FullScan,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::ObjectPath,
    };

    pub const SFTP: SourceCapability = SourceCapability {
        name: "Sftp",
        guarantee_tier: SourceGuaranteeTier::IncrementalOnly,
        checkpoint_style: SourceCheckpointStyle::ObjectIdentity,
        bootstrap_style: SourceBootstrapStyle::FullScan,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::ObjectPath,
    };

    pub const HTTP_CLIENT: SourceCapability = SourceCapability {
        name: "HttpClient",
        guarantee_tier: SourceGuaranteeTier::IncrementalOnly,
        checkpoint_style: SourceCheckpointStyle::CursorBased,
        bootstrap_style: SourceBootstrapStyle::FullScan,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::None,
    };

    pub const CLICKHOUSE: SourceCapability = SourceCapability {
        name: "Clickhouse",
        guarantee_tier: SourceGuaranteeTier::IncrementalOnly,
        checkpoint_style: SourceCheckpointStyle::CursorBased,
        bootstrap_style: SourceBootstrapStyle::FullScan,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::None,
    };

    pub const REDSHIFT: SourceCapability = SourceCapability {
        name: "Redshift",
        guarantee_tier: SourceGuaranteeTier::IncrementalOnly,
        checkpoint_style: SourceCheckpointStyle::CursorBased,
        bootstrap_style: SourceBootstrapStyle::FullScan,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::None,
    };

    pub const MOTHERDUCK: SourceCapability = SourceCapability {
        name: "Motherduck",
        guarantee_tier: SourceGuaranteeTier::IncrementalOnly,
        checkpoint_style: SourceCheckpointStyle::CursorBased,
        bootstrap_style: SourceBootstrapStyle::FullScan,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::None,
    };

    pub const AMQP: SourceCapability = SourceCapability {
        name: "Amqp",
        guarantee_tier: SourceGuaranteeTier::UserSuppliedIdentityOnly,
        checkpoint_style: SourceCheckpointStyle::MessageIdentity,
        bootstrap_style: SourceBootstrapStyle::StreamOnly,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::UserSupplied,
    };

    pub const MQTT: SourceCapability = SourceCapability {
        name: "Mqtt",
        guarantee_tier: SourceGuaranteeTier::UserSuppliedIdentityOnly,
        checkpoint_style: SourceCheckpointStyle::MessageIdentity,
        bootstrap_style: SourceBootstrapStyle::StreamOnly,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::UserSupplied,
    };

    pub const HTTP_SERVER: SourceCapability = SourceCapability {
        name: "HttpServer",
        guarantee_tier: SourceGuaranteeTier::UserSuppliedIdentityOnly,
        checkpoint_style: SourceCheckpointStyle::None,
        bootstrap_style: SourceBootstrapStyle::StreamOnly,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::UserSupplied,
    };

    pub const OTLP: SourceCapability = SourceCapability {
        name: "Otlp",
        guarantee_tier: SourceGuaranteeTier::UserSuppliedIdentityOnly,
        checkpoint_style: SourceCheckpointStyle::None,
        bootstrap_style: SourceBootstrapStyle::StreamOnly,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::UserSupplied,
    };

    pub const WEBSOCKET: SourceCapability = SourceCapability {
        name: "Websocket",
        guarantee_tier: SourceGuaranteeTier::UserSuppliedIdentityOnly,
        checkpoint_style: SourceCheckpointStyle::None,
        bootstrap_style: SourceBootstrapStyle::StreamOnly,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::UserSupplied,
    };

    pub const SOCKET: SourceCapability = SourceCapability {
        name: "Socket",
        guarantee_tier: SourceGuaranteeTier::UserSuppliedIdentityOnly,
        checkpoint_style: SourceCheckpointStyle::None,
        bootstrap_style: SourceBootstrapStyle::StreamOnly,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::UserSupplied,
    };

    pub const STDIN: SourceCapability = SourceCapability {
        name: "Stdin",
        guarantee_tier: SourceGuaranteeTier::Unsupported,
        checkpoint_style: SourceCheckpointStyle::None,
        bootstrap_style: SourceBootstrapStyle::None,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::None,
    };

    pub const STATSD: SourceCapability = SourceCapability {
        name: "Statsd",
        guarantee_tier: SourceGuaranteeTier::Unsupported,
        checkpoint_style: SourceCheckpointStyle::None,
        bootstrap_style: SourceBootstrapStyle::None,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::None,
    };

    pub const PCAP: SourceCapability = SourceCapability {
        name: "Pcap",
        guarantee_tier: SourceGuaranteeTier::Unsupported,
        checkpoint_style: SourceCheckpointStyle::None,
        bootstrap_style: SourceBootstrapStyle::None,
        order_model: SourceOrderModel::UnsupportedForFinalState,
        supports_deletes: false,
        event_id_semantics: EventIdSemantics::None,
    };

    /// Look up a source capability by plugin name.
    pub fn by_name(name: &str) -> Option<&'static SourceCapability> {
        crate::connect::DataSource::parse(name).and_then(by_kind)
    }

    pub fn by_kind(kind: crate::connect::DataSource) -> Option<&'static SourceCapability> {
        use crate::connect::DataSource as Src;
        match kind {
            Src::Postgres => Some(&POSTGRES),
            Src::Mysql => Some(&MYSQL),
            Src::Mssql => Some(&MSSQL),
            Src::Mongodb => Some(&MONGODB),
            Src::Dynamodb => Some(&DYNAMODB),
            Src::DeltaLake => Some(&DELTA_LAKE),
            Src::Kafka => Some(&KAFKA),
            Src::Kinesis => Some(&KINESIS),
            Src::Sqs => Some(&SQS),
            Src::Sns => Some(&SNS),
            Src::Eventbridge => Some(&EVENTBRIDGE),
            Src::File => Some(&FILE),
            Src::S3 => Some(&S3),
            Src::Sftp => Some(&SFTP),
            Src::HttpClient => Some(&HTTP_CLIENT),
            Src::Clickhouse => Some(&CLICKHOUSE),
            Src::Redshift => Some(&REDSHIFT),
            Src::Motherduck => Some(&MOTHERDUCK),
            Src::Amqp => Some(&AMQP),
            Src::Mqtt => Some(&MQTT),
            Src::HttpServer => Some(&HTTP_SERVER),
            Src::Otlp => Some(&OTLP),
            Src::Websocket => Some(&WEBSOCKET),
            Src::Socket => Some(&SOCKET),
            Src::Stdin => Some(&STDIN),
            Src::Statsd => Some(&STATSD),
            Src::Pcap => Some(&PCAP),
            Src::AdRollAds
            | Src::AppleSearchAds
            | Src::BingWebmasterTools
            | Src::GoogleAds
            | Src::GoogleAnalytics
            | Src::GooglePageSpeed
            | Src::GoogleSearchConsole
            | Src::HubspotCrm
            | Src::LinkedInAds
            | Src::MetaAds
            | Src::MetaInstagramAds
            | Src::RevolutBusiness
            | Src::ShopifyAdmin
            | Src::Stripe
            | Src::SumUp
            | Src::XAds
            | Src::XeroAccounting => None,
        }
    }
}

pub mod sink_capabilities {
    use super::*;
    use crate::buffer::compaction_transaction::{
        SinkGroupingSupport as Grouping, SinkRetrySemantics as Retry,
    };

    pub const POSTGRES: SinkCapability = SinkCapability {
        name: "Postgres",
        max_sessions_per_child: 1,
        guarantee_tier: SinkGuaranteeTier::ExactOnceCdcEligible,
        can_manage_skippr_columns: true,
        can_maintain_tombstone_tables: true,
        can_compare_order_tokens: true,
        supports_transactions: true,
        retry_semantics: Retry::FinalStateIdempotent,
        grouping_support: Grouping::FinalStateBatches,
        supported_formats: &[OutputFormat::Native],
        default_format: None,
    };

    pub const SNOWFLAKE: SinkCapability = SinkCapability {
        name: "Snowflake",
        max_sessions_per_child: 1,
        guarantee_tier: SinkGuaranteeTier::ExactOnceCdcEligible,
        can_manage_skippr_columns: true,
        can_maintain_tombstone_tables: true,
        can_compare_order_tokens: true,
        supports_transactions: true,
        retry_semantics: Retry::FinalStateIdempotent,
        grouping_support: Grouping::FinalStateBatches,
        supported_formats: &[OutputFormat::Native],
        default_format: None,
    };

    pub const BIGQUERY: SinkCapability = SinkCapability {
        name: "Bigquery",
        max_sessions_per_child: 1,
        guarantee_tier: SinkGuaranteeTier::ExactOnceCdcEligible,
        can_manage_skippr_columns: true,
        can_maintain_tombstone_tables: true,
        can_compare_order_tokens: true,
        supports_transactions: true,
        retry_semantics: Retry::FinalStateIdempotent,
        grouping_support: Grouping::FinalStateBatches,
        supported_formats: &[OutputFormat::Native],
        default_format: None,
    };

    pub const REDSHIFT: SinkCapability = SinkCapability {
        name: "Redshift",
        max_sessions_per_child: 1,
        guarantee_tier: SinkGuaranteeTier::ExactOnceCdcEligible,
        can_manage_skippr_columns: true,
        can_maintain_tombstone_tables: true,
        can_compare_order_tokens: true,
        supports_transactions: true,
        retry_semantics: Retry::FinalStateIdempotent,
        grouping_support: Grouping::FinalStateBatches,
        supported_formats: &[OutputFormat::Native],
        default_format: None,
    };

    pub const DATABRICKS: SinkCapability = SinkCapability {
        name: "Databricks",
        max_sessions_per_child: 1,
        guarantee_tier: SinkGuaranteeTier::ExactOnceCdcEligible,
        can_manage_skippr_columns: true,
        can_maintain_tombstone_tables: true,
        can_compare_order_tokens: true,
        supports_transactions: true,
        retry_semantics: Retry::FinalStateIdempotent,
        grouping_support: Grouping::FinalStateBatches,
        supported_formats: &[OutputFormat::Native],
        default_format: None,
    };

    pub const MOTHERDUCK: SinkCapability = SinkCapability {
        name: "Motherduck",
        max_sessions_per_child: 1,
        guarantee_tier: SinkGuaranteeTier::ExactOnceCdcEligible,
        can_manage_skippr_columns: true,
        can_maintain_tombstone_tables: true,
        can_compare_order_tokens: true,
        supports_transactions: true,
        retry_semantics: Retry::FinalStateIdempotent,
        grouping_support: Grouping::FinalStateBatches,
        supported_formats: &[OutputFormat::Native],
        default_format: None,
    };

    pub const CLICKHOUSE: SinkCapability = SinkCapability {
        name: "Clickhouse",
        max_sessions_per_child: 8,
        guarantee_tier: SinkGuaranteeTier::CdcEncodedOnly,
        can_manage_skippr_columns: true,
        can_maintain_tombstone_tables: false,
        can_compare_order_tokens: false,
        supports_transactions: false,
        retry_semantics: Retry::AtLeastOnce,
        grouping_support: Grouping::CdcEncodedBatches,
        supported_formats: &[OutputFormat::Native],
        default_format: None,
    };

    pub const SYNAPSE: SinkCapability = SinkCapability {
        name: "Synapse",
        max_sessions_per_child: 1,
        guarantee_tier: SinkGuaranteeTier::ExactOnceCdcEligible,
        can_manage_skippr_columns: true,
        can_maintain_tombstone_tables: true,
        can_compare_order_tokens: true,
        supports_transactions: true,
        retry_semantics: Retry::FinalStateIdempotent,
        grouping_support: Grouping::FinalStateBatches,
        supported_formats: &[OutputFormat::Native],
        default_format: None,
    };

    pub const ATHENA: SinkCapability = SinkCapability {
        name: "Athena",
        max_sessions_per_child: 4,
        guarantee_tier: SinkGuaranteeTier::CdcEncodedOnly,
        can_manage_skippr_columns: false,
        can_maintain_tombstone_tables: false,
        can_compare_order_tokens: false,
        supports_transactions: false,
        retry_semantics: Retry::DeterministicOverwrite,
        grouping_support: Grouping::CdcEncodedBatches,
        supported_formats: &[OutputFormat::Parquet],
        default_format: Some(OutputFormat::Parquet),
    };

    pub const SKIPPRLAKE: SinkCapability = SinkCapability {
        name: skippr_iceberg_catalog::SkipprLakeConfig::PLUGIN_NAME,
        max_sessions_per_child: 8,
        guarantee_tier: SinkGuaranteeTier::ExactOnceCdcEligible,
        can_manage_skippr_columns: true,
        can_maintain_tombstone_tables: true,
        can_compare_order_tokens: true,
        supports_transactions: true,
        retry_semantics: Retry::TransactionalIdempotent,
        grouping_support: Grouping::FinalStateBatches,
        supported_formats: &[OutputFormat::Native],
        default_format: None,
    };

    pub const ATHENA_ICEBERG: SinkCapability = SinkCapability {
        name: "AthenaIceberg",
        max_sessions_per_child: 8,
        guarantee_tier: SinkGuaranteeTier::ExactOnceCdcEligible,
        can_manage_skippr_columns: true,
        can_maintain_tombstone_tables: true,
        can_compare_order_tokens: true,
        supports_transactions: true,
        retry_semantics: Retry::TransactionalIdempotent,
        grouping_support: Grouping::FinalStateBatches,
        supported_formats: &[OutputFormat::Native],
        default_format: None,
    };

    pub const DUCKDB: SinkCapability = SinkCapability {
        name: "Duckdb",
        max_sessions_per_child: 1,
        guarantee_tier: SinkGuaranteeTier::CdcEncodedOnly,
        can_manage_skippr_columns: false,
        can_maintain_tombstone_tables: false,
        can_compare_order_tokens: false,
        supports_transactions: true,
        retry_semantics: Retry::TransactionalIdempotent,
        grouping_support: Grouping::FinalStateBatches,
        supported_formats: &[OutputFormat::Native],
        default_format: None,
    };

    pub const S3: SinkCapability = SinkCapability {
        name: "S3",
        max_sessions_per_child: 4,
        guarantee_tier: SinkGuaranteeTier::CdcEncodedOnly,
        can_manage_skippr_columns: false,
        can_maintain_tombstone_tables: false,
        can_compare_order_tokens: false,
        supports_transactions: false,
        retry_semantics: Retry::DeterministicOverwrite,
        grouping_support: Grouping::CdcEncodedBatches,
        supported_formats: &[
            OutputFormat::Parquet,
            OutputFormat::Jsonl,
            OutputFormat::Csv,
            OutputFormat::Xml,
        ],
        default_format: Some(OutputFormat::Parquet),
    };

    pub const GCS: SinkCapability = SinkCapability {
        name: "Gcs",
        max_sessions_per_child: 4,
        guarantee_tier: SinkGuaranteeTier::CdcEncodedOnly,
        can_manage_skippr_columns: false,
        can_maintain_tombstone_tables: false,
        can_compare_order_tokens: false,
        supports_transactions: false,
        retry_semantics: Retry::DeterministicOverwrite,
        grouping_support: Grouping::CdcEncodedBatches,
        supported_formats: &[
            OutputFormat::Parquet,
            OutputFormat::Jsonl,
            OutputFormat::Csv,
            OutputFormat::Xml,
        ],
        default_format: Some(OutputFormat::Parquet),
    };

    pub const AZURE_BLOB: SinkCapability = SinkCapability {
        name: "AzureBlob",
        max_sessions_per_child: 4,
        guarantee_tier: SinkGuaranteeTier::CdcEncodedOnly,
        can_manage_skippr_columns: false,
        can_maintain_tombstone_tables: false,
        can_compare_order_tokens: false,
        supports_transactions: false,
        retry_semantics: Retry::DeterministicOverwrite,
        grouping_support: Grouping::CdcEncodedBatches,
        supported_formats: &[
            OutputFormat::Parquet,
            OutputFormat::Jsonl,
            OutputFormat::Csv,
            OutputFormat::Xml,
        ],
        default_format: Some(OutputFormat::Parquet),
    };

    pub const FILE: SinkCapability = SinkCapability {
        name: "File",
        max_sessions_per_child: 4,
        guarantee_tier: SinkGuaranteeTier::CdcEncodedOnly,
        can_manage_skippr_columns: false,
        can_maintain_tombstone_tables: false,
        can_compare_order_tokens: false,
        supports_transactions: false,
        retry_semantics: Retry::DeterministicOverwrite,
        grouping_support: Grouping::CdcEncodedBatches,
        supported_formats: &[
            OutputFormat::Parquet,
            OutputFormat::Jsonl,
            OutputFormat::Csv,
            OutputFormat::Xml,
        ],
        default_format: Some(OutputFormat::Parquet),
    };

    pub const SFTP: SinkCapability = SinkCapability {
        name: "Sftp",
        max_sessions_per_child: 4,
        guarantee_tier: SinkGuaranteeTier::CdcEncodedOnly,
        can_manage_skippr_columns: false,
        can_maintain_tombstone_tables: false,
        can_compare_order_tokens: false,
        supports_transactions: false,
        retry_semantics: Retry::DeterministicOverwrite,
        grouping_support: Grouping::CdcEncodedBatches,
        supported_formats: &[
            OutputFormat::Parquet,
            OutputFormat::Jsonl,
            OutputFormat::Csv,
            OutputFormat::Xml,
        ],
        default_format: Some(OutputFormat::Parquet),
    };

    pub const AMQP: SinkCapability = SinkCapability {
        name: "Amqp",
        max_sessions_per_child: 4,
        guarantee_tier: SinkGuaranteeTier::CdcEncodedOnly,
        can_manage_skippr_columns: false,
        can_maintain_tombstone_tables: false,
        can_compare_order_tokens: false,
        supports_transactions: false,
        retry_semantics: Retry::AtLeastOnce,
        grouping_support: Grouping::CdcEncodedBatches,
        supported_formats: &[OutputFormat::Jsonl],
        default_format: Some(OutputFormat::Jsonl),
    };

    pub const KAFKA: SinkCapability = SinkCapability {
        name: "Kafka",
        max_sessions_per_child: 8,
        guarantee_tier: SinkGuaranteeTier::CdcEncodedOnly,
        can_manage_skippr_columns: false,
        can_maintain_tombstone_tables: false,
        can_compare_order_tokens: false,
        supports_transactions: true,
        retry_semantics: Retry::AtLeastOnce,
        grouping_support: Grouping::CdcEncodedBatches,
        supported_formats: &[OutputFormat::Jsonl],
        default_format: Some(OutputFormat::Jsonl),
    };

    pub const STDOUT: SinkCapability = SinkCapability {
        name: "Stdout",
        max_sessions_per_child: 4,
        guarantee_tier: SinkGuaranteeTier::CdcEncodedOnly,
        can_manage_skippr_columns: false,
        can_maintain_tombstone_tables: false,
        can_compare_order_tokens: false,
        supports_transactions: false,
        retry_semantics: Retry::AtLeastOnce,
        grouping_support: Grouping::CdcEncodedBatches,
        supported_formats: &[OutputFormat::Jsonl],
        default_format: Some(OutputFormat::Jsonl),
    };

    /// Look up a sink capability by plugin name.
    pub fn by_name(name: &str) -> Option<&'static SinkCapability> {
        crate::connect::DataSink::parse(name).and_then(by_kind)
    }

    pub fn by_kind(kind: crate::connect::DataSink) -> Option<&'static SinkCapability> {
        use crate::connect::DataSink as Snk;
        Some(match kind {
            Snk::Postgres => &POSTGRES,
            Snk::Snowflake => &SNOWFLAKE,
            Snk::Bigquery => &BIGQUERY,
            Snk::Redshift => &REDSHIFT,
            Snk::Databricks => &DATABRICKS,
            Snk::Motherduck => &MOTHERDUCK,
            Snk::Clickhouse => &CLICKHOUSE,
            Snk::Synapse => &SYNAPSE,
            Snk::Athena => &ATHENA,
            Snk::SkipprLake => &SKIPPRLAKE,
            Snk::AthenaIceberg => &ATHENA_ICEBERG,
            Snk::Duckdb => &DUCKDB,
            Snk::S3 => &S3,
            Snk::Gcs => &GCS,
            Snk::AzureBlob => &AZURE_BLOB,
            Snk::File => &FILE,
            Snk::Sftp => &SFTP,
            Snk::Amqp => &AMQP,
            Snk::Kafka => &KAFKA,
            Snk::Stdout => &STDOUT,
        })
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn row_meta(order: u8) -> WalRowMeta {
        WalRowMeta::new(MutationKind::Update, vec![order], vec![order])
    }

    fn winner(order: u8, row: u64) -> StoredWinner {
        StoredWinner {
            order: vec![order],
            tie: Tie {
                seq: 1,
                ordinal: 0,
                row,
            },
        }
    }

    #[test]
    fn later_tie_beats_committed_equal_token() {
        let earlier = winner(7, 1);
        let later = winner(7, 2);
        assert!(beats(&later, &earlier));
        assert!(!beats(&earlier, &later));
        assert!(!beats(&earlier, &earlier));
    }

    #[test]
    fn greater_token_beats_any_tie() {
        let low = winner(4, 99);
        let high = winner(10, 0);
        assert!(beats(&high, &low));
        assert!(!beats(&low, &high));
    }

    #[test]
    fn row_ten_tombstone_four_delete_seven_keeps_the_row() {
        let row = winner(10, 1);
        let tombstone = winner(4, 1);
        let delete = winner(7, 1);
        let kept = winner_of_set(Some(&row), Some(&tombstone), &delete);
        assert_eq!(kept, row);
    }

    #[test]
    fn insert_event_id_is_parent_plus_suffix() {
        let parent = b"pg:1".to_vec();
        let insert = derived_insert_event_id(&parent);
        assert_ne!(insert, parent);
        assert!(insert.starts_with(&parent));
        assert_eq!(derived_insert_event_id(&parent), insert);
    }

    fn tie(row: u64) -> Tie {
        Tie {
            seq: 9,
            ordinal: 3,
            row,
        }
    }

    #[test]
    fn from_wal_copies_before_batch_and_source_txn_and_sets_tie() {
        let meta = WalRowMeta::new(MutationKind::Update, b"e".to_vec(), vec![1, 2])
            .with_source_transaction_id(b"tx".to_vec())
            .with_before(BeforeImage {
                key: b"old".to_vec(),
                row: b"row".to_vec(),
            });
        let mut stamped = meta;
        stamped.stamp_ingest_batch_id(42);
        let event = CdcEvent::from_wal(&stamped, tie(7));
        assert_eq!(event.before.unwrap().key, b"old");
        assert_eq!(event.ingest_batch_id, 42);
        assert_eq!(event.source_transaction_id.as_deref(), Some(b"tx".as_ref()));
        assert_eq!(event.tie, Some(tie(7)));
    }

    #[test]
    fn wal_write_stamps_one_ingest_batch_id_and_sources_cannot_set_it() {
        let a = WalRowMeta::new(MutationKind::Insert, vec![1], vec![1]);
        let b = WalRowMeta::new(MutationKind::Insert, vec![2], vec![1]);
        assert_eq!(a.ingest_batch_id(), 0);
        let part = WalPartMeta::cdc_stamped(vec![a, b], 2, 7).unwrap();
        assert!(part.rows.iter().all(|row| row.ingest_batch_id() == 7));
        let next = WalPartMeta::cdc_stamped(
            vec![WalRowMeta::new(MutationKind::Insert, vec![3], vec![1])],
            1,
            8,
        )
        .unwrap();
        assert_eq!(next.rows[0].ingest_batch_id(), 8);
    }

    #[test]
    fn wal_part_cdc_rejects_empty_token_and_width_change() {
        let empty = WalRowMeta::new(MutationKind::Insert, vec![1], vec![]);
        assert_eq!(
            WalPartMeta::cdc(vec![empty], 1).unwrap_err(),
            WalPartMetaError::EmptyOrderToken
        );
        let mixed = vec![
            WalRowMeta::new(MutationKind::Insert, vec![1], vec![1]),
            WalRowMeta::new(MutationKind::Insert, vec![2], vec![1, 2]),
        ];
        assert_eq!(
            WalPartMeta::cdc(mixed, 2).unwrap_err(),
            WalPartMetaError::OrderTokenWidthChanged {
                expected: 1,
                actual: 2
            }
        );
    }

    #[test]
    fn update_without_before_is_rejected_and_log_names_key_event_and_reason() {
        let meta = WalRowMeta::new(MutationKind::Update, b"eid".to_vec(), vec![1]);
        let err = admit_wal_row(&meta, b"new-key").unwrap_err();
        assert!(matches!(err, WalPartMetaError::UpdateMissingBefore { .. }));
        let msg = err.to_string();
        assert!(msg.contains("no before-image"));
        assert!(msg.contains("eid") || msg.contains(&hex::encode(b"eid")));
        assert!(!msg.contains("entity"));
        assert!(admit_wal_row(
            &WalRowMeta::new(MutationKind::Insert, b"e".to_vec(), vec![1]),
            b"k"
        )
        .is_ok());
        assert!(admit_wal_row(
            &WalRowMeta::new(MutationKind::Snapshot, b"e".to_vec(), vec![1]),
            b"k"
        )
        .is_ok());
        let with_before = WalRowMeta::new(MutationKind::Update, b"e".to_vec(), vec![1])
            .with_before(before_image(&[(b"id", b"1")], b"{\"id\":1}".to_vec()));
        assert!(admit_wal_row(&with_before, b"id=1").is_ok());
    }

    #[test]
    fn before_image_encodes_the_business_key() {
        let image = before_image(&[(b"id", b"1"), (b"rmc", b"eu")], b"{\"id\":1}".to_vec());
        assert_eq!(
            image.key,
            skippr_cdc::encode_business_key(&[(b"id", b"1"), (b"rmc", b"eu")])
        );
        assert_eq!(image.row, b"{\"id\":1}");
    }

    #[test]
    fn pk_projection_copies_update_tie_and_derives_insert_id() {
        let meta = WalRowMeta::new(MutationKind::Update, b"parent".to_vec(), vec![9]).with_before(
            BeforeImage {
                key: b"old".to_vec(),
                row: vec![],
            },
        );
        let mut stamped = meta;
        stamped.stamp_ingest_batch_id(3);
        let event = CdcEvent::from_wal(&stamped, tie(1));
        let halves = project_pk_change(event, b"new");
        assert_eq!(halves.len(), 2);
        assert_eq!(halves[0].mutation, MutationKind::Delete);
        assert_eq!(halves[1].mutation, MutationKind::Insert);
        assert_eq!(halves[0].event_id, b"parent");
        assert_eq!(halves[1].event_id, derived_insert_event_id(b"parent"));
        assert_eq!(halves[0].tie, Some(tie(1)));
        assert_eq!(halves[1].tie, Some(tie(1)));
        assert_eq!(halves[0].order, vec![9]);
        assert_eq!(halves[1].order, vec![9]);
        assert_eq!(halves[0].ingest_batch_id, 3);
        assert_eq!(halves[1].ingest_batch_id, 3);
        assert_ne!(halves[0].event_id, halves[1].event_id);
    }

    #[test]
    fn resolve_business_keys_two_pipelines_same_namespace_are_isolated() {
        let named_a = BTreeMap::from([("orders".into(), vec!["a_id".into()])]);
        let named_b = BTreeMap::from([("orders".into(), vec!["b_id".into()])]);
        let a = resolve_business_keys(&[], &named_a, &HashMap::new());
        let b = resolve_business_keys(&[], &named_b, &HashMap::new());
        assert_eq!(
            a.for_namespace("orders").unwrap().business_key_columns,
            vec!["a_id".to_string()]
        );
        assert_eq!(
            b.for_namespace("orders").unwrap().business_key_columns,
            vec!["b_id".to_string()]
        );
    }

    #[test]
    fn resolve_business_keys_empty_named_uses_source_then_default() {
        let named = BTreeMap::from([("orders".into(), Vec::new())]);
        let source = HashMap::from([("orders".into(), vec!["src_id".into()])]);
        let from_source = resolve_business_keys(&["def_id".into()], &named, &source);
        assert_eq!(
            from_source
                .for_namespace("orders")
                .unwrap()
                .business_key_columns,
            vec!["src_id".to_string()]
        );
        let from_default = resolve_business_keys(&["def_id".into()], &named, &HashMap::new());
        assert_eq!(
            from_default
                .for_namespace("orders")
                .unwrap()
                .business_key_columns,
            vec!["def_id".to_string()]
        );
        assert_eq!(
            from_default
                .for_namespace("discovered")
                .unwrap()
                .business_key_columns,
            vec!["def_id".to_string()]
        );
        assert!(!from_default.namespaces.contains_key("*"));
    }

    #[test]
    fn poisoned_cdc_map_lock_is_error() {
        let lock = RwLock::new(());
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = lock.write().unwrap();
            panic!("poison");
        }));
        assert!(matches!(
            map_lock_result(lock.read()),
            Err(CdcMapError::Poisoned)
        ));
    }

    #[test]
    fn cdc_contracts_sot_deletes_global_namespace_map() {
        let src = include_str!("cdc.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap();
        assert!(!prod.contains("CDC_NAMESPACE_CONTRACTS"));
        assert!(!prod.contains("fn install_query_cdc_contracts"));
        assert!(!prod.contains("fn get_namespace_cdc_contract"));
        assert!(!prod.contains("fn set_global_cdc_contract"));
        assert!(!prod.contains("fn query_cdc_business_keys"));
        assert!(prod.contains("struct CdcContracts"));
        assert!(prod.contains("fn resolve_business_keys"));
        assert!(prod.contains("PIPELINE_CDC_CONTRACTS"));
        assert!(prod.contains("fn install_pipeline_cdc_contracts"));
        assert!(prod.contains("fn reinstall_resolved_contracts"));

        let engine = include_str!("../engine.rs");
        let engine_prod = engine.split("#[cfg(test)]").next().unwrap();
        assert!(engine_prod.contains("resolve_contracts"));
        assert!(engine_prod.contains("cdc_source_key_columns"));
        assert!(engine_prod.contains("install_pipeline_cdc_contracts"));
        assert!(engine_prod.contains("has not declared capabilities"));
        assert!(engine_prod.contains("pipeline_metadata.source_contracts"));
        assert!(engine_prod.contains("has no business keys after resolve_contracts"));
        assert!(!engine_prod.contains("will run in append mode"));
        assert!(!engine_prod.contains("CDC_NAMESPACE_CONTRACTS"));
        assert!(!engine_prod.contains("install_query_cdc_contracts"));

        let tables = include_str!("../sqlrt/tables.rs");
        let tables_prod = tables.split("#[cfg(test)]").next().unwrap();
        assert!(tables_prod.contains("query_namespace_business_keys"));
        assert!(tables_prod.contains("cdc_source_key_columns"));
        assert!(!tables_prod.contains("pipeline_cdc_contracts"));
        assert!(!tables_prod.contains("install_query_cdc_contracts"));

        let ingest = include_str!("../buffer/ingest_buffer.rs");
        assert!(ingest.contains("pipeline_cdc_contracts(&work.pipeline)"));
        assert!(ingest.contains("crate::pipeline_backend::pipeline_key(config)"));
        assert!(!ingest.contains(concat!("ingest_wal_handle()?", ".key()")));

        let source_contract = include_str!("source_contract.rs");
        let apply = source_contract
            .split("pub async fn apply_runtime_source_namespace_contracts")
            .nth(1)
            .expect("apply_runtime_source_namespace_contracts");
        let apply = apply
            .split("pub fn resolved_write_policy_for_namespace")
            .next()
            .unwrap();
        let reinstall = apply
            .find("reinstall_resolved_contracts")
            .expect("reinstall before persist");
        let persist = apply
            .find("persist_pipeline_metadata")
            .expect("persist after reinstall");
        assert!(
            reinstall < persist,
            "CDC map reinstall must commit before persisting source_contracts"
        );
        assert!(source_contract.contains("cdc_source_key_columns"));
    }

    #[test]
    fn reinstall_resolved_contracts_keeps_prior_guarantee() {
        let key = PipelineKey::new("t", "w", "reinstall-keys").unwrap();
        let _ = remove_pipeline_cdc_contracts(&key);
        let mut installed =
            resolve_business_keys(&["id".into()], &BTreeMap::new(), &HashMap::new());
        installed.default.as_mut().unwrap().effective_guarantee =
            EffectiveGuarantee::ExactOnceFinalState;
        install_pipeline_cdc_contracts(key.clone(), installed).unwrap();
        let refreshed = resolve_business_keys(
            &["id".into(), "tenant".into()],
            &BTreeMap::new(),
            &HashMap::new(),
        );
        reinstall_resolved_contracts(key.clone(), refreshed).unwrap();
        let got = pipeline_cdc_contracts(&key).unwrap().unwrap();
        assert_eq!(
            got.default.as_ref().unwrap().business_key_columns,
            vec!["id".to_string(), "tenant".to_string()]
        );
        assert_eq!(
            got.default.as_ref().unwrap().effective_guarantee,
            EffectiveGuarantee::ExactOnceFinalState
        );
        let _ = remove_pipeline_cdc_contracts(&key);
    }

    #[test]
    fn reinstall_does_not_stamp_default_guarantee_onto_new_namespace() {
        let key = PipelineKey::new("t", "w", "reinstall-new-ns").unwrap();
        let _ = remove_pipeline_cdc_contracts(&key);
        let mut installed =
            resolve_business_keys(&["id".into()], &BTreeMap::new(), &HashMap::new());
        installed.default.as_mut().unwrap().effective_guarantee =
            EffectiveGuarantee::ExactOnceFinalState;
        install_pipeline_cdc_contracts(key.clone(), installed).unwrap();
        let named = BTreeMap::from([("orders".into(), vec!["src_id".into()])]);
        reinstall_resolved_contracts(
            key.clone(),
            resolve_business_keys(&["id".into()], &named, &HashMap::new()),
        )
        .unwrap();
        let got = pipeline_cdc_contracts(&key).unwrap().unwrap();
        assert_eq!(
            got.default.as_ref().unwrap().effective_guarantee,
            EffectiveGuarantee::ExactOnceFinalState
        );
        assert_eq!(
            got.for_namespace("orders").unwrap().effective_guarantee,
            EffectiveGuarantee::CdcEncoded
        );
        let _ = remove_pipeline_cdc_contracts(&key);
    }

    #[test]
    fn reinstall_resolved_contracts_rejects_empty() {
        let key = PipelineKey::new("t", "w", "reinstall-empty").unwrap();
        let _ = remove_pipeline_cdc_contracts(&key);
        let installed = resolve_business_keys(&["id".into()], &BTreeMap::new(), &HashMap::new());
        install_pipeline_cdc_contracts(key.clone(), installed).unwrap();
        assert!(matches!(
            reinstall_resolved_contracts(key.clone(), CdcContracts::default()),
            Err(CdcMapError::EmptyContracts)
        ));
        assert!(pipeline_cdc_contracts(&key).unwrap().is_some());
        let _ = remove_pipeline_cdc_contracts(&key);
    }

    #[test]
    fn wal_part_meta_cdc_rejects_empty_rows() {
        assert_eq!(
            WalPartMeta::cdc(Vec::new(), 0).unwrap_err(),
            WalPartMetaError::EmptyCdcRows
        );
    }

    #[test]
    fn wal_part_meta_cdc_rejects_row_count_mismatch() {
        assert_eq!(
            WalPartMeta::cdc(vec![row_meta(1)], 2).unwrap_err(),
            WalPartMetaError::RowCountMismatch {
                expected: 2,
                actual: 1
            }
        );
    }

    #[test]
    fn wal_part_meta_validate_rejects_cdc_rows_on_append() {
        let meta = WalPartMeta {
            kind: WalPartKind::Append,
            row_count: 1,
            rows: vec![row_meta(1)],
        };
        assert_eq!(
            meta.validate().unwrap_err(),
            WalPartMetaError::CdcRowsOnAppend
        );
    }

    #[test]
    fn checkpoint_constructors_enforce_authority_and_kind() {
        let payload = PostgresCheckpoint {
            lsn: 42,
            slot_name: "slot".to_string(),
        };

        let wal = CheckpointEnvelope::wal_owned_source_resume(1, &payload).unwrap();
        assert_eq!(wal.authority, CheckpointAuthority::WalOwnership);
        assert_eq!(wal.kind, CheckpointKind::SourceResume);

        let anchor = CheckpointEnvelope::bootstrap_anchor(1, &payload).unwrap();
        assert_eq!(anchor.authority, CheckpointAuthority::AdvisoryHint);
        assert_eq!(anchor.kind, CheckpointKind::BootstrapAnchor);
    }

    #[test]
    fn test_source_capability_lookup_exhaustive() {
        let names = [
            "Postgres",
            "Mysql",
            "Mssql",
            "Mongodb",
            "Dynamodb",
            "DeltaLake",
            "Kafka",
            "Kinesis",
            "Sqs",
            "Sns",
            "Eventbridge",
            "File",
            "S3",
            "Sftp",
            "HttpClient",
            "Clickhouse",
            "Redshift",
            "Motherduck",
            "Amqp",
            "Mqtt",
            "HttpServer",
            "Otlp",
            "Websocket",
            "Socket",
            "Stdin",
            "Statsd",
            "Pcap",
        ];
        for name in &names {
            assert!(
                source_capabilities::by_name(name).is_some(),
                "missing source capability for '{}'",
                name
            );
        }
    }

    #[test]
    fn test_sink_capability_lookup_exhaustive() {
        let names = [
            "Postgres",
            "Snowflake",
            "Bigquery",
            "Redshift",
            "Databricks",
            "Motherduck",
            "Clickhouse",
            "Synapse",
            "Athena",
            skippr_iceberg_catalog::SkipprLakeConfig::PLUGIN_NAME,
            "AthenaIceberg",
            "Duckdb",
            "S3",
            "Gcs",
            "AzureBlob",
            "File",
            "Sftp",
            "Amqp",
            "Stdout",
        ];
        for name in &names {
            let capability = sink_capabilities::by_name(name).unwrap_or_else(|| {
                panic!("missing sink capability for '{}'", name);
            });
            assert!(
                !matches!(
                    capability.retry_semantics,
                    crate::buffer::compaction_transaction::SinkRetrySemantics::NonRetryable
                ),
                "non-debug sink '{}' must declare retryable/idempotent semantics",
                name
            );
            assert!(
                !matches!(
                    capability.grouping_support,
                    crate::buffer::compaction_transaction::SinkGroupingSupport::None
                ),
                "non-debug sink '{}' must declare grouped compaction support",
                name
            );
        }
    }

    #[test]
    fn test_unknown_source_returns_none() {
        assert!(source_capabilities::by_name("NonExistent").is_none());
    }

    #[test]
    fn test_unknown_sink_returns_none() {
        assert!(sink_capabilities::by_name("NonExistent").is_none());
    }

    #[test]
    fn iceberg_plugin_name_is_unknown() {
        assert!(sink_capabilities::by_name("Iceberg").is_none());
        assert_eq!(
            sink_capabilities::SKIPPRLAKE.name,
            skippr_iceberg_catalog::SkipprLakeConfig::PLUGIN_NAME
        );
        assert_eq!(
            sink_capabilities::by_name(skippr_iceberg_catalog::SkipprLakeConfig::PLUGIN_NAME)
                .map(|c| c.name),
            Some(skippr_iceberg_catalog::SkipprLakeConfig::PLUGIN_NAME)
        );
        assert_eq!(
            sink_capabilities::by_name(sink_capabilities::ATHENA_ICEBERG.name).map(|c| c.name),
            Some(sink_capabilities::ATHENA_ICEBERG.name)
        );
        assert_eq!(
            sink_capabilities::by_name("athenaiceberg").map(|c| c.name),
            Some(sink_capabilities::ATHENA_ICEBERG.name)
        );
        assert_eq!(
            sink_capabilities::by_kind(crate::connect::DataSink::Athena).map(|c| c.name),
            Some(sink_capabilities::ATHENA.name)
        );
        assert!(sink_capabilities::by_name("Azure").is_none());
        assert_eq!(
            sink_capabilities::by_name("azureblob").map(|c| c.name),
            Some(sink_capabilities::AZURE_BLOB.name)
        );
        assert_eq!(
            sink_capabilities::by_name(sink_capabilities::DUCKDB.name).map(|c| c.name),
            Some(sink_capabilities::DUCKDB.name)
        );
        assert_eq!(
            sink_capabilities::by_name("duckdb").map(|c| c.name),
            Some(sink_capabilities::DUCKDB.name)
        );
        assert_ne!(
            sink_capabilities::by_name("Motherduck").map(|c| c.name),
            Some(sink_capabilities::DUCKDB.name)
        );
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        assert!(
            !root.join("plugins/data_sink/iceberg").exists(),
            "data_sink/iceberg must be deleted"
        );
        assert!(
            !root.join("plugins/schema_sink/iceberg").exists(),
            "schema_sink/iceberg must be deleted"
        );
        assert!(
            root.join("plugins/data_sink/athena_iceberg").exists(),
            "data_sink/athena_iceberg must exist"
        );
        assert!(
            !root.join("plugins/schema_sink").exists(),
            "schema_sink plugins must be deleted"
        );
    }

    #[test]
    fn skipprlake_capability_matches_cargo_metadata() {
        let toml = include_str!("../../plugins/data_sink/skipprlake/Cargo.toml");
        assert!(
            toml.contains("plugin_name = \"SkipprLake\""),
            "data-sink crate metadata must use SkipprLake"
        );
        assert!(
            toml.contains("name = \"SkipprLake\""),
            "sink_capability.name must be SkipprLake"
        );
        assert!(
            !toml.contains("plugin_name = \"Iceberg\""),
            "Iceberg plugin key is deleted"
        );
    }

    #[test]
    fn athena_iceberg_capability_matches_cargo_metadata() {
        let toml = include_str!("../../plugins/data_sink/athena_iceberg/Cargo.toml");
        assert!(
            toml.contains("plugin_name = \"AthenaIceberg\""),
            "data-sink crate metadata must use AthenaIceberg"
        );
        assert!(
            toml.contains("name = \"AthenaIceberg\""),
            "sink_capability.name must be AthenaIceberg"
        );
        assert_eq!(sink_capabilities::ATHENA_ICEBERG.name, "AthenaIceberg");
        assert!(
            !toml.contains("plugin_name = \"Iceberg\""),
            "Iceberg plugin key is deleted"
        );
        assert!(
            toml.contains("guarantee_tier = \"ExactOnceCdcEligible\""),
            "AthenaIceberg ships ExactOnce until e2e Athena reads prove otherwise"
        );
    }

    #[test]
    fn duckdb_capability_matches_cargo_metadata() {
        let toml = include_str!("../../plugins/data_sink/duckdb/Cargo.toml");
        assert!(
            toml.contains("plugin_name = \"Duckdb\""),
            "data-sink crate metadata must use Duckdb"
        );
        assert!(toml.contains("name = \"Duckdb\""));
        assert_eq!(sink_capabilities::DUCKDB.name, "Duckdb");
        assert!(toml.contains("guarantee_tier = \"CdcEncodedOnly\""));
        assert!(toml.contains("supports_merge_by_key = false"));
        assert!(toml.contains("supports_replace_partition = false"));
        assert!(toml.contains("supports_replace_table = true"));
        assert!(toml.contains("grouping_support = \"FinalStateBatches\""));
    }

    #[test]
    fn test_postgres_to_postgres_derives_exact_once() {
        let source = source_capabilities::POSTGRES;
        let sink = sink_capabilities::POSTGRES;
        let keys = vec!["id".to_string()];
        match derive_and_validate(&source, &sink, "users", &keys) {
            CompatibilityResult::Compatible(g) => {
                assert_eq!(g, EffectiveGuarantee::ExactOnceFinalState);
            }
            CompatibilityResult::Incompatible(reasons) => {
                panic!("expected compatible, got: {:?}", reasons);
            }
        }
    }

    #[test]
    fn test_stdin_to_postgres_incompatible() {
        let source = source_capabilities::STDIN;
        let sink = sink_capabilities::POSTGRES;
        let keys = vec!["id".to_string()];
        match derive_and_validate(&source, &sink, "events", &keys) {
            CompatibilityResult::Compatible(_) => {
                panic!("expected incompatible for stdin source");
            }
            CompatibilityResult::Incompatible(reasons) => {
                assert!(!reasons.is_empty());
            }
        }
    }

    #[test]
    fn test_mssql_to_iceberg_rejects_exact_once_cdc_until_cdc_exists() {
        let source = source_capabilities::MSSQL;
        let sink = sink_capabilities::SKIPPRLAKE;
        let keys = vec!["id".to_string()];
        match derive_and_validate(&source, &sink, "dbo.orders", &keys) {
            CompatibilityResult::Compatible(_) => {
                panic!("expected incompatible for finite MSSQL snapshot source");
            }
            CompatibilityResult::Incompatible(reasons) => {
                assert!(reasons
                    .iter()
                    .any(|reason| reason.contains("cannot produce CDC metadata")));
            }
        }
    }

    #[test]
    fn test_postgres_to_s3_derives_cdc_encoded() {
        let source = source_capabilities::POSTGRES;
        let sink = sink_capabilities::S3;
        let keys = vec!["id".to_string()];
        match derive_and_validate(&source, &sink, "users", &keys) {
            CompatibilityResult::Compatible(g) => {
                assert_eq!(g, EffectiveGuarantee::CdcEncoded);
            }
            CompatibilityResult::Incompatible(reasons) => {
                panic!("postgres->S3 should derive CdcEncoded, got: {:?}", reasons);
            }
        }
    }

    #[test]
    fn test_postgres_to_iceberg_derives_exact_once() {
        let source = source_capabilities::POSTGRES;
        let sink = sink_capabilities::SKIPPRLAKE;
        let keys = vec!["id".to_string()];
        match derive_and_validate(&source, &sink, "users", &keys) {
            CompatibilityResult::Compatible(g) => {
                assert_eq!(g, EffectiveGuarantee::ExactOnceFinalState);
            }
            CompatibilityResult::Incompatible(reasons) => {
                panic!(
                    "postgres->Iceberg should derive exact once, got: {:?}",
                    reasons
                );
            }
        }
    }

    #[test]
    fn test_dynamodb_to_iceberg_derives_exact_once() {
        let source = source_capabilities::DYNAMODB;
        let sink = sink_capabilities::SKIPPRLAKE;
        let keys = vec!["pk".to_string()];
        match derive_and_validate(&source, &sink, "events", &keys) {
            CompatibilityResult::Compatible(g) => {
                assert_eq!(g, EffectiveGuarantee::ExactOnceFinalState);
            }
            CompatibilityResult::Incompatible(reasons) => {
                panic!(
                    "dynamodb->Iceberg should derive exact once, got: {:?}",
                    reasons
                );
            }
        }
    }

    #[test]
    fn test_exact_once_pair_requires_business_keys() {
        let source = source_capabilities::POSTGRES;
        let sink = sink_capabilities::POSTGRES;
        let keys: Vec<String> = vec![];
        match derive_and_validate(&source, &sink, "users", &keys) {
            CompatibilityResult::Compatible(_) => {
                panic!("expected incompatible without business keys");
            }
            CompatibilityResult::Incompatible(reasons) => {
                assert!(reasons.iter().any(|r| r.contains("business_key_columns")));
            }
        }
    }

    #[test]
    fn test_cdc_encoded_pair_derives_cdc_encoded() {
        let source = source_capabilities::SQS;
        let sink = sink_capabilities::SNOWFLAKE;
        let keys: Vec<String> = vec![];
        match derive_and_validate(&source, &sink, "events", &keys) {
            CompatibilityResult::Compatible(g) => {
                assert_eq!(g, EffectiveGuarantee::CdcEncoded);
            }
            CompatibilityResult::Incompatible(reasons) => {
                panic!("expected cdc-encoded compatible, got: {:?}", reasons);
            }
        }
    }

    #[test]
    fn test_wal_part_meta_serialization_roundtrip() {
        let meta = WalPartMeta {
            kind: WalPartKind::Cdc,
            row_count: 2,
            rows: vec![
                WalRowMeta::new(MutationKind::Insert, vec![1, 2, 3], vec![0, 0, 0, 1]),
                WalRowMeta::new(MutationKind::Delete, vec![4, 5, 6], vec![0, 0, 0, 2]),
            ],
        };
        let bytes = bincode::serialize(&meta).unwrap();
        let decoded: WalPartMeta = bincode::deserialize(&bytes).unwrap();
        assert_eq!(decoded.kind, WalPartKind::Cdc);
        assert_eq!(decoded.row_count, 2);
        assert_eq!(decoded.rows.len(), 2);
        assert_eq!(decoded.rows[0].mutation, MutationKind::Insert);
        assert_eq!(decoded.rows[1].mutation, MutationKind::Delete);
    }

    #[test]
    fn test_checkpoint_envelope_serialization_roundtrip() {
        let envelope = CheckpointEnvelope {
            authority: CheckpointAuthority::WalOwnership,
            kind: CheckpointKind::SourceResume,
            payload_version: 1,
            payload_bytes: vec![10, 20, 30],
        };
        let bytes = bincode::serialize(&envelope).unwrap();
        let decoded: CheckpointEnvelope = bincode::deserialize(&bytes).unwrap();
        assert_eq!(decoded.authority, CheckpointAuthority::WalOwnership);
        assert_eq!(decoded.kind, CheckpointKind::SourceResume);
        assert_eq!(decoded.payload_version, 1);
        assert_eq!(decoded.payload_bytes, vec![10, 20, 30]);
    }

    #[test]
    fn test_checkpoint_envelope_postgres_payload_roundtrip() {
        let payload = PostgresCheckpoint {
            lsn: 0x1234_5678_9abc_def0,
            slot_name: "skippr_slot".to_string(),
        };
        let envelope = CheckpointEnvelope::from_payload(
            CheckpointAuthority::WalOwnership,
            CheckpointKind::BootstrapAnchor,
            1,
            &payload,
        )
        .unwrap();
        let decoded: PostgresCheckpoint = envelope.into_payload().unwrap();
        assert_eq!(decoded.lsn, payload.lsn);
        assert_eq!(decoded.slot_name, payload.slot_name);
    }

    #[test]
    fn test_checkpoint_envelope_kafka_payload_roundtrip() {
        let payload = KafkaCheckpoint {
            topic: "events".to_string(),
            partition: 3,
            offset: 42,
        };
        let envelope = CheckpointEnvelope::from_payload(
            CheckpointAuthority::WalOwnership,
            CheckpointKind::SourceResume,
            1,
            &payload,
        )
        .unwrap();
        let decoded: KafkaCheckpoint = envelope.into_payload().unwrap();
        assert_eq!(decoded.topic, payload.topic);
        assert_eq!(decoded.partition, payload.partition);
        assert_eq!(decoded.offset, payload.offset);
    }

    #[test]
    fn test_checkpoint_envelope_into_payload_wrong_type_errors() {
        let payload = PostgresCheckpoint {
            lsn: 1,
            slot_name: "s".to_string(),
        };
        let envelope = CheckpointEnvelope::from_payload(
            CheckpointAuthority::WalOwnership,
            CheckpointKind::BootstrapAnchor,
            1,
            &payload,
        )
        .unwrap();
        let err = envelope.into_payload::<KafkaCheckpoint>();
        assert!(err.is_err());
    }

    #[test]
    fn file_defaults_parquet_and_accepts_jsonl() {
        assert_eq!(
            sink_capabilities::FILE
                .resolve_format(None, crate::pipeline_type::PipelineType::Ingest, None)
                .unwrap(),
            Some(crate::serdes::output_format::OutputFormat::Parquet)
        );
        assert_eq!(
            sink_capabilities::FILE
                .resolve_format(
                    Some("jsonl"),
                    crate::pipeline_type::PipelineType::Ingest,
                    None,
                )
                .unwrap(),
            Some(crate::serdes::output_format::OutputFormat::Jsonl)
        );
    }

    #[test]
    fn warehouse_sinks_reject_configured_format() {
        let err = sink_capabilities::POSTGRES
            .resolve_format(
                Some("jsonl"),
                crate::pipeline_type::PipelineType::Ingest,
                None,
            )
            .unwrap_err();
        assert!(err.contains("writes rows into tables"));
        assert!(err.contains("Remove `format: jsonl`"));
        assert_eq!(
            sink_capabilities::POSTGRES
                .resolve_format(None, crate::pipeline_type::PipelineType::Ingest, None)
                .unwrap(),
            None
        );
    }

    #[test]
    fn athena_defaults_parquet_and_rejects_jsonl() {
        assert_eq!(
            sink_capabilities::ATHENA
                .resolve_format(None, crate::pipeline_type::PipelineType::Ingest, None)
                .unwrap(),
            Some(crate::serdes::output_format::OutputFormat::Parquet)
        );
        let err = sink_capabilities::ATHENA
            .resolve_format(
                Some("jsonl"),
                crate::pipeline_type::PipelineType::Ingest,
                None,
            )
            .unwrap_err();
        assert!(err.contains("does not support format 'jsonl'"));
    }

    fn copy_identity_sink(kind: crate::connect::DataSink) -> bool {
        use crate::connect::DataSink::*;
        match kind {
            S3 | Gcs | AzureBlob | File | Sftp => true,
            Amqp | Athena | AthenaIceberg | Bigquery | Clickhouse | Databricks | Duckdb | Kafka
            | Motherduck | Postgres | Redshift | SkipprLake | Snowflake | Stdout | Synapse => false,
        }
    }

    #[test]
    fn every_catalogued_sink_is_copy_identity_or_fail_closed() {
        use crate::connect::DataSink::*;
        use crate::pipeline_type::PipelineType;
        use crate::serdes::input_format::InputFormat;
        use crate::serdes::output_format::OutputFormat;
        let kinds = [
            Amqp,
            Athena,
            AthenaIceberg,
            AzureBlob,
            Bigquery,
            Clickhouse,
            Databricks,
            Duckdb,
            File,
            Gcs,
            Kafka,
            Motherduck,
            Postgres,
            Redshift,
            S3,
            Sftp,
            SkipprLake,
            Snowflake,
            Stdout,
            Synapse,
        ];
        for kind in kinds {
            let cap = sink_capabilities::by_kind(kind).expect(kind.plugin_name());
            let identity = OutputFormat::supports_copy_identity(cap.supported_formats);
            assert_eq!(identity, copy_identity_sink(kind), "{}", cap.name);
            let resolved = cap.resolve_format(None, PipelineType::Copy, Some(InputFormat::Json));
            if identity {
                assert_eq!(
                    resolved
                        .as_ref()
                        .map_err(|err| format!("{}: {err}", cap.name)),
                    Ok(&Some(OutputFormat::Jsonl)),
                    "{}",
                    cap.name
                );
            } else {
                assert!(
                    resolved.is_err(),
                    "{} should fail closed for type: copy, got {resolved:?}",
                    cap.name
                );
            }
        }
    }

    #[test]
    fn clickhouse_uses_eight_sessions_and_no_tombstone_tables() {
        assert_eq!(sink_capabilities::CLICKHOUSE.max_sessions_per_child, 8);
        assert!(!sink_capabilities::CLICKHOUSE.can_maintain_tombstone_tables);
        assert!(!sink_capabilities::CLICKHOUSE.can_compare_order_tokens);
        assert_eq!(
            sink_capabilities::CLICKHOUSE.guarantee_tier,
            SinkGuaranteeTier::CdcEncodedOnly
        );
        assert_eq!(sink_capabilities::SKIPPRLAKE.max_sessions_per_child, 8);
        assert_eq!(sink_capabilities::ATHENA_ICEBERG.max_sessions_per_child, 8);
    }

    #[test]
    fn stdout_amqp_and_kafka_default_jsonl() {
        assert_eq!(
            sink_capabilities::STDOUT
                .resolve_format(None, crate::pipeline_type::PipelineType::Ingest, None)
                .unwrap(),
            Some(crate::serdes::output_format::OutputFormat::Jsonl)
        );
        assert_eq!(
            sink_capabilities::AMQP
                .resolve_format(None, crate::pipeline_type::PipelineType::Ingest, None)
                .unwrap(),
            Some(crate::serdes::output_format::OutputFormat::Jsonl)
        );
        assert_eq!(
            sink_capabilities::KAFKA
                .resolve_format(None, crate::pipeline_type::PipelineType::Ingest, None)
                .unwrap(),
            Some(crate::serdes::output_format::OutputFormat::Jsonl)
        );
        assert!(sink_capabilities::KAFKA.supports_transactions);
        assert_eq!(sink_capabilities::KAFKA.max_sessions_per_child, 8);
        assert_eq!(
            sink_capabilities::KAFKA
                .resolve_format(
                    Some("avro"),
                    crate::pipeline_type::PipelineType::Ingest,
                    None
                )
                .unwrap(),
            Some(crate::serdes::output_format::OutputFormat::Jsonl)
        );
        assert_eq!(
            sink_capabilities::KAFKA
                .resolve_format(
                    Some("debezium_json"),
                    crate::pipeline_type::PipelineType::Ingest,
                    None
                )
                .unwrap(),
            Some(crate::serdes::output_format::OutputFormat::Jsonl)
        );
    }

    #[test]
    fn sync_phase_snapshot_when_append_only_and_finite_source() {
        assert_eq!(
            derive_sync_phase(&[], true, SourceIngestPhase::SnapshotOrFiniteBatch),
            SyncPhase::Snapshot
        );
    }

    #[test]
    fn sync_phase_live_when_append_only_and_live_source() {
        assert_eq!(
            derive_sync_phase(&[], true, SourceIngestPhase::LiveStream),
            SyncPhase::LiveCdc
        );
    }

    #[test]
    fn sync_phase_snapshot_when_all_snapshot_mutations() {
        assert_eq!(
            derive_sync_phase(
                &[MutationKind::Snapshot, MutationKind::Snapshot],
                false,
                SourceIngestPhase::LiveStream
            ),
            SyncPhase::Snapshot
        );
        assert_eq!(
            derive_sync_phase(
                &[MutationKind::Snapshot],
                false,
                SourceIngestPhase::SnapshotOrFiniteBatch
            ),
            SyncPhase::Snapshot
        );
    }

    #[test]
    fn sync_phase_live_on_update_or_delete() {
        assert_eq!(
            derive_sync_phase(
                &[MutationKind::Snapshot, MutationKind::Update],
                false,
                SourceIngestPhase::SnapshotOrFiniteBatch
            ),
            SyncPhase::LiveCdc
        );
        assert_eq!(
            derive_sync_phase(
                &[MutationKind::Delete],
                false,
                SourceIngestPhase::SnapshotOrFiniteBatch
            ),
            SyncPhase::LiveCdc
        );
    }

    #[test]
    fn sync_phase_insert_follows_source_phase() {
        assert_eq!(
            derive_sync_phase(
                &[MutationKind::Insert],
                false,
                SourceIngestPhase::SnapshotOrFiniteBatch
            ),
            SyncPhase::Snapshot
        );
        assert_eq!(
            derive_sync_phase(
                &[MutationKind::Insert],
                false,
                SourceIngestPhase::LiveStream
            ),
            SyncPhase::LiveCdc
        );
    }

    #[test]
    fn sync_phase_cdc_without_rows_is_live() {
        assert_eq!(
            derive_sync_phase(&[], false, SourceIngestPhase::SnapshotOrFiniteBatch),
            SyncPhase::LiveCdc
        );
    }

    #[test]
    fn ingest_phase_promotes_to_live_and_never_demotes() {
        let key = PipelineKey::new("t", "w", "ingest-phase").unwrap();
        install_pipeline_ingest_phase(key.clone(), SourceIngestPhase::SnapshotOrFiniteBatch)
            .unwrap();
        assert_eq!(
            observe_pipeline_ingest_mutations(key.clone(), &[MutationKind::Snapshot]).unwrap(),
            SourceIngestPhase::SnapshotOrFiniteBatch
        );
        assert_eq!(
            observe_pipeline_ingest_mutations(key.clone(), &[MutationKind::Insert]).unwrap(),
            SourceIngestPhase::LiveStream
        );
        assert_eq!(
            observe_pipeline_ingest_mutations(key.clone(), &[MutationKind::Snapshot]).unwrap(),
            SourceIngestPhase::LiveStream
        );
        remove_pipeline_ingest_phase(&key).unwrap();
    }

    #[test]
    fn missing_ingest_phase_is_live_stream() {
        let key = PipelineKey::new("t", "w", "missing-phase").unwrap();
        let _ = remove_pipeline_ingest_phase(&key);
        assert_eq!(
            pipeline_ingest_phase(&key).unwrap(),
            SourceIngestPhase::LiveStream
        );
    }

    fn apply_ctx(contract: Option<NamespaceContract>) -> SyncContext {
        let rows = vec![WalRowMeta::new(MutationKind::Insert, vec![1], vec![1])];
        SyncContext {
            part_meta: WalPartMeta::cdc(rows, 1).unwrap(),
            contract,
            ties: vec![(1, 0, 0)],
        }
    }

    #[test]
    fn require_contract_rejects_missing_and_empty_keys() {
        let err = apply_ctx(None).require_contract().unwrap_err();
        assert!(err.to_string().contains("business_key_columns"), "{err}");
        assert!(apply_ctx(Some(keys_contract("ns".into(), vec![])))
            .require_contract()
            .is_err());
        let ok = apply_ctx(Some(keys_contract("ns".into(), vec!["id".into()])));
        assert_eq!(ok.require_contract().unwrap().business_key_columns, ["id"]);
    }

    #[test]
    fn apply_sinks_do_not_fall_back_to_append() {
        const SINKS: &[&str] = &[
            include_str!("../../plugins/data_sink/postgres/src/postgres.rs"),
            include_str!("../../plugins/data_sink/snowflake/src/snowflake.rs"),
            include_str!("../../plugins/data_sink/bigquery/src/bigquery.rs"),
            include_str!("../../plugins/data_sink/redshift/src/redshift.rs"),
            include_str!("../../plugins/data_sink/databricks/src/databricks.rs"),
            include_str!("../../plugins/data_sink/synapse/src/synapse.rs"),
            include_str!("../../plugins/data_sink/motherduck/src/motherduck.rs"),
            include_str!("../../plugins/data_sink/clickhouse/src/clickhouse.rs"),
            include_str!("../../crates/skippr-iceberg-writer/src/lib.rs"),
        ];
        for src in SINKS {
            let prod = src
                .split("\n#[cfg(test)]\nmod tests {")
                .next()
                .unwrap_or(src);
            assert!(
                prod.contains("require_contract"),
                "CDC apply must call SyncContext::require_contract"
            );
            assert!(
                !prod.contains("falling back to append"),
                "CDC apply must not append"
            );
            assert!(
                !prod.contains("committing encoded CDC rows"),
                "Iceberg CDC apply must not encoded-append"
            );
            assert!(
                !prod.contains("exact_once_cdc"),
                "Iceberg CDC apply must not gate on ExactOnceFinalState"
            );
        }
        let host = include_str!("../runtime_plugins/host.rs");
        let prod = host.split("#[cfg(test)]").next().expect("host production");
        assert!(!prod.contains("Err(_) => crate::plugins::cdc::SyncPhase::LiveCdc"));
        let ingest = include_str!("../buffer/ingest_buffer.rs");
        let ingest_prod = ingest
            .split("\n#[cfg(test)]\nmod tests {")
            .next()
            .expect("ingest_buffer production");
        assert!(
            !ingest_prod.contains("pipeline_ingest_phase(&key).ok()"),
            "compaction grouping must not swallow ingest-phase poison"
        );
        const WRAPPERS: &[&str] = &[
            include_str!("../../plugins/data_sink/file/src/main.rs"),
            include_str!("../../plugins/data_sink/gcs/src/gcs.rs"),
            include_str!("../../plugins/data_sink/athena/src/athena.rs"),
            include_str!("../../plugins/data_sink/sftp/src/sftp.rs"),
            include_str!("../../plugins/data_sink/azure-blob/src/azure_blob.rs"),
        ];
        for src in WRAPPERS {
            let prod = src
                .split("\n#[cfg(test)]\nmod tests {")
                .next()
                .unwrap_or(src);
            assert!(
                prod.contains("derive_sync_phase_from_ctx"),
                "DataSink::sync must derive SyncPhase"
            );
            assert!(
                !prod.contains("cdc_ctx,\n                source_contract: None,\n                sync_phase: skippr_runtime_sdk::plugins::cdc::SyncPhase::LiveCdc"),
                "DataSink::sync must not hardcode LiveCdc"
            );
        }
    }
}
