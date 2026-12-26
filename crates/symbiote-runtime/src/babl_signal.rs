//! Causal `symbiote-babl` `Observed` signal emission, subgraph binding,
//! injectable [`SignalLogStore`] port, [`EventLogSoftLimitObserver`], and
//! durable single-writer append-only JSONL persistence.

use std::collections::BTreeMap;
#[cfg(feature = "serde")]
use std::fs::{self, File, OpenOptions, TryLockError};
#[cfg(feature = "serde")]
use std::io;
#[cfg(feature = "serde")]
use std::path::{Path, PathBuf};

use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, CrateName, FormatVersion as BablFormatVersion,
    GitOid, LinkedTags, ObservationPayload, PreventionLayer, RequirementTag, SignalBody,
    SignalEvent, SignalEventParams, SignalLog, SignalSource, SignalSummary, WorkStratum,
};
#[cfg(feature = "serde")]
use symbiote_event_log::CausalDepth;
use symbiote_event_log::{Accepted, EventCapacity, EventId};

use crate::domain::LogTailHealth;
use crate::soft_limit::{
    BoundedResourceKind, RecordingSoftLimitObserver, SoftLimitCrossing, SoftLimitObserver,
};

/// File name of the append-only `babl-f` JSONL causal signal log.
pub const BABL_SIGNAL_LOG_FILE_NAME: &str = "babl_signals.jsonl";

/// Dedicated [`EventId`] producer identifier for `SignalSource::SoftLimit` observations (`10`).
pub const SOFT_LIMIT_PRODUCER_ID: u16 = 10;

/// Dedicated [`EventId`] producer identifier for `SignalSource::RunPlanTelemetry` observations (`11`).
pub const RUN_PLAN_TELEMETRY_PRODUCER_ID: u16 = 11;

/// Maximum permitted byte length of one JSONL line in `babl_signals.jsonl` (`64 KiB`).
pub const MAX_BABL_SIGNAL_LINE_BYTES: usize = 65_536;

/// Validated zero-padded 40-hex fallback commit OID used when no Git repository HEAD is present.
pub const FALLBACK_COMMIT_OID_HEX: &str = "0000000000000000000000000000000000000000";

/// Resolve `candidate` into a validated [`GitOid`], falling back to [`FALLBACK_COMMIT_OID_HEX`]
/// when `candidate` is absent or invalid.
#[must_use]
pub fn resolve_commit_oid(candidate: Option<&str>) -> Option<GitOid> {
    candidate
        .and_then(|raw| GitOid::try_new(raw).ok())
        .or_else(|| GitOid::try_new(FALLBACK_COMMIT_OID_HEX).ok())
}

/// Return the static owning workspace crates and declared Gherkin requirement tags
/// for a [`BoundedResourceKind`] soft-limit crossing.
#[must_use]
pub const fn soft_limit_subgraph_spec(
    resource: BoundedResourceKind,
) -> (&'static [&'static str], &'static [&'static str]) {
    match resource {
        BoundedResourceKind::AcceptedEvents | BoundedResourceKind::RejectedEvents => {
            (&["symbiote-event-log", "symbiote-runtime"], &["@BABL-09", "@EL-01"])
        }
        BoundedResourceKind::ContextTotalBytes | BoundedResourceKind::ContextStoreEntries => {
            (&["symbiote-context", "symbiote-runtime"], &["@BABL-09", "@CTX-001"])
        }
        BoundedResourceKind::TransitionOutputs => {
            (&["symbiote-petri", "symbiote-runtime"], &["@BABL-09", "@PETRI-01"])
        }
        BoundedResourceKind::UnconfirmedRuns => {
            (&["symbiote-adapter-cli", "symbiote-runtime"], &["@BABL-09", "@ACLI-01"])
        }
        BoundedResourceKind::StoredRefusalsOfJob => {
            (&["symbiote-runtime"], &["@BABL-09", "@RT-01"])
        }
    }
}

/// Build validated `(AffectedCrates, LinkedTags)` collections from raw crate and tag slices,
/// discarding invalid entries and failing closed to empty lists on duplicates or overflow.
#[must_use]
pub fn build_signal_subgraph(crates: &[&str], tags: &[&str]) -> (AffectedCrates, LinkedTags) {
    let parsed_crates: Vec<CrateName> =
        crates.iter().filter_map(|raw| CrateName::try_new((*raw).to_owned()).ok()).collect();
    let parsed_tags: Vec<RequirementTag> =
        tags.iter().filter_map(|raw| RequirementTag::parse(raw).ok()).collect();
    let affected_crates = AffectedCrates::try_new(parsed_crates).unwrap_or_default();
    let linked_tags = LinkedTags::try_new(parsed_tags).unwrap_or_default();
    (affected_crates, linked_tags)
}

