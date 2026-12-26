//! Causal `symbiote-babl` `Observed` signal emission, subgraph binding,
//! [`EventLogSoftLimitObserver`], and durable append-only JSONL persistence.

#[cfg(feature = "serde")]
use std::collections::BTreeMap;
#[cfg(feature = "serde")]
use std::fs::{self, File, OpenOptions};
#[cfg(feature = "serde")]
use std::io::Read as _;
#[cfg(feature = "serde")]
use std::path::{Path, PathBuf};

use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, CrateName, FormatVersion as BablFormatVersion,
    GitOid, LinkedTags, ObservationPayload, PreventionLayer, RequirementTag, SignalBody,
    SignalEvent, SignalEventParams, SignalLog, SignalSource, SignalSummary, WorkStratum,
};
use symbiote_event_log::EventId;
#[cfg(feature = "serde")]
use symbiote_event_log::{Accepted, CausalDepth, EventCapacity};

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

/// Fail-closed error returned when persisting or replaying a `babl-f` JSONL signal log.
#[cfg(feature = "serde")]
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
    /// Filesystem I/O failed while opening, reading, appending, or syncing the JSONL log.
    #[error("babl signal log I/O error ({op}): {detail}")]
    Io {
        /// Operation that failed.
        op: &'static str,
        /// Underlying OS error text.
        detail: String,
    },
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
type ProducerHeads = BTreeMap<u16, (u64, EventId)>;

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
        let line_no = idx + 1;
        if raw_line.trim().is_empty() {
            continue;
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
    }
    Ok((log, heads))
}