/// Return the validated owning [`AffectedCrates`] and [`LinkedTags`] subgraph for `resource`.
#[must_use]
pub fn soft_limit_subgraph(resource: BoundedResourceKind) -> (AffectedCrates, LinkedTags) {
    let (crates, tags) = soft_limit_subgraph_spec(resource);
    build_signal_subgraph(crates, tags)
}

/// Construct a validated `ClaimStatus::Observed`, `SignalSource::SoftLimit` [`SignalEvent`]
/// bound to the owning crate and requirement-tag subgraph for `crossing`.
#[must_use]
pub fn build_soft_limit_signal_event(
    crossing: SoftLimitCrossing,
    commit_oid: GitOid,
    causal_parents: CausalParents,
) -> Option<SignalEvent> {
    let (affected_crates, linked_tags) = soft_limit_subgraph(crossing.resource());
    SignalSummary::try_new(crossing.to_string()).ok().and_then(|summary| {
        SignalEvent::try_new(SignalEventParams {
            format_version: BablFormatVersion::V1,
            source: SignalSource::SoftLimit,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Observed,
            commit_oid,
            affected_crates,
            linked_tags,
            causal_parents,
            body: SignalBody::Observation(ObservationPayload {
                summary,
                target_layer: Some(PreventionLayer::BoundaryProof),
                witness: None,
            }),
        })
        .ok()
    })
}

/// Fail-closed error returned when persisting or replaying a `babl-f` causal signal log.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BablSignalLogError {
    /// A JSONL line exceeded the bounded line-byte ceiling.
    #[error("babl signal log line {line} exceeds maximum {max} bytes")]
    LineTooLong {
        /// 1-based line number in the JSONL file.
        line: usize,
        /// Configured maximum byte length.
        max: usize,
    },
    /// A JSONL line failed JSON decoding, `FormatVersion` discrimination, or `SignalEvent` checks.
    #[error("invalid babl signal log line {line}: {detail}")]
    InvalidLine {
        /// 1-based line number in the JSONL file.
        line: usize,
        /// Validation or decoding detail.
        detail: String,
    },
    /// Causal admission into [`SignalLog`] refused the signal.
    #[error("causal signal admission refused at line {line}: {detail}")]
    CausalAdmission {
        /// 1-based line number in the JSONL file.
        line: usize,
        /// Underlying causal refusal description.
        detail: String,
    },
    /// Persisted `CausalDepth` disagreed with the replayed causal graph depth.
    #[error("causal depth mismatch at line {line}: recorded {recorded}, computed {computed}")]
    DepthMismatch {
        /// 1-based line number in the JSONL file.
        line: usize,
        /// Depth stored in the JSONL line.
        recorded: u16,
        /// View-independent depth computed during replay.
        computed: u16,
    },
    /// Another active writer currently holds the exclusive single-writer lock.
    #[error("exclusive babl signal log lock is held by another writer")]
    LockHeld,
    /// Store was poisoned after an append and its rollback truncation both failed.
    #[error("babl signal log store is poisoned after failed write rollback")]
    Poisoned,
    /// Filesystem or simulated persistence I/O failed while opening, reading, appending, or syncing.
    #[error("babl signal log I/O error ({op}): {detail}")]
    Io {
        /// Operation that failed.
        op: &'static str,
        /// Underlying OS or simulated error text.
        detail: String,
    },
}

type ProducerHeads = BTreeMap<u16, (u64, EventId)>;

/// Validate and allocate the next monotonic [`EventId`] for `producer` against
/// a signal log of `current_len` events and `next_seq` sequence head.
///
/// # Errors
///
/// Returns [`BablSignalLogError::CausalAdmission`] when `producer` is zero or
/// `next_seq` violates [`EventId`] bounds.
pub fn allocate_next_signal_id(
    current_len: usize,
    next_seq: u64,
    producer: u16,
) -> Result<EventId, BablSignalLogError> {
    EventId::try_new(producer, next_seq).map_err(|err| BablSignalLogError::CausalAdmission {
        line: current_len + 1,
        detail: format!("{err:?}"),
    })
}

/// Injectable durable persistence boundary for append-only `symbiote-babl`
/// causal [`SignalEvent`] logs.
///
/// Implementations enforce single-writer exclusive access, monotonic
/// per-producer `EventId` sequencing, causal admission through [`SignalLog`],
/// atomic append-and-sync durability (or rollback/poisoning on failure), and
/// deterministic torn-tail recovery on reopen.
pub trait SignalLogStore: core::fmt::Debug {
    /// Borrow the validated in-memory causal [`SignalLog`] mirror.
    fn signal_log(&self) -> &SignalLog;

    /// Return the next monotonic `LocalSeq` that will be allocated for `producer`.
    fn next_seq_for(&self, producer: u16) -> u64;

    /// Return the most recent admitted [`EventId`] for `producer`, if any.
    fn last_event_for(&self, producer: u16) -> Option<EventId>;

    /// Return the [`LogTailHealth`] observed when the store was opened or recovered.
    fn tail_health(&self) -> LogTailHealth;

    /// Admit `(id, event)` into the causal [`SignalLog`] and persist it durably.
    ///
    /// # Errors
    ///
    /// Returns [`BablSignalLogError`] on causal refusal, lock contention,
    /// poisoned-store refusal, or persistence I/O failure without mutating
    /// [`Self::signal_log`] when persistence fails.
    fn append_event(
        &mut self,
        id: EventId,
        event: SignalEvent,
    ) -> Result<Accepted<SignalEvent>, BablSignalLogError>;

    /// Allocate the next monotonic [`EventId`] for `producer` and durably persist `event`.
    ///
    /// # Errors
    ///
    /// Returns [`BablSignalLogError`] if `producer` is zero, causal admission
    /// fails, or persistence fails.
    fn append_next(
        &mut self,
        producer: u16,
        event: SignalEvent,
    ) -> Result<Accepted<SignalEvent>, BablSignalLogError>;
}

/// Pure deterministic in-memory [`SignalLogStore`] with zero filesystem I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InMemorySignalLogStore {
    log: SignalLog,
    producer_heads: ProducerHeads,
    tail_health: LogTailHealth,
}

impl Default for InMemorySignalLogStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemorySignalLogStore {
    /// Construct an empty [`InMemorySignalLogStore`] with default capacities.
    #[must_use]
    pub fn new() -> Self {
        Self::with_log(SignalLog::with_defaults())
    }

    /// Construct an empty [`InMemorySignalLogStore`] with explicit [`EventCapacity`] limits.
    #[must_use]
    pub fn with_capacity(max_events: EventCapacity, max_rejected: EventCapacity) -> Self {
        Self::with_log(SignalLog::new(max_events, max_rejected))
    }

    /// Wrap an existing validated [`SignalLog`], deriving per-producer sequence heads.
    #[must_use]
    pub fn with_log(log: SignalLog) -> Self {
        let mut producer_heads = ProducerHeads::new();
        for accepted in log.accepted() {
            let id = accepted.id();
            let _ = producer_heads.insert(*id.producer(), (*id.seq(), id));
        }
        Self { log, producer_heads, tail_health: LogTailHealth::Clean }
    }
}

impl SignalLogStore for InMemorySignalLogStore {
    fn signal_log(&self) -> &SignalLog {
        &self.log
    }

    fn next_seq_for(&self, producer: u16) -> u64 {
        self.producer_heads.get(&producer).map_or(1, |(seq, _)| seq.saturating_add(1))
    }

    fn last_event_for(&self, producer: u16) -> Option<EventId> {
        self.producer_heads.get(&producer).map(|(_, id)| *id)
    }

    fn tail_health(&self) -> LogTailHealth {
        self.tail_health
    }

    fn append_event(
        &mut self,
        id: EventId,
        event: SignalEvent,
    ) -> Result<Accepted<SignalEvent>, BablSignalLogError> {
        let line_no = self.log.len() + 1;
        let accepted = self.log.admit(id, event).map_err(|err| {
            BablSignalLogError::CausalAdmission { line: line_no, detail: format!("{err:?}") }
        })?;
        let admitted_id = accepted.id();
        let _ =
            self.producer_heads.insert(*admitted_id.producer(), (*admitted_id.seq(), admitted_id));
        Ok(accepted)
    }

    fn append_next(
        &mut self,
        producer: u16,
        event: SignalEvent,
    ) -> Result<Accepted<SignalEvent>, BablSignalLogError> {
        allocate_next_signal_id(self.log.len(), self.next_seq_for(producer), producer)
            .and_then(|id| self.append_event(id, event))
    }
}