#[cfg(feature = "serde")]
fn io_signal_err(op: &'static str, err: &std::io::Error) -> BablSignalLogError {
    BablSignalLogError::Io { op, detail: err.to_string() }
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
fn append_bytes_and_sync(file: &mut File, bytes: &[u8]) -> Result<(), BablSignalLogError> {
    crate::sync_probe::write_and_sync_file(file, bytes)
        .map(|_| ())
        .map_err(|err| io_signal_err("write", &err))
}

/// Durable append-only `babl-f` JSONL causal signal log backed by a local file.
///
/// Every persisted line carries explicit `format_version: 1` (`BablFormatVersion::V1`),
/// causal `EventId`, view-independent `CausalDepth`, and validated [`SignalEvent`].
#[cfg(feature = "serde")]
#[derive(Debug)]
pub struct FileSignalLog {
    path: PathBuf,
    file: File,
    log: SignalLog,
    producer_heads: ProducerHeads,
}

#[cfg(feature = "serde")]
impl FileSignalLog {
    /// Open or create a durable [`FileSignalLog`] at `path`, replaying and validating
    /// any existing JSONL lines fail-closed.
    ///
    /// # Errors
    ///
    /// Returns [`BablSignalLogError`] if directory setup, file open/read, or
    /// existing log replay fails.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, BablSignalLogError> {
        Self::open_path_with_capacity(path.as_ref(), EventCapacity::MAX, EventCapacity::MAX)
    }

    /// Open or create a durable [`FileSignalLog`] with explicit [`EventCapacity`] limits.
    ///
    /// # Errors
    ///
    /// Returns [`BablSignalLogError`] if directory setup, file open/read, or
    /// existing log replay fails.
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
        let path = path.to_path_buf();
        ensure_signal_parent_dir(&path)?;
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .map_err(|err| io_signal_err("open", &err))?;
        let mut content = String::new();
        file.read_to_string(&mut content).map_err(|err| io_signal_err("read", &err))?;
        let (log, producer_heads) = decode_babl_signal_log_with_limits(
            &content,
            MAX_BABL_SIGNAL_LINE_BYTES,
            max_events,
            max_rejected,
        )?;
        Ok(Self { path, file, log, producer_heads })
    }

    /// Replay an existing `babl-f` JSONL signal log strictly read-only.
    ///
    /// # Errors
    ///
    /// Returns [`BablSignalLogError`] if reading or replaying `path` fails.
    pub fn load_readonly(path: impl AsRef<Path>) -> Result<SignalLog, BablSignalLogError> {
        Self::load_readonly_path(path.as_ref())
    }

    fn load_readonly_path(path: &Path) -> Result<SignalLog, BablSignalLogError> {
        let content = fs::read_to_string(path).map_err(|err| io_signal_err("read", &err))?;
        decode_babl_signal_log(&content)
    }

    /// Admit `(id, event)` into the causal [`SignalLog`] and append its JSONL line durably.
    ///
    /// # Errors
    ///
    /// Returns [`BablSignalLogError::CausalAdmission`] if admission fails before
    /// any bytes are written, or [`BablSignalLogError::Io`] if writing or syncing fails.
    pub fn append_event(
        &mut self,
        id: EventId,
        event: SignalEvent,
    ) -> Result<Accepted<SignalEvent>, BablSignalLogError> {
        let line_no = self.log.len() + 1;
        let accepted = self.log.admit(id, event).map_err(|err| {
            BablSignalLogError::CausalAdmission { line: line_no, detail: format!("{err:?}") }
        })?;
        let mut line = encode_babl_signal_record(&accepted);
        line.push('\n');
        append_bytes_and_sync(&mut self.file, line.as_bytes())?;
        let admitted_id = accepted.id();
        let _ =
            self.producer_heads.insert(*admitted_id.producer(), (*admitted_id.seq(), admitted_id));
        Ok(accepted)
    }

    /// Allocate the next monotonic [`EventId`] for `producer` and durably append `event`.
    ///
    /// # Errors
    ///
    /// Returns [`BablSignalLogError`] if `producer` is zero, causal admission fails,
    /// or writing/syncing fails.
    pub fn append_next(
        &mut self,
        producer: u16,
        event: SignalEvent,
    ) -> Result<Accepted<SignalEvent>, BablSignalLogError> {
        let next_seq = self.next_seq_for(producer);
        let id = EventId::try_new(producer, next_seq).map_err(|err| {
            BablSignalLogError::CausalAdmission {
                line: self.log.len() + 1,
                detail: format!("{err:?}"),
            }
        })?;
        self.append_event(id, event)
    }

    /// Return the next monotonic `LocalSeq` number that will be allocated for `producer`.
    #[must_use]
    pub fn next_seq_for(&self, producer: u16) -> u64 {
        self.producer_heads.get(&producer).map_or(1, |(seq, _)| seq.saturating_add(1))
    }

    /// Return the most recent admitted [`EventId`] for `producer`, if any.
    #[must_use]
    pub fn last_event_for(&self, producer: u16) -> Option<EventId> {
        self.producer_heads.get(&producer).map(|(_, id)| *id)
    }

    /// Borrow the validated in-memory causal [`SignalLog`] mirror.
    #[must_use]
    pub const fn signal_log(&self) -> &SignalLog {
        &self.log
    }

    /// Return the filesystem path backing this [`FileSignalLog`].
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(test)]
    fn replace_file(&mut self, file: File) {
        self.file = file;
    }
}

#[derive(Debug)]
enum SoftLimitSignalSink {
    InMemory {
        log: SignalLog,
        next_seq: u64,
        last_event_id: Option<EventId>,
    },
    #[cfg(feature = "serde")]
    Durable(FileSignalLog),
}

/// Durable or in-memory [`SoftLimitObserver`] recording `1x` [`SoftLimitCrossing`]
/// events as `ClaimStatus::Observed`, `SignalSource::SoftLimit` [`SignalEvent`]s
/// bound to their owning [`AffectedCrates`] and [`LinkedTags`] subgraph.
#[derive(Debug)]
pub struct EventLogSoftLimitObserver {
    commit_oid: GitOid,
    producer: u16,
    recording: RecordingSoftLimitObserver,
    sink: SoftLimitSignalSink,
    #[cfg(feature = "serde")]
    last_persist_error: Option<BablSignalLogError>,
}

impl EventLogSoftLimitObserver {
    /// Construct an in-memory [`EventLogSoftLimitObserver`] with default capacities.
    #[must_use]
    pub fn in_memory(commit_oid: GitOid) -> Self {
        Self::in_memory_with_log(commit_oid, SignalLog::with_defaults())
    }