/// Explicit `format_version: 1` JSONL line wrapping one admitted causal [`SignalEvent`].
#[cfg(feature = "serde")]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "BablSignalLogRecordWireDto")]
pub struct BablSignalLogRecord {
    format_version: BablFormatVersion,
    event_id: EventId,
    depth: CausalDepth,
    event: SignalEvent,
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BablSignalLogRecordWireDto {
    format_version: u8,
    event_id: EventId,
    depth: CausalDepth,
    event: SignalEvent,
}

#[cfg(feature = "serde")]
impl TryFrom<BablSignalLogRecordWireDto> for BablSignalLogRecord {
    type Error = symbiote_babl::UnsupportedFormatVersion;

    fn try_from(dto: BablSignalLogRecordWireDto) -> Result<Self, Self::Error> {
        let format_version = BablFormatVersion::decode_wire(dto.format_version)?;
        Ok(Self { format_version, event_id: dto.event_id, depth: dto.depth, event: dto.event })
    }
}

#[cfg(feature = "serde")]
impl BablSignalLogRecord {
    /// Wrap an admitted [`Accepted<SignalEvent>`] with explicit `FormatVersion::V1`.
    #[must_use]
    pub fn from_accepted(accepted: &Accepted<SignalEvent>) -> Self {
        Self {
            format_version: BablFormatVersion::V1,
            event_id: accepted.id(),
            depth: accepted.depth(),
            event: accepted.payload().clone(),
        }
    }

    /// Return the explicit [`BablFormatVersion`] discriminator (`1`).
    #[must_use]
    pub const fn format_version(&self) -> BablFormatVersion {
        self.format_version
    }

    /// Return the admitted causal [`EventId`].
    #[must_use]
    pub const fn event_id(&self) -> EventId {
        self.event_id
    }

    /// Return the admitted view-independent [`CausalDepth`].
    #[must_use]
    pub const fn depth(&self) -> CausalDepth {
        self.depth
    }

    /// Borrow the validated [`SignalEvent`] payload.
    #[must_use]
    pub const fn event(&self) -> &SignalEvent {
        &self.event
    }
}

/// Encode an admitted [`Accepted<SignalEvent>`] as a single JSON line with explicit
/// `format_version: 1` (without trailing newline).
#[cfg(feature = "serde")]
#[must_use]
pub fn encode_babl_signal_record(accepted: &Accepted<SignalEvent>) -> String {
    serde_json::to_string(&BablSignalLogRecord::from_accepted(accepted)).unwrap_or_default()
}

/// Decode one JSONL line into a validated [`BablSignalLogRecord`] fail-closed.
///
/// # Errors
///
/// Returns [`BablSignalLogError::InvalidLine`] on malformed JSON, unsupported
/// `format_version`, unknown fields, or `SignalEvent` invariant violations.
#[cfg(feature = "serde")]
pub fn decode_babl_signal_record(
    line: &str,
    line_no: usize,
) -> Result<BablSignalLogRecord, BablSignalLogError> {
    serde_json::from_str(line)
        .map_err(|err| BablSignalLogError::InvalidLine { line: line_no, detail: err.to_string() })
}

/// Replay a `babl-f` JSONL string into a validated [`SignalLog`] under default limits.
///
/// # Errors
///
/// Returns [`BablSignalLogError`] on over-length lines, invalid wire payloads,
/// causal admission refusals, or mismatched `CausalDepth` metadata.
#[cfg(feature = "serde")]
pub fn decode_babl_signal_log(content: &str) -> Result<SignalLog, BablSignalLogError> {
    decode_babl_signal_log_with_limits(
        content,
        MAX_BABL_SIGNAL_LINE_BYTES,
        EventCapacity::MAX,
        EventCapacity::MAX,
    )
    .map(|(log, _)| log)
}

#[cfg(feature = "serde")]
fn replay_complete_signal_line(
    raw_line: &str,
    line_no: usize,
    max_line_bytes: usize,
    log: &mut SignalLog,
    heads: &mut ProducerHeads,
) -> Result<(), BablSignalLogError> {
    if raw_line.trim().is_empty() {
        return Ok(());
    }
    if raw_line.len() > max_line_bytes {
        return Err(BablSignalLogError::LineTooLong { line: line_no, max: max_line_bytes });
    }
    let record = decode_babl_signal_record(raw_line, line_no)?;
    let accepted = log.admit(record.event_id(), record.event().clone()).map_err(|err| {
        BablSignalLogError::CausalAdmission { line: line_no, detail: format!("{err:?}") }
    })?;
    if accepted.depth() != record.depth() {
        return Err(BablSignalLogError::DepthMismatch {
            line: line_no,
            recorded: record.depth().as_u16(),
            computed: accepted.depth().as_u16(),
        });
    }
    let id = accepted.id();
    let _ = heads.insert(*id.producer(), (*id.seq(), id));
    Ok(())
}

/// Replay a `babl-f` JSONL string into a validated [`SignalLog`] with explicit
/// line-byte and [`EventCapacity`] bounds, returning the latest `(seq, EventId)`
/// per producer.
///
/// # Errors
///
/// Returns [`BablSignalLogError`] on over-length lines, invalid wire payloads,
/// causal admission refusals, or mismatched `CausalDepth` metadata.
#[cfg(feature = "serde")]
pub fn decode_babl_signal_log_with_limits(
    content: &str,
    max_line_bytes: usize,
    max_events: EventCapacity,
    max_rejected: EventCapacity,
) -> Result<(SignalLog, ProducerHeads), BablSignalLogError> {
    let mut log = SignalLog::new(max_events, max_rejected);
    let mut heads: ProducerHeads = BTreeMap::new();
    for (idx, raw_line) in content.lines().enumerate() {
        replay_complete_signal_line(raw_line, idx + 1, max_line_bytes, &mut log, &mut heads)?;
    }
    Ok((log, heads))
}

#[cfg(feature = "serde")]
struct ReplayedSignalBytes {
    log: SignalLog,
    heads: ProducerHeads,
    committed_len: u64,
    tail_health: LogTailHealth,
}

#[cfg(feature = "serde")]
fn decode_babl_signal_log_bytes_with_limits(
    bytes: &[u8],
    max_line_bytes: usize,
    max_events: EventCapacity,
    max_rejected: EventCapacity,
) -> Result<ReplayedSignalBytes, BablSignalLogError> {
    let mut log = SignalLog::new(max_events, max_rejected);
    let mut heads: ProducerHeads = BTreeMap::new();
    let mut offset = 0usize;
    let mut line_no = 0usize;

    while let Some(rel_nl) = bytes[offset..].iter().position(|&b| b == b'\n') {
        line_no += 1;
        let line_end = offset + rel_nl;
        let line_bytes =
            bytes[offset..line_end].strip_suffix(b"\r").unwrap_or(&bytes[offset..line_end]);
        let raw_line = core::str::from_utf8(line_bytes).map_err(|err| {
            BablSignalLogError::InvalidLine { line: line_no, detail: err.to_string() }
        })?;
        replay_complete_signal_line(raw_line, line_no, max_line_bytes, &mut log, &mut heads)?;
        offset = line_end + 1;
    }

    let committed_len = u64::try_from(offset).unwrap_or(u64::MAX);
    let tail_health =
        if offset < bytes.len() { LogTailHealth::TornTrailingLine } else { LogTailHealth::Clean };
    Ok(ReplayedSignalBytes { log, heads, committed_len, tail_health })
}

#[cfg(feature = "serde")]
fn io_signal_err(op: &'static str, err: &io::Error) -> BablSignalLogError {
    BablSignalLogError::Io { op, detail: err.to_string() }
}

#[cfg(feature = "serde")]
fn map_signal_try_lock_error(err: TryLockError) -> BablSignalLogError {
    match err {
        TryLockError::WouldBlock => BablSignalLogError::LockHeld,
        TryLockError::Error(io_err) => io_signal_err("lock", &io_err),
    }
}

#[cfg(feature = "serde")]
fn ensure_signal_parent_dir(path: &Path) -> Result<(), BablSignalLogError> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    fs::create_dir_all(parent).map_err(|err| io_signal_err("create_dir_all", &err))
}

#[cfg(feature = "serde")]
fn map_sync_err(res: io::Result<()>) -> Result<(), BablSignalLogError> {
    res.map_err(|err| io_signal_err("sync", &err))
}

#[cfg(feature = "serde")]
fn sync_signal_file(file: &File) -> Result<(), BablSignalLogError> {
    map_sync_err(crate::sync_probe::sync_data(file))
}

#[cfg(feature = "serde")]
fn decode_babl_signal_reader_with_limits(
    reader: &mut dyn io::Read,
    max_line_bytes: usize,
    max_events: EventCapacity,
    max_rejected: EventCapacity,
) -> Result<ReplayedSignalBytes, BablSignalLogError> {
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).map_err(|err| io_signal_err("read", &err))?;
    decode_babl_signal_log_bytes_with_limits(&bytes, max_line_bytes, max_events, max_rejected)
}