    /// Construct an in-memory [`EventLogSoftLimitObserver`] writing into an existing [`SignalLog`].
    #[must_use]
    pub fn in_memory_with_log(commit_oid: GitOid, log: SignalLog) -> Self {
        Self {
            commit_oid,
            producer: SOFT_LIMIT_PRODUCER_ID,
            recording: RecordingSoftLimitObserver::new(),
            sink: SoftLimitSignalSink::InMemory { log, next_seq: 1, last_event_id: None },
            #[cfg(feature = "serde")]
            last_persist_error: None,
        }
    }

    /// Open a durable [`EventLogSoftLimitObserver`] appending to a local `babl-f` JSONL file.
    ///
    /// # Errors
    ///
    /// Returns [`BablSignalLogError`] if opening or replaying `path` fails.
    #[cfg(feature = "serde")]
    pub fn open(path: impl AsRef<Path>, commit_oid: GitOid) -> Result<Self, BablSignalLogError> {
        Self::open_path(path.as_ref(), commit_oid)
    }

    #[cfg(feature = "serde")]
    fn open_path(path: &Path, commit_oid: GitOid) -> Result<Self, BablSignalLogError> {
        FileSignalLog::open_path_with_capacity(path, EventCapacity::MAX, EventCapacity::MAX)
            .map(|file_log| Self::from_file_log(file_log, commit_oid))
    }

    /// Construct a durable [`EventLogSoftLimitObserver`] from an already-opened [`FileSignalLog`].
    #[cfg(feature = "serde")]
    #[must_use]
    pub const fn from_file_log(file_log: FileSignalLog, commit_oid: GitOid) -> Self {
        Self {
            commit_oid,
            producer: SOFT_LIMIT_PRODUCER_ID,
            recording: RecordingSoftLimitObserver::new(),
            sink: SoftLimitSignalSink::Durable(file_log),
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
    pub const fn signal_log(&self) -> &SignalLog {
        match &self.sink {
            SoftLimitSignalSink::InMemory { log, .. } => log,
            #[cfg(feature = "serde")]
            SoftLimitSignalSink::Durable(file_log) => file_log.signal_log(),
        }
    }

    /// Return the most recent durable persistence error captured during
    /// [`SoftLimitObserver::observe_soft_limit`], if any.
    #[cfg(feature = "serde")]
    #[must_use]
    pub const fn last_persist_error(&self) -> Option<&BablSignalLogError> {
        self.last_persist_error.as_ref()
    }

    fn current_parents(&self) -> CausalParents {
        let last = match &self.sink {
            SoftLimitSignalSink::InMemory { last_event_id, .. } => *last_event_id,
            #[cfg(feature = "serde")]
            SoftLimitSignalSink::Durable(file_log) => file_log.last_event_for(self.producer),
        };
        CausalParents::try_new(last.into_iter().collect()).unwrap_or_default()
    }

    fn admit_observed_event(&mut self, event: SignalEvent) {
        match &mut self.sink {
            SoftLimitSignalSink::InMemory { log, next_seq, last_event_id } => {
                let _ = EventId::try_new(self.producer, *next_seq).ok().and_then(|id| {
                    log.admit(id, event).ok().map(|accepted| {
                        *last_event_id = Some(accepted.id());
                        *next_seq = next_seq.saturating_add(1);
                    })
                });
            }
            #[cfg(feature = "serde")]
            SoftLimitSignalSink::Durable(file_log) => {
                if let Err(err) = file_log.append_next(self.producer, event) {
                    self.last_persist_error = Some(err);
                }
            }
        }
    }
}

impl SoftLimitObserver for EventLogSoftLimitObserver {
    fn observe_soft_limit(&mut self, crossing: SoftLimitCrossing) {
        self.recording.observe_soft_limit(crossing);
        let parents = self.current_parents();
        let _ = build_soft_limit_signal_event(crossing, self.commit_oid.clone(), parents)
            .map(|event| self.admit_observed_event(event));
    }
}

#[cfg(test)]
#[path = "../tests/unit/babl_signal.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/babl_signal.rs"]
mod proptests;