#[cfg(feature = "serde")]
fn truncate_signal_tail(file: &mut File, committed_len: u64) -> Result<(), BablSignalLogError> {
    crate::sync_probe::truncate_and_sync_file(file, committed_len)
        .map(|_| ())
        .map_err(|err| io_signal_err("truncate", &err))
}

#[cfg(feature = "serde")]
fn append_bytes_and_sync(file: &mut File, bytes: &[u8]) -> Result<(), BablSignalLogError> {
    crate::sync_probe::write_and_sync_file(file, bytes)
        .map(|_| ())
        .map_err(|err| io_signal_err("write", &err))
}

#[cfg(feature = "serde")]
#[derive(Debug)]
struct SignalFileLock(File);

#[cfg(feature = "serde")]
impl SignalFileLock {
    fn lock_exclusive(file: File) -> Result<Self, BablSignalLogError> {
        file.try_lock().map_err(map_signal_try_lock_error).map(|()| Self(file))
    }

    const fn as_file(&self) -> &File {
        &self.0
    }

    const fn as_file_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

#[cfg(feature = "serde")]
impl Drop for SignalFileLock {
    fn drop(&mut self) {
        drop(self.0.unlock());
    }
}

/// Durable single-writer append-only `babl-f` JSONL [`SignalLogStore`] backed by a local file.
///
/// Holds an exclusive OS file lock for its lifetime so concurrent writers fail
/// closed with [`BablSignalLogError::LockHeld`]. Every persisted line carries
/// explicit `format_version: 1` (`BablFormatVersion::V1`), causal `EventId`,
/// view-independent `CausalDepth`, and validated [`SignalEvent`]. Reopening
/// truncates and syncs any uncommitted trailing line without `\n`, and a failed
/// append rolls back to the last durable length (poisoning the store if rollback
/// itself fails).
#[cfg(feature = "serde")]
#[derive(Debug)]
pub struct FileSignalLogStore {
    path: PathBuf,
    file: SignalFileLock,
    committed_len: u64,
    tail_health: LogTailHealth,
    poisoned: bool,
    log: SignalLog,
    producer_heads: ProducerHeads,
}

#[cfg(feature = "serde")]
type SignalWriteOp<'a> = &'a mut dyn FnMut(&mut File, &[u8]) -> Result<(), BablSignalLogError>;

#[cfg(feature = "serde")]
impl FileSignalLogStore {
    /// Open or create a durable [`FileSignalLogStore`] at `path`, acquiring an
    /// exclusive single-writer OS lock, syncing pre-existing bytes, replaying
    /// complete lines fail-closed, and truncating any incomplete torn tail.
    ///
    /// # Errors
    ///
    /// Returns [`BablSignalLogError`] if directory setup, file open/lock/sync/read,
    /// existing log replay, or torn-tail truncation fails.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, BablSignalLogError> {
        Self::open_path_with_capacity(path.as_ref(), EventCapacity::MAX, EventCapacity::MAX)
    }

    /// Open or create a durable [`FileSignalLogStore`] with explicit [`EventCapacity`] limits.
    ///
    /// # Errors
    ///
    /// Returns [`BablSignalLogError`] if directory setup, file open/lock/sync/read,
    /// existing log replay, or torn-tail truncation fails.
    pub fn open_with_capacity(
        path: impl AsRef<Path>,
        max_events: EventCapacity,
        max_rejected: EventCapacity,
    ) -> Result<Self, BablSignalLogError> {
        Self::open_path_with_capacity(path.as_ref(), max_events, max_rejected)
    }

    fn open_path_with_capacity(
        path: &Path,
        max_events: EventCapacity,
        max_rejected: EventCapacity,
    ) -> Result<Self, BablSignalLogError> {
        Self::open_path_with_ops(
            path,
            max_events,
            max_rejected,
            &mut sync_signal_file,
            &mut truncate_signal_tail,
        )
    }

    fn open_path_with_ops(
        path: &Path,
        max_events: EventCapacity,
        max_rejected: EventCapacity,
        sync_op: &mut dyn FnMut(&File) -> Result<(), BablSignalLogError>,
        truncate_op: &mut dyn FnMut(&mut File, u64) -> Result<(), BablSignalLogError>,
    ) -> Result<Self, BablSignalLogError> {
        let path = path.to_path_buf();
        ensure_signal_parent_dir(&path)?;
        let raw_file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .map_err(|err| io_signal_err("open", &err))?;
        let mut locked = SignalFileLock::lock_exclusive(raw_file)?;
        sync_op(locked.as_file())?;
        let replayed = decode_babl_signal_reader_with_limits(
            locked.as_file_mut(),
            MAX_BABL_SIGNAL_LINE_BYTES,
            max_events,
            max_rejected,
        )?;
        if replayed.tail_health.is_torn() {
            truncate_op(locked.as_file_mut(), replayed.committed_len)?;
        }
        Ok(Self {
            path,
            file: locked,
            committed_len: replayed.committed_len,
            tail_health: replayed.tail_health,
            poisoned: false,
            log: replayed.log,
            producer_heads: replayed.heads,
        })
    }

    /// Replay an existing `babl-f` JSONL signal log strictly read-only without
    /// acquiring the writer lock, ignoring any uncommitted trailing partial line.
    ///
    /// # Errors
    ///
    /// Returns [`BablSignalLogError`] if reading or replaying complete lines fails.
    pub fn load_readonly(path: impl AsRef<Path>) -> Result<SignalLog, BablSignalLogError> {
        Self::load_readonly_with_health(path).map(|(log, _)| log)
    }

    /// Replay an existing `babl-f` JSONL signal log strictly read-only without
    /// acquiring the writer lock, returning both the validated [`SignalLog`] and
    /// observed [`LogTailHealth`].
    ///
    /// # Errors
    ///
    /// Returns [`BablSignalLogError`] if reading or replaying complete lines fails.
    pub fn load_readonly_with_health(
        path: impl AsRef<Path>,
    ) -> Result<(SignalLog, LogTailHealth), BablSignalLogError> {
        Self::load_readonly_path_with_health(path.as_ref())
    }

    fn load_readonly_path_with_health(
        path: &Path,
    ) -> Result<(SignalLog, LogTailHealth), BablSignalLogError> {
        let bytes = fs::read(path).map_err(|err| io_signal_err("read", &err))?;
        decode_babl_signal_log_bytes_with_limits(
            &bytes,
            MAX_BABL_SIGNAL_LINE_BYTES,
            EventCapacity::MAX,
            EventCapacity::MAX,
        )
        .map(|replayed| (replayed.log, replayed.tail_health))
    }

    /// Return the filesystem path backing this [`FileSignalLogStore`].
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return `true` when a failed write rollback poisoned this store against further mutations.
    #[must_use]
    pub const fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    fn append_event_with_write_op(
        &mut self,
        id: EventId,
        event: SignalEvent,
        write_op: SignalWriteOp<'_>,
    ) -> Result<Accepted<SignalEvent>, BablSignalLogError> {
        if self.poisoned {
            return Err(BablSignalLogError::Poisoned);
        }
        let line_no = self.log.len() + 1;
        let mut candidate = self.log.clone();
        let accepted = candidate.admit(id, event).map_err(|err| {
            BablSignalLogError::CausalAdmission { line: line_no, detail: format!("{err:?}") }
        })?;
        let mut line = encode_babl_signal_record(&accepted);
        line.push('\n');
        let write_result = write_op(self.file.as_file_mut(), line.as_bytes());
        match write_result {
            Ok(()) => {
                let line_len = u64::try_from(line.len()).unwrap_or(u64::MAX);
                self.committed_len = self.committed_len.saturating_add(line_len);
                let admitted_id = accepted.id();
                let _ = self
                    .producer_heads
                    .insert(*admitted_id.producer(), (*admitted_id.seq(), admitted_id));
                self.log = candidate;
                Ok(accepted)
            }
            Err(write_err) => {
                if truncate_signal_tail(self.file.as_file_mut(), self.committed_len).is_ok() {
                    Err(write_err)
                } else {
                    self.poisoned = true;
                    Err(BablSignalLogError::Poisoned)
                }
            }
        }
    }

    #[cfg(test)]
    fn replace_file(&mut self, file: File) {
        self.file = SignalFileLock(file);
    }

    #[cfg(test)]
    fn append_event_by(
        &mut self,
        id: EventId,
        event: SignalEvent,
        mut write_op: impl FnMut(&mut File, &[u8]) -> Result<(), BablSignalLogError>,
    ) -> Result<Accepted<SignalEvent>, BablSignalLogError> {
        self.append_event_with_write_op(id, event, &mut write_op)
    }
}

#[cfg(feature = "serde")]
impl SignalLogStore for FileSignalLogStore {
    fn signal_log(&self) -> &SignalLog {
        &self.log
    }

    fn next_seq_for(&self, producer: u16) -> u64 {
        self.producer_heads.get(&producer).map_or(1, |(seq, _)| seq.saturating_add(1))
    }

    fn last_event_for(&self, producer: u16) -> Option<EventId> {
        self.producer_heads.get(&producer).map(|(_, id)| *id)
    }

    fn tail_health(&self) -> LogTailHealth {
        self.tail_health
    }

    fn append_event(
        &mut self,
        id: EventId,
        event: SignalEvent,
    ) -> Result<Accepted<SignalEvent>, BablSignalLogError> {
        self.append_event_with_write_op(id, event, &mut append_bytes_and_sync)
    }

    fn append_next(
        &mut self,
        producer: u16,
        event: SignalEvent,
    ) -> Result<Accepted<SignalEvent>, BablSignalLogError> {
        allocate_next_signal_id(self.log.len(), self.next_seq_for(producer), producer)
            .and_then(|id| self.append_event(id, event))
    }
}

/// Injectable [`SoftLimitObserver`] recording `1x` [`SoftLimitCrossing`]
/// events as `ClaimStatus::Observed`, `SignalSource::SoftLimit` [`SignalEvent`]s
/// bound to their owning [`AffectedCrates`] and [`LinkedTags`] subgraph through
/// any [`SignalLogStore`].
#[derive(Debug)]
pub struct EventLogSoftLimitObserver {
    commit_oid: GitOid,
    producer: u16,
    recording: RecordingSoftLimitObserver,
    store: Box<dyn SignalLogStore>,
    last_persist_error: Option<BablSignalLogError>,
}

impl EventLogSoftLimitObserver {
    /// Construct an in-memory [`EventLogSoftLimitObserver`] with default capacities.
    #[must_use]
    pub fn in_memory(commit_oid: GitOid) -> Self {
        Self::from_store(Box::new(InMemorySignalLogStore::new()), commit_oid)
    }

    /// Construct an in-memory [`EventLogSoftLimitObserver`] writing into an existing [`SignalLog`].
    #[must_use]
    pub fn in_memory_with_log(commit_oid: GitOid, log: SignalLog) -> Self {
        Self::from_store(Box::new(InMemorySignalLogStore::with_log(log)), commit_oid)
    }

    /// Construct an [`EventLogSoftLimitObserver`] backed by an injected [`SignalLogStore`].
    #[must_use]
    pub fn from_store(store: Box<dyn SignalLogStore>, commit_oid: GitOid) -> Self {
        Self {
            commit_oid,
            producer: SOFT_LIMIT_PRODUCER_ID,
            recording: RecordingSoftLimitObserver::new(),
            store,
            last_persist_error: None,
        }
    }

    /// Return `true` when no soft-limit crossings have been observed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.recording.is_empty()
    }

    /// Return the number of distinct [`BoundedResourceKind`]s observed.
    #[must_use]
    pub fn len(&self) -> usize {
        self.recording.len()
    }

    /// Look up the highest observed [`SoftLimitCrossing`] for `resource`, if any.
    #[must_use]
    pub fn get(&self, resource: BoundedResourceKind) -> Option<SoftLimitCrossing> {
        self.recording.get(resource)
    }

    /// Return all recorded [`SoftLimitCrossing`] values in deterministic order.
    #[must_use]
    pub fn crossings(&self) -> Vec<SoftLimitCrossing> {
        self.recording.crossings()
    }

    /// Borrow the underlying causal [`SignalLog`].
    #[must_use]
    pub fn signal_log(&self) -> &SignalLog {
        self.store.signal_log()
    }

    /// Return the [`LogTailHealth`] reported by the underlying [`SignalLogStore`].
    #[must_use]
    pub fn tail_health(&self) -> LogTailHealth {
        self.store.tail_health()
    }

    /// Return the most recent persistence error captured during
    /// [`SoftLimitObserver::observe_soft_limit`], if any.
    #[must_use]
    pub const fn last_persist_error(&self) -> Option<&BablSignalLogError> {
        self.last_persist_error.as_ref()
    }

    fn current_parents(&self) -> CausalParents {
        let last = self.store.last_event_for(self.producer);
        CausalParents::try_new(last.into_iter().collect()).unwrap_or_default()
    }
}

impl SoftLimitObserver for EventLogSoftLimitObserver {
    fn observe_soft_limit(&mut self, crossing: SoftLimitCrossing) {
        self.recording.observe_soft_limit(crossing);
        let parents = self.current_parents();
        let _ = build_soft_limit_signal_event(crossing, self.commit_oid.clone(), parents).map(
            |event| {
                if let Err(err) = self.store.append_next(self.producer, event) {
                    self.last_persist_error = Some(err);
                }
            },
        );
    }
}

#[cfg(test)]
#[path = "../tests/unit/babl_signal.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/babl_signal.rs"]
mod proptests;
