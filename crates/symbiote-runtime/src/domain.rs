//! Verus-verified `verin` domain types for `symbiote-runtime`.

use core::fmt;
use core::num::NonZeroU64;

use symbiote_kernel::SessionId;
pub use symbiote_kernel::{
    ArtifactDigest, ArtifactDigestError, SessionRunSalt, SessionRunSaltError, fnv1a_128,
    fnv1a_128_hex,
};
use symbiote_scheduler::BlockedCounts;
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, SpecBitOr, SpecBitXor, SpecShl, SpecShr, View, int, nat, old};

/// Closed five-state availability taxonomy for an artifact lookup.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ArtifactStatus {
    /// Artifact bytes are present and valid.
    #[verin(wire = "available")]
    Available,
    /// Artifact cannot be fetched right now; a later lookup may succeed.
    #[verin(wire = "transiently_unavailable")]
    TransientlyUnavailable,
    /// Artifact is permanently absent from storage.
    #[verin(wire = "durably_missing")]
    DurablyMissing,
    /// Stored artifact failed integrity or format validation.
    #[verin(wire = "invalid")]
    Invalid,
    /// Artifact was intentionally removed by redaction policy.
    #[verin(wire = "redacted")]
    Redacted,
}

/// Closed seven-state classification of a single `Coordinator::tick` outcome.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TickKind {
    /// One `Fact` was admitted to the `EventLog` and persisted.
    #[verin(wire = "progressed")]
    Progressed,
    /// A worker report failed admission and its `EventId` was persisted as rejected.
    #[verin(wire = "report_refused")]
    ReportRefused,
    /// A worker report was dropped without persisting a `Fact` or refusal.
    #[verin(wire = "report_dropped")]
    ReportDropped,
    /// Root `WorkflowNet` returned exit output and every `ScopeInstance` drained.
    #[verin(wire = "completed")]
    Completed,
    /// Admitted `Job`s or exhausted capacity prevent submitting additional `Job`s.
    #[verin(wire = "blocked")]
    Blocked,
    /// Unmatched guarded `Token`s exist with zero ready work or open `Job`s.
    #[verin(wire = "stuck")]
    Stuck,
    /// Quiescent `Session` awaiting work or `StartSession`.
    #[verin(wire = "idle")]
    Idle,
}

/// Closed five-state classification of a refused worker report returned in
/// [`crate::TickOutcome::ReportRefused`].
///
/// Mirrors `Refusal<KernelError>` with capacity exhaustion excluded by
/// construction because `EventLog` capacity exhaustion surfaces as
/// [`crate::RuntimeError::EventLogCapacityExceeded`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReportRefusalKind {
    /// Proposed `EventId` already exists in the accepted history.
    #[verin(wire = "repeated_accepted_id")]
    RepeatedAcceptedId,
    /// Proposed `EventId` was permanently consumed by an earlier refusal.
    #[verin(wire = "repeated_rejected_id")]
    RepeatedRejectedId,
    /// Declared causal ancestor does not exist in the accepted history.
    #[verin(wire = "missing_cause")]
    MissingCause,
    /// Ancestor from the same producer has a sequence greater than or equal to the proposal.
    #[verin(wire = "non_monotonic_producer_cause")]
    NonMonotonicProducerCause,
    /// Kernel domain check rejected the translated worker report `Command`.
    #[verin(wire = "domain_rejected")]
    DomainRejected,
}

/// Closed two-state retryability classification for [`crate::StoreError`] failures.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StoreFailureClass {
    /// Permanent failure that cannot succeed by retrying the identical payload or operation.
    #[verin(wire = "permanent")]
    Permanent,
    /// Transient contention or I/O failure where a retry may succeed.
    #[verin(wire = "transient")]
    Transient,
}

/// Closed fifteen-state classification of [`crate::StoreError`] variants.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StoreErrorKind {
    /// Conflicting [`symbiote_event_log::EventId`] already persisted.
    #[verin(wire = "duplicate_event")]
    DuplicateEvent,
    /// Serialized payload permanently exceeds the configured byte limit.
    #[verin(wire = "record_too_large")]
    RecordTooLarge,
    /// Payload permanently violates encoding, metadata, nesting, or round-trip contracts.
    #[verin(wire = "invalid_record")]
    InvalidRecord,
    /// Persisted artifact declared an unsupported future [`FormatVersion`].
    #[verin(wire = "unsupported_format_version")]
    UnsupportedFormatVersion,
    /// Bounded persistence capacity limit was reached.
    #[verin(wire = "capacity_exceeded")]
    CapacityExceeded,
    /// Store implementation does not support a required durable operation.
    #[verin(wire = "unsupported_operation")]
    UnsupportedOperation,
    /// Event violated causal log admission or depth invariants.
    #[verin(wire = "causal_violation")]
    CausalViolation,
    /// Context bijection or durability check failed.
    #[verin(wire = "context_integrity")]
    ContextIntegrity,
    /// Persisted log or snapshot failed structural, format, or replay validation.
    #[verin(wire = "corrupt_log")]
    CorruptLog,
    /// Supplied directory or file path failed pre-open validation.
    #[verin(wire = "invalid_path")]
    InvalidPath,
    /// Store was poisoned after an append and its rollback both failed.
    #[verin(wire = "poisoned")]
    Poisoned,
    /// Locked directory or file identity was unlinked or replaced beneath the handle.
    #[verin(wire = "identity_lost")]
    IdentityLost,
    /// A primary failure triggered rollback or cleanup which also failed.
    #[verin(wire = "rollback_failed")]
    RollbackFailed,
    /// Another active writer currently holds the exclusive OS file lock.
    #[verin(wire = "lock_held")]
    LockHeld,
    /// Underlying OS filesystem or simulated transient I/O operation failed.
    #[verin(wire = "io")]
    Io,
}

/// Closed six-state classification of bounded persistence resources in [`crate::StoreError::CapacityExceeded`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StoreCapacityResource {
    /// Accepted `Fact` capacity in `EventLog`.
    #[verin(wire = "accepted_events")]
    AcceptedEvents,
    /// Permanently rejected `EventId` count in `EventLogStore`.
    #[verin(wire = "rejected_events")]
    RejectedEvents,
    /// Cumulative UTF-8 byte budget for persisted rejected refusal reasons.
    #[verin(wire = "rejected_reason_bytes")]
    RejectedReasonBytes,
    /// Standalone capped-drop report cursor count in `EventLogStore`.
    #[verin(wire = "report_cursor_records")]
    ReportCursorRecords,
    /// Total JSONL line count in `contexts.jsonl`.
    #[verin(wire = "context_log_lines")]
    ContextLogLines,
    /// Total `Context` count in `contexts.jsonl`.
    #[verin(wire = "context_log_entries")]
    ContextLogEntries,
}

/// Closed fourteen-state classification of permanent payload rejections in [`crate::StoreError::InvalidRecord`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InvalidRecordReason {
    /// Accepted report metadata requires the worker producer identifier.
    #[verin(wire = "metadata_requires_worker_producer")]
    MetadataRequiresWorkerProducer,
    /// Accepted report metadata is forbidden on non-worker `Fact` variants.
    #[verin(wire = "metadata_on_non_worker_fact")]
    MetadataOnNonWorkerFact,
    /// Report cursor `JobId` disagrees with the `Fact` `JobId`.
    #[verin(wire = "cursor_job_mismatch")]
    CursorJobMismatch,
    /// Recorded `succeeded_outcome` disagrees with `Fact::JobSucceeded`.
    #[verin(wire = "outcome_mismatch")]
    OutcomeMismatch,
    /// Recorded `expansion_identity` presence disagrees with `Fact::JobSucceeded`.
    #[verin(wire = "expansion_presence_mismatch")]
    ExpansionPresenceMismatch,
    /// Recorded `resolved_pattern` requires an accompanying expansion.
    #[verin(wire = "resolved_pattern_without_expansion")]
    ResolvedPatternWithoutExpansion,
    /// Recorded `resolved_pattern` contradicts `expansion_identity`.
    #[verin(wire = "resolved_pattern_contradicts_identity")]
    ResolvedPatternContradictsIdentity,
    /// `ValidationRejected` metadata must pair `expansion_identity` and `succeeded_outcome`.
    #[verin(wire = "unpaired_validation_rejected_metadata")]
    UnpairedValidationRejectedMetadata,
    /// Success-only metadata fields were supplied on an incompatible `Fact`.
    #[verin(wire = "success_metadata_on_other_fact")]
    SuccessMetadataOnOtherFact,
    /// Rejected report cursor requires the worker producer identifier.
    #[verin(wire = "rejected_cursor_requires_worker_producer")]
    RejectedCursorRequiresWorkerProducer,
    /// Serialized JSON nesting depth exceeds the configured bound.
    #[verin(wire = "json_nesting_depth_exceeded")]
    JsonNestingDepthExceeded,
    /// JSON serialization failed permanently for the supplied payload.
    #[verin(wire = "serialization_failed")]
    SerializationFailed,
    /// Decoded round-trip payload did not equal the encoded `Context`.
    #[verin(wire = "round_trip_mismatch")]
    RoundTripMismatch,
    /// Encoded `Context` line could not be decoded back by the context log parser.
    #[verin(wire = "round_trip_decode_failed")]
    RoundTripDecodeFailed,
}

/// Closed three-state classification of unsupported durable store operations.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StoreUnsupportedOperation {
    /// Durable persistence of [`crate::AcceptedReportMetadata`].
    #[verin(wire = "accepted_report_metadata")]
    AcceptedReportMetadata,
    /// Durable persistence of rejected report cursors.
    #[verin(wire = "rejected_report_cursor")]
    RejectedReportCursor,
    /// Durable persistence of standalone per-job report cursors.
    #[verin(wire = "job_report_cursor")]
    JobReportCursor,
}

/// Closed five-state causal refusal classification inside [`crate::StoreCausalViolation`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StoreCausalRefusalKind {
    /// Proposed `EventId` already exists in the accepted history.
    #[verin(wire = "repeated_accepted_id")]
    RepeatedAcceptedId,
    /// Proposed `EventId` was permanently consumed by an earlier refusal.
    #[verin(wire = "repeated_rejected_id")]
    RepeatedRejectedId,
    /// Declared causal ancestor does not exist in the accepted history.
    #[verin(wire = "missing_cause")]
    MissingCause,
    /// Ancestor from the same producer has a sequence greater than or equal to the proposal.
    #[verin(wire = "non_monotonic_producer_cause")]
    NonMonotonicProducerCause,
    /// Event log reached its event capacity or maximum causal depth.
    #[verin(wire = "capacity_exceeded")]
    CapacityExceeded,
}

/// Closed thirteen-state classification of persisted log or snapshot validation failures.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CorruptLogReason {
    /// Bytes failed JSON syntax or schema deserialization.
    #[verin(wire = "malformed_json")]
    MalformedJson,
    /// Declared `format_version` field had an invalid non-integer type or value.
    #[verin(wire = "invalid_format_version_field")]
    InvalidFormatVersionField,
    /// Persisted JSONL line exceeded the configured maximum byte length.
    #[verin(wire = "line_too_large")]
    LineTooLarge,
    /// Persisted JSONL line lacked a terminating newline under fail-closed parsing.
    #[verin(wire = "truncated_line")]
    TruncatedLine,
    /// `FormatVersion` 3 JSONL line lacked its canonical trailing `line_digest` field.
    #[verin(wire = "line_digest_missing")]
    LineDigestMissing,
    /// JSONL line carried a malformed, unexpected, or mismatched `line_digest`.
    #[verin(wire = "line_digest_mismatch")]
    LineDigestMismatch,
    /// Replayed log repeated an accepted `EventId`.
    #[verin(wire = "duplicate_event_id")]
    DuplicateEventId,
    /// Replayed log repeated a rejected `EventId`.
    #[verin(wire = "duplicate_rejected_event_id")]
    DuplicateRejectedEventId,
    /// Replayed event failed causal `EventLog` restoration.
    #[verin(wire = "invalid_causal_event")]
    InvalidCausalEvent,
    /// Replayed event depth disagreed with restored causal depth.
    #[verin(wire = "causal_depth_mismatch")]
    CausalDepthMismatch,
    /// Replayed event metadata or cursor failed structural validation.
    #[verin(wire = "invalid_metadata")]
    InvalidMetadata,
    /// Replayed `ContextStore` violated bijection or `next_id` invariants.
    #[verin(wire = "invalid_context_store")]
    InvalidContextStore,
    /// Persisted snapshot file exceeded the configured maximum byte length.
    #[verin(wire = "snapshot_too_large")]
    SnapshotTooLarge,
}

/// Closed five-state classification of pre-open path validation failures.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StorePathError {
    /// Directory path is empty.
    #[verin(wire = "empty_path")]
    EmptyPath,
    /// Target `Session` directory does not exist or is not a directory.
    #[verin(wire = "directory_missing_or_invalid")]
    DirectoryMissingOrInvalid,
    /// Target artifact root exists as a non-directory filesystem object.
    #[verin(wire = "not_a_directory")]
    NotADirectory,
    /// Target log or snapshot path is not a regular file.
    #[verin(wire = "not_a_regular_file")]
    NotARegularFile,
    /// Target snapshot path does not end with a valid UTF-8 file name.
    #[verin(wire = "invalid_file_name")]
    InvalidFileName,
}

/// Closed two-state identifier of a durable append-only log store.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StoreKind {
    /// Durable `EventLog` store (`event_log.jsonl`).
    #[verin(wire = "event_log")]
    EventLog,
    /// Durable `Context` log store (`contexts.jsonl`).
    #[verin(wire = "context_log")]
    ContextLog,
}

/// Closed three-state target identifier for lost filesystem identity checks.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StoreIdentityTarget {
    /// Anchored `Session` directory was removed or replaced.
    #[verin(wire = "session_directory")]
    SessionDirectory,
    /// Locked durable log file was unlinked or replaced.
    #[verin(wire = "log_file")]
    LogFile,
    /// Temporary file disappeared or changed identity before cleanup.
    #[verin(wire = "temp_file")]
    TempFile,
}

/// Closed six-state classification of the cleanup phase that failed during rollback.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StoreRollbackPhase {
    /// Failed to unlink a temporary log or snapshot file.
    #[verin(wire = "temp_file_cleanup")]
    TempFileCleanup,
    /// Failed to unlink a newly created log file during rollback.
    #[verin(wire = "log_rollback")]
    LogRollback,
    /// Failed to sync the parent directory after unlinking rolled-back files.
    #[verin(wire = "directory_sync")]
    DirectorySync,
    /// Caller commit rollback failed after post-commit verification failed.
    #[verin(wire = "commit_rollback")]
    CommitRollback,
    /// Failed to acquire the exclusive directory lock needed for rollback.
    #[verin(wire = "lock_directory")]
    LockDirectory,
    /// Anchored `Session` directory changed identity before rollback unlink.
    #[verin(wire = "directory_identity_check")]
    DirectoryIdentityCheck,
}

/// Closed seventeen-state classification of filesystem I/O operations in [`crate::StoreError::Io`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StoreIoOp {
    /// Create a directory hierarchy on disk.
    #[verin(wire = "create_directory")]
    CreateDirectory,
    /// Canonicalize a `Session` directory path.
    #[verin(wire = "canonicalize_directory")]
    CanonicalizeDirectory,
    /// Open a directory descriptor for anchoring or syncing.
    #[verin(wire = "open_directory")]
    OpenDirectory,
    /// Inspect directory metadata or traversal accessibility.
    #[verin(wire = "inspect_directory")]
    InspectDirectory,
    /// Enumerate directory contents.
    #[verin(wire = "read_directory")]
    ReadDirectory,
    /// Acquire an exclusive directory lock.
    #[verin(wire = "lock_directory")]
    LockDirectory,
    /// Synchronize directory metadata to durable storage.
    #[verin(wire = "sync_directory")]
    SyncDirectory,
    /// Open or create a durable log, snapshot, or temporary file.
    #[verin(wire = "open_file")]
    OpenFile,
    /// Inspect file metadata or identity.
    #[verin(wire = "inspect_file")]
    InspectFile,
    /// Acquire an exclusive OS file lock.
    #[verin(wire = "lock_file")]
    LockFile,
    /// Read bytes from a durable log or snapshot file.
    #[verin(wire = "read_file")]
    ReadFile,
    /// Write and sync bytes to a durable log or temporary file.
    #[verin(wire = "write_file")]
    WriteFile,
    /// Synchronize an existing durable log file before trusting its contents.
    #[verin(wire = "sync_file")]
    SyncFile,
    /// Truncate and sync a torn trailing log tail.
    #[verin(wire = "truncate_file")]
    TruncateFile,
    /// Atomically rename a temporary snapshot into place.
    #[verin(wire = "rename_file")]
    RenameFile,
    /// Remove a temporary or rolled-back file.
    #[verin(wire = "remove_file")]
    RemoveFile,
    /// Publish a locked temporary log file via hard link.
    #[verin(wire = "link_file")]
    LinkFile,
}

/// Closed thirteen-state classification of OS I/O error kinds in [`crate::StoreError::Io`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StoreIoErrorKind {
    /// Target path was not found.
    #[verin(wire = "not_found")]
    NotFound,
    /// Process lacked filesystem permission.
    #[verin(wire = "permission_denied")]
    PermissionDenied,
    /// Target path already existed.
    #[verin(wire = "already_exists")]
    AlreadyExists,
    /// Non-blocking operation would block.
    #[verin(wire = "would_block")]
    WouldBlock,
    /// Operation was interrupted or transiently faulted.
    #[verin(wire = "interrupted")]
    Interrupted,
    /// Operation timed out.
    #[verin(wire = "timed_out")]
    TimedOut,
    /// Write returned zero bytes.
    #[verin(wire = "write_zero")]
    WriteZero,
    /// Read encountered unexpected end of file.
    #[verin(wire = "unexpected_eof")]
    UnexpectedEof,
    /// Filesystem or quota reported no remaining space.
    #[verin(wire = "storage_full")]
    StorageFull,
    /// Path component was not a directory.
    #[verin(wire = "not_a_directory")]
    NotADirectory,
    /// Target path was a directory where a file was required.
    #[verin(wire = "is_a_directory")]
    IsADirectory,
    /// OS rejected an invalid parameter.
    #[verin(wire = "invalid_input")]
    InvalidInput,
    /// Any other OS I/O error kind.
    #[verin(wire = "other")]
    Other,
}

impl StoreIoErrorKind {
    /// Map any [`std::io::ErrorKind`] totally into [`StoreIoErrorKind`].
    #[inline]
    #[must_use]
    pub const fn from_io_error_kind(kind: std::io::ErrorKind) -> Self {
        match kind {
            std::io::ErrorKind::NotFound => Self::NotFound,
            std::io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            std::io::ErrorKind::AlreadyExists => Self::AlreadyExists,
            std::io::ErrorKind::WouldBlock => Self::WouldBlock,
            std::io::ErrorKind::Interrupted => Self::Interrupted,
            std::io::ErrorKind::TimedOut => Self::TimedOut,
            std::io::ErrorKind::WriteZero => Self::WriteZero,
            std::io::ErrorKind::UnexpectedEof => Self::UnexpectedEof,
            std::io::ErrorKind::StorageFull => Self::StorageFull,
            std::io::ErrorKind::NotADirectory => Self::NotADirectory,
            std::io::ErrorKind::IsADirectory => Self::IsADirectory,
            std::io::ErrorKind::InvalidInput => Self::InvalidInput,
            _ => Self::Other,
        }
    }
}

/// Closed two-state stepping mode for [`crate::Coordinator`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TickMode {
    /// Normal stepping: process reports, structural transitions, and submit new `Created` `Job`s.
    #[verin(wire = "normal")]
    Normal,
    /// Drain-only stepping: process reports and structural transitions without submitting new `Job`s.
    #[verin(wire = "drain_only")]
    DrainOnly,
}

/// Closed two-state ownership classification reported by [`crate::WorkerPort`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorkerJobOwnership {
    /// Worker holds neither in-flight execution state nor an unacknowledged report for the `Job`.
    #[verin(wire = "unknown")]
    Unknown,
    /// Worker currently holds in-flight execution state or an unacknowledged report for the `Job`.
    #[verin(wire = "owned")]
    Owned,
}

/// Closed two-state classification of whether a [`crate::WorkerPort`] retains
/// dispatched, queued, in-flight, or unacknowledged work.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorkerRetentionState {
    /// Worker holds zero dispatched, queued, in-flight, or unacknowledged work.
    #[verin(wire = "clean")]
    Clean,
    /// Worker holds dispatched, queued, in-flight, or unacknowledged work.
    #[verin(wire = "retaining_work")]
    RetainingWork,
}

/// Closed two-state classification of whether an append-only JSONL durable log
/// ends cleanly at a newline or carries an unacknowledged incomplete trailing
/// line from an interrupted append.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LogTailHealth {
    /// Every byte in the log belongs to a complete newline-terminated record.
    #[verin(wire = "clean")]
    Clean,
    /// One incomplete unacknowledged trailing line without `\n` is present at EOF.
    #[verin(wire = "torn_trailing_line")]
    TornTrailingLine,
}

/// Closed two-state classification of cryptographic per-line digest verification
/// across an append-only JSONL durable log (`event_log.jsonl` or `contexts.jsonl`).
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LogDigestStatus {
    /// Every complete record in the log carried a verified cryptographic `line_digest`
    /// (or the log contained zero complete records).
    #[verin(wire = "verified")]
    Verified,
    /// One or more complete records used legacy `FormatVersion` `0`, `1`, or `2`
    /// without a `line_digest` and were not digest-checked.
    #[verin(wire = "legacy_unchecked")]
    LegacyUnchecked,
}

/// Combined read-only tail and line-digest integrity classification observed
/// when replaying an append-only JSONL durable log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LogIntegrity {
    /// Whether the log ended at a clean newline or carried a torn trailing line.
    pub tail_health: LogTailHealth,
    /// Whether every complete line carried a verified cryptographic line digest.
    pub digest_status: LogDigestStatus,
}

/// Bounded persisted on-disk artifact [`FormatVersion`] discriminator (`0..=3`).
///
/// - `0` ([`Self::LEGACY_V0`]): legacy pre-versioning artifact written before
///   explicit `format_version` discriminators existed (decoded from an omitted
///   `format_version` field or explicit `0`).
/// - `1` ([`Self::V1`]): initial explicitly versioned on-disk format.
/// - `2` ([`Self::V2`]): explicitly versioned format adding producer `prompt_digest`
///   and algorithm-labeled `ArtifactDigest` support without JSONL line digests.
/// - `3` ([`Self::CURRENT`]): current explicitly versioned format requiring
///   cryptographic SHA-256 `line_digest` fields on `event_log.jsonl` and
///   `contexts.jsonl` records.
///
/// Any integer strictly greater than [`Self::CURRENT`] is unrepresentable in
/// [`FormatVersion`] and fails closed during decoding.
#[verin::domain(0..=3)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FormatVersion(u8);

const _: () = assert!(core::mem::size_of::<FormatVersion>() == core::mem::size_of::<u8>());

impl FormatVersion {
    /// Legacy pre-versioning format (`0`), assigned when a persisted artifact
    /// omits `format_version` or explicitly records `0`.
    pub const LEGACY_V0: Self = Self::const_new::<0>();

    /// Previous explicitly versioned format (`1`), retained for read compatibility.
    pub const V1: Self = Self::const_new::<1>();

    /// Previous explicitly versioned format (`2`), retained for read compatibility.
    pub const V2: Self = Self::const_new::<2>();

    /// Current explicitly versioned format (`3`) emitted on all newly written artifacts.
    pub const CURRENT: Self = Self::const_new::<3>();
}

/// Closed five-state classification of versioned durable on-disk `Session` artifacts.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PersistedArtifactKind {
    /// Append-only JSONL `EventLog` (`event_log.jsonl`).
    #[verin(wire = "event_log.jsonl")]
    EventLog,
    /// Append-only JSONL `ContextStore` log (`contexts.jsonl`).
    #[verin(wire = "contexts.jsonl")]
    ContextLog,
    /// Atomic JSON `ContextStore` snapshot (`contexts.json`).
    #[verin(wire = "contexts.json")]
    ContextSnapshot,
    /// Atomic JSON compiled plan bindings metadata (`plan_bindings.json`).
    #[verin(wire = "plan_bindings.json")]
    PlanBindings,
    /// Content-addressed JSON `ProducerDescriptor` payload (`producer_descriptor.json`).
    #[verin(wire = "producer_descriptor.json")]
    ProducerDescriptor,
}

/// Bounded positive per-job worker report sequence number in `1..=9223372036854775807`.
///
/// Monotonic per-job sequencing allows workers or transport adapters whose reports
/// can arrive out of order (for example `Succeeded(seq=2)` before `Started(seq=1)`)
/// to buffer future reports durably until every preceding sequence number arrives.
/// Backed by [`NonZeroU64`] so `0` is unrepresentable in layout and
/// `Option<JobReportSeq>` carries zero size overhead.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobReportSeq(NonZeroU64);

const _: () =
    assert!(core::mem::size_of::<Option<JobReportSeq>>() == core::mem::size_of::<JobReportSeq>());

impl JobReportSeq {
    /// First expected sequence number (`1`) for any newly dispatched `Job`.
    pub const INITIAL: Self = Self::const_new::<1>();

    /// Maximum representable [`JobReportSeq`] (`9223372036854775807`, `i64::MAX`).
    pub const MAX: Self = Self::const_new::<9_223_372_036_854_775_807>();
}

/// Closed three-state classification comparing a received [`JobReportSeq`] against
/// the next expected [`JobReportSeq`] for one `Job`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReportSeqDisposition {
    /// Received sequence matches the next expected sequence and is ready immediately.
    #[verin(wire = "in_order")]
    InOrder,
    /// Received sequence is strictly greater than expected and must be held until gaps fill.
    #[verin(wire = "out_of_order_future")]
    OutOfOrderFuture,
    /// Received sequence is strictly less than expected (stale or already delivered).
    #[verin(wire = "stale_or_duplicate")]
    StaleOrDuplicate,
}

verin::verus! {
    /// 128-bit content-addressed digest anchoring a `Session`'s durable origin.
    ///
    /// Represented as big-endian `(high, low)` 64-bit halves so every representable
    /// inhabitant is a valid 128-bit digest with zero heap allocation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct SessionOriginDigest {
        high: u64,
        low: u64,
    }

    impl SessionOriginDigest {
        /// Spec accessor for the upper 64 bits of this digest.
        pub closed spec fn spec_high(self) -> u64 {
            self.high
        }

        /// Spec accessor for the lower 64 bits of this digest.
        pub closed spec fn spec_low(self) -> u64 {
            self.low
        }

        /// Construct a [`SessionOriginDigest`] from explicit big-endian 64-bit halves.
        #[inline]
        #[must_use]
        pub const fn from_parts(high: u64, low: u64) -> (out: Self)
            ensures
                out.spec_high() == high,
                out.spec_low() == low,
        {
            Self { high, low }
        }

        /// Construct a [`SessionOriginDigest`] from a raw 128-bit hash value.
        #[inline]
        #[must_use]
        #[expect(
            clippy::cast_possible_truncation,
            reason = "explicitly splits a 128-bit digest into high and low 64-bit halves"
        )]
        pub const fn from_u128(value: u128) -> (out: Self)
            ensures
                out.spec_high() == (value >> 64u32) as u64,
                out.spec_low() == value as u64,
        {
            Self { high: (value >> 64u32) as u64, low: value as u64 }
        }

        /// Return the upper 64 bits of this digest.
        #[inline]
        #[must_use]
        pub const fn high(self) -> (out: u64)
            ensures
                out == self.spec_high(),
        {
            self.high
        }

        /// Return the lower 64 bits of this digest.
        #[inline]
        #[must_use]
        pub const fn low(self) -> (out: u64)
            ensures
                out == self.spec_low(),
        {
            self.low
        }

        /// Reconstruct the 128-bit big-endian integer value of this digest.
        #[inline]
        #[must_use]
        pub const fn as_u128(self) -> (out: u128)
            ensures
                out == (((self.spec_high() as u128) << 64u32) | (self.spec_low() as u128)),
        {
            ((self.high as u128) << 64u32) | (self.low as u128)
        }
    }

    /// 128-bit content-addressed digest identifying one original [`crate::WorkerReport`].
    ///
    /// Preserves original proposal identity (such as distinct
    /// [`crate::ExpansionProposal::PatternRef`] identifiers resolving to identical
    /// `WorkflowNet`s and distinct `ValidationRejected` fallbacks) across crash recovery.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct WorkerReportDigest {
        high: u64,
        low: u64,
    }

    impl WorkerReportDigest {
        /// Spec accessor for the upper 64 bits of this digest.
        pub closed spec fn spec_high(self) -> u64 {
            self.high
        }

        /// Spec accessor for the lower 64 bits of this digest.
        pub closed spec fn spec_low(self) -> u64 {
            self.low
        }

        /// Construct a [`WorkerReportDigest`] from explicit big-endian 64-bit halves.
        #[inline]
        #[must_use]
        pub const fn from_parts(high: u64, low: u64) -> (out: Self)
            ensures
                out.spec_high() == high,
                out.spec_low() == low,
        {
            Self { high, low }
        }

        /// Construct a [`WorkerReportDigest`] from a raw 128-bit hash value.
        #[inline]
        #[must_use]
        #[expect(
            clippy::cast_possible_truncation,
            reason = "explicitly splits a 128-bit digest into high and low 64-bit halves"
        )]
        pub const fn from_u128(value: u128) -> (out: Self)
            ensures
                out.spec_high() == (value >> 64u32) as u64,
                out.spec_low() == value as u64,
        {
            Self { high: (value >> 64u32) as u64, low: value as u64 }
        }

        /// Return the upper 64 bits of this digest.
        #[inline]
        #[must_use]
        pub const fn high(self) -> (out: u64)
            ensures
                out == self.spec_high(),
        {
            self.high
        }

        /// Return the lower 64 bits of this digest.
        #[inline]
        #[must_use]
        pub const fn low(self) -> (out: u64)
            ensures
                out == self.spec_low(),
        {
            self.low
        }

        /// Reconstruct the 128-bit big-endian integer value of this digest.
        #[inline]
        #[must_use]
        pub const fn as_u128(self) -> (out: u128)
            ensures
                out == (((self.spec_high() as u128) << 64u32) | (self.spec_low() as u128)),
        {
            ((self.high as u128) << 64u32) | (self.low as u128)
        }
    }

    impl SessionOriginDigest {

        /// Spec bijective avalanche mask derived from a non-zero 63-bit salt.
        pub closed spec fn spec_salt_mask(salt: u64) -> u64 {
            let m: u64 = ((salt as int * 0x9E37_79B9_7F4A_7C15_int)
                % 0x1_0000_0000_0000_0000_int) as u64;
            m ^ (m >> 30u32)
        }

        /// Spec mixing of a [`SessionRunSalt`] into this [`SessionOriginDigest`].
        pub closed spec fn spec_with_run_salt(self, run_salt: SessionRunSalt) -> Self {
            let s: u64 = run_salt@ as u64;
            let b: u64 = Self::spec_salt_mask(s);
            let new_low: u64 = self.low ^ b;
            let sum: u64 = ((b as int + self.low as int)
                % 0x1_0000_0000_0000_0000_int) as u64;
            let prod: u64 = ((sum as int * 0xBF58_476D_1CE4_E5B9_int)
                % 0x1_0000_0000_0000_0000_int) as u64;
            let new_high: u64 = self.high ^ (prod ^ 0x6C62_272E_07BB_0142u64);
            Self { high: new_high, low: new_low }
        }

        /// Mix an explicit [`SessionRunSalt`] into this [`SessionOriginDigest`] so
        /// independent runs with identical `SessionId`, `WorkflowNet`, and initial
        /// `Context` produce distinct durable [`SessionBinding`]s.
        ///
        /// Verus proves across the full 63-bit [`SessionRunSalt`] domain that:
        /// - every salted digest differs from the unsalted base digest,
        /// - distinct salts always produce distinct digests for any base digest, and
        /// - distinct base digests remain distinct under any fixed salt.
        #[inline]
        #[must_use]
        pub const fn with_run_salt(self, run_salt: SessionRunSalt) -> (out: Self)
            ensures
                out == self.spec_with_run_salt(run_salt),
                out.spec_low() != self.spec_low(),
                out != self,
        {
            let s = run_salt.as_inner().get();
            let m = s.wrapping_mul(0x9E37_79B9_7F4A_7C15u64);
            let b = m ^ (m >> 30u32);
            let low = self.low;
            let new_low = low ^ b;
            let h_mix = b.wrapping_add(low).wrapping_mul(0xBF58_476D_1CE4_E5B9u64)
                ^ 0x6C62_272E_07BB_0142u64;
            let new_high = self.high ^ h_mix;
            proof {
                Self::lemma_salt_mask_nonzero(s);
                assert((low ^ b) != low) by (bit_vector)
                    requires
                        b != 0u64,
                {}
            }
            Self { high: new_high, low: new_low }
        }

        proof fn lemma_mul_low_injective(a: u64, b: u64)
            requires
                ((a as int * 0x9E37_79B9_7F4A_7C15_int) % 0x1_0000_0000_0000_0000_int)
                    == ((b as int * 0x9E37_79B9_7F4A_7C15_int) % 0x1_0000_0000_0000_0000_int),
            ensures
                a == b,
        {
            let m: int = 0x9E37_79B9_7F4A_7C15_int;
            let inv: int = 0xF1DE_83E1_9937_733D_int;
            let modulus: int = 0x1_0000_0000_0000_0000_int;
            let ra: int = (a as int * m) % modulus;
            let qa: int = (a as int * m) / modulus;
            let rb: int = (b as int * m) % modulus;
            let qb: int = (b as int * m) / modulus;
            let k: int = (m * inv) / modulus;
            assert(m * inv == k * modulus + 1) by (nonlinear_arith)
                requires
                    m == 0x9E37_79B9_7F4A_7C15_int,
                    inv == 0xF1DE_83E1_9937_733D_int,
                    modulus == 0x1_0000_0000_0000_0000_int,
                    k == (m * inv) / modulus,
            {}
            assert(a as int * m == qa * modulus + ra);
            assert(b as int * m == qb * modulus + rb);
            assert(ra * inv == (a as int * k - qa * inv) * modulus + a as int) by (nonlinear_arith)
                requires
                    m * inv == k * modulus + 1,
                    a as int * m == qa * modulus + ra,
            {}
            assert(rb * inv == (b as int * k - qb * inv) * modulus + b as int) by (nonlinear_arith)
                requires
                    m * inv == k * modulus + 1,
                    b as int * m == qb * modulus + rb,
            {}
            vstd::arithmetic::div_mod::lemma_mod_multiples_vanish(
                a as int * k - qa * inv,
                a as int,
                modulus,
            );
            vstd::arithmetic::div_mod::lemma_mod_multiples_vanish(
                b as int * k - qb * inv,
                b as int,
                modulus,
            );
            vstd::arithmetic::div_mod::lemma_small_mod(a as nat, modulus as nat);
            vstd::arithmetic::div_mod::lemma_small_mod(b as nat, modulus as nat);
        }

        proof fn lemma_shift_xor_injective(x: u64, y: u64)
            requires
                (x ^ (x >> 30u32)) == (y ^ (y >> 30u32)),
            ensures
                x == y,
        {
            assert(x == y) by (bit_vector)
                requires
                    (x ^ (x >> 30u32)) == (y ^ (y >> 30u32)),
            {}
        }

        proof fn lemma_salt_mask_injective(a: u64, b: u64)
            requires
                Self::spec_salt_mask(a) == Self::spec_salt_mask(b),
            ensures
                a == b,
        {
            let ma: u64 = ((a as int * 0x9E37_79B9_7F4A_7C15_int)
                % 0x1_0000_0000_0000_0000_int) as u64;
            let mb: u64 = ((b as int * 0x9E37_79B9_7F4A_7C15_int)
                % 0x1_0000_0000_0000_0000_int) as u64;
            Self::lemma_shift_xor_injective(ma, mb);
            Self::lemma_mul_low_injective(a, b);
        }

        proof fn lemma_salt_mask_nonzero(s: u64)
            requires
                s != 0u64,
            ensures
                Self::spec_salt_mask(s) != 0u64,
        {
            assert((0u64 ^ (0u64 >> 30u32)) == 0u64) by (bit_vector);
            if Self::spec_salt_mask(s) == 0u64 {
                Self::lemma_salt_mask_injective(s, 0u64);
            }
        }

        /// Prove that distinct [`SessionRunSalt`] values across the full 63-bit
        /// domain always produce distinct [`SessionOriginDigest`]s for any base.
        pub proof fn with_run_salt_separates_distinct_salts(
            self,
            salt_a: SessionRunSalt,
            salt_b: SessionRunSalt,
        )
            requires
                1 <= salt_a@ <= 9_223_372_036_854_775_807,
                1 <= salt_b@ <= 9_223_372_036_854_775_807,
                salt_a@ != salt_b@,
            ensures
                self.spec_with_run_salt(salt_a) != self.spec_with_run_salt(salt_b),
        {
            let low: u64 = self.low;
            let sa: u64 = salt_a@ as u64;
            let sb: u64 = salt_b@ as u64;
            let ba: u64 = Self::spec_salt_mask(sa);
            let bb: u64 = Self::spec_salt_mask(sb);
            if self.spec_with_run_salt(salt_a) == self.spec_with_run_salt(salt_b) {
                assert((low ^ ba) == (low ^ bb));
                assert(ba == bb) by (bit_vector)
                    requires
                        (low ^ ba) == (low ^ bb),
                {}
                Self::lemma_salt_mask_injective(sa, sb);
            }
        }

        /// Prove that mixing any [`SessionRunSalt`] always produces a digest
        /// distinct from the unsalted base [`SessionOriginDigest`].
        pub proof fn with_run_salt_differs_from_base(self, salt: SessionRunSalt)
            requires
                1 <= salt@ <= 9_223_372_036_854_775_807,
            ensures
                self.spec_with_run_salt(salt) != self,
        {
            let low: u64 = self.low;
            let s: u64 = salt@ as u64;
            let b: u64 = Self::spec_salt_mask(s);
            Self::lemma_salt_mask_nonzero(s);
            assert((low ^ b) != low) by (bit_vector)
                requires
                    b != 0u64,
            {}
        }

        /// Prove that mixing a fixed [`SessionRunSalt`] preserves distinctness
        /// of any two distinct base [`SessionOriginDigest`]s.
        pub proof fn with_run_salt_preserves_distinct_bases(
            base_a: Self,
            base_b: Self,
            salt: SessionRunSalt,
        )
            requires
                1 <= salt@ <= 9_223_372_036_854_775_807,
                base_a != base_b,
            ensures
                base_a.spec_with_run_salt(salt) != base_b.spec_with_run_salt(salt),
        {
            let la: u64 = base_a.low;
            let lb: u64 = base_b.low;
            let ha: u64 = base_a.high;
            let hb: u64 = base_b.high;
            let s: u64 = salt@ as u64;
            let b: u64 = Self::spec_salt_mask(s);
            if base_a.spec_with_run_salt(salt) == base_b.spec_with_run_salt(salt) {
                assert((la ^ b) == (lb ^ b));
                assert(la == lb) by (bit_vector)
                    requires
                        (la ^ b) == (lb ^ b),
                {}
                let sum: u64 = ((b as int + la as int)
                    % 0x1_0000_0000_0000_0000_int) as u64;
                let prod: u64 = ((sum as int * 0xBF58_476D_1CE4_E5B9_int)
                    % 0x1_0000_0000_0000_0000_int) as u64;
                let h_mix: u64 = prod ^ 0x6C62_272E_07BB_0142u64;
                assert((ha ^ h_mix) == (hb ^ h_mix));
                assert(ha == hb) by (bit_vector)
                    requires
                        (ha ^ h_mix) == (hb ^ h_mix),
                {}
            }
        }
    }

    /// Durable identity binding a [`crate::WorkerPort`] to one `Session`.
    ///
    /// Pairs the `Session`'s [`SessionId`] with a deterministic [`SessionOriginDigest`]
    /// derived from the persisted `Fact::SessionStarted` origin (`EventId`, `SessionId`,
    /// initial `WorkflowNet`, initial `Context` contents, and entry outcome `GuardTag`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct SessionBinding {
        session_id: SessionId,
        origin_digest: SessionOriginDigest,
    }

    impl SessionBinding {
        /// Spec accessor for the bound [`SessionId`].
        pub closed spec fn spec_session_id(self) -> SessionId {
            self.session_id
        }

        /// Spec accessor for the bound [`SessionOriginDigest`].
        pub closed spec fn spec_origin_digest(self) -> SessionOriginDigest {
            self.origin_digest
        }

        /// Construct a [`SessionBinding`] from a `SessionId` and its [`SessionOriginDigest`].
        #[inline]
        #[must_use]
        pub const fn new(session_id: SessionId, origin_digest: SessionOriginDigest) -> (out: Self)
            ensures
                out.spec_session_id() == session_id,
                out.spec_origin_digest() == origin_digest,
        {
            Self { session_id, origin_digest }
        }

        /// Return the bound [`SessionId`].
        #[inline]
        #[must_use]
        pub const fn session_id(self) -> (out: SessionId)
            ensures
                out == self.spec_session_id(),
        {
            self.session_id
        }

        /// Return the bound [`SessionOriginDigest`].
        #[inline]
        #[must_use]
        pub const fn origin_digest(self) -> (out: SessionOriginDigest)
            ensures
                out == self.spec_origin_digest(),
        {
            self.origin_digest
        }
    }

    /// Typed rejection returned by [`WorkerSessionSlot`] and [`crate::WorkerPort::bind_session`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum WorkerSessionError {
        /// Worker is already bound to a different durable [`SessionBinding`].
        AlreadyBound(SessionBinding),
        /// Worker is unbound yet already retains dispatched, in-flight, or buffered work.
        DirtyUnbound,
    }

    /// Write-once durable [`SessionBinding`] slot for retaining [`crate::WorkerPort`]s.
    ///
    /// Starts unbound, accepts one [`SessionBinding`] on first attachment, succeeds
    /// idempotently for identical bindings, and fails closed with the existing
    /// binding on any cross-`Session` mismatch.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct WorkerSessionSlot {
        bound: Option<SessionBinding>,
    }

    impl WorkerSessionSlot {
        /// Spec accessor for the bound [`SessionBinding`].
        pub closed spec fn spec_bound(self) -> Option<SessionBinding> {
            self.bound
        }

        /// Construct an unbound [`WorkerSessionSlot`].
        #[inline]
        #[must_use]
        pub const fn new() -> (out: Self)
            ensures
                out.spec_bound() is None,
        {
            Self { bound: None }
        }

        /// Return the currently bound [`SessionBinding`], if any.
        #[inline]
        #[must_use]
        pub const fn binding(&self) -> (out: Option<SessionBinding>)
            ensures
                out == self.spec_bound(),
        {
            self.bound
        }

        /// Bind once to `expected`, succeeding idempotently for identical bindings
        /// and failing closed with `Err(existing)` without overwriting on mismatch.
        ///
        /// # Errors
        ///
        /// Returns `Err(existing)` when this slot is already bound to a different
        /// [`SessionBinding`].
        pub fn bind_or_verify(&mut self, expected: SessionBinding) -> (out: Result<(), SessionBinding>)
            ensures
                match old(self).spec_bound() {
                    None => out is Ok && final(self).spec_bound() == Some(expected),
                    Some(existing) => {
                        if existing.spec_session_id()@ == expected.spec_session_id()@
                            && existing.spec_origin_digest().spec_high()
                                == expected.spec_origin_digest().spec_high()
                            && existing.spec_origin_digest().spec_low()
                                == expected.spec_origin_digest().spec_low()
                        {
                            out is Ok && final(self).spec_bound() == Some(existing)
                        } else {
                            out == Err(existing) && final(self).spec_bound() == Some(existing)
                        }
                    }
                },
        {
            match self.bound {
                None => {
                    self.bound = Some(expected);
                    Ok(())
                }
                Some(existing) => {
                    if existing.session_id.as_u64() == expected.session_id.as_u64()
                        && existing.origin_digest.high == expected.origin_digest.high
                        && existing.origin_digest.low == expected.origin_digest.low
                    {
                        Ok(())
                    } else {
                        Err(existing)
                    }
                }
            }
        }

        /// Bind once to `expected` only when `retention` is [`WorkerRetentionState::Clean`],
        /// succeeding idempotently for identical bindings and failing closed without
        /// overwriting on mismatch or dirty unbound state.
        ///
        /// # Errors
        ///
        /// Returns [`WorkerSessionError::DirtyUnbound`] when unbound with retained work,
        /// or [`WorkerSessionError::AlreadyBound`] when bound to a different [`SessionBinding`].
        pub fn bind_or_verify_with_state(
            &mut self,
            expected: SessionBinding,
            retention: WorkerRetentionState,
        ) -> (out: Result<(), WorkerSessionError>)
            ensures
                match old(self).spec_bound() {
                    None => {
                        if matches!(retention, WorkerRetentionState::Clean) {
                            out is Ok && final(self).spec_bound() == Some(expected)
                        } else {
                            out == Err(WorkerSessionError::DirtyUnbound)
                                && final(self).spec_bound() is None
                        }
                    }
                    Some(existing) => {
                        if existing.spec_session_id()@ == expected.spec_session_id()@
                            && existing.spec_origin_digest().spec_high()
                                == expected.spec_origin_digest().spec_high()
                            && existing.spec_origin_digest().spec_low()
                                == expected.spec_origin_digest().spec_low()
                        {
                            out is Ok && final(self).spec_bound() == Some(existing)
                        } else {
                            out == Err(WorkerSessionError::AlreadyBound(existing))
                                && final(self).spec_bound() == Some(existing)
                        }
                    }
                },
        {
            match self.bound {
                None => match retention {
                    WorkerRetentionState::Clean => {
                        self.bound = Some(expected);
                        Ok(())
                    }
                    WorkerRetentionState::RetainingWork => Err(WorkerSessionError::DirtyUnbound),
                },
                Some(existing) => {
                    if existing.session_id.as_u64() == expected.session_id.as_u64()
                        && existing.origin_digest.high == expected.origin_digest.high
                        && existing.origin_digest.low == expected.origin_digest.low
                    {
                        Ok(())
                    } else {
                        Err(WorkerSessionError::AlreadyBound(existing))
                    }
                }
            }
        }
    }

    impl ArtifactStatus {
        /// Return `true` when the artifact payload is [`ArtifactStatus::Available`].
        #[inline]
        #[must_use]
        pub const fn is_available(self) -> (out: bool)
            ensures
                out <==> matches!(self, ArtifactStatus::Available),
        {
            matches!(self, Self::Available)
        }

        /// Return `true` when the lookup failure is transient and safe to retry.
        #[inline]
        #[must_use]
        pub const fn is_retryable(self) -> (out: bool)
            ensures
                out <==> matches!(self, ArtifactStatus::TransientlyUnavailable),
        {
            matches!(self, Self::TransientlyUnavailable)
        }
    }

    impl TickKind {
        /// Return `true` when the tick recorded either an accepted `Fact` or a refused report.
        #[inline]
        #[must_use]
        pub const fn made_progress(self) -> (out: bool)
            ensures
                out <==> matches!(self, TickKind::Progressed | TickKind::ReportRefused),
        {
            matches!(self, Self::Progressed | Self::ReportRefused)
        }

        /// Return `true` when the `Session` reached a terminal tick classification (`Completed` or `Stuck`).
        #[inline]
        #[must_use]
        pub const fn is_terminal(self) -> (out: bool)
            ensures
                out <==> matches!(self, TickKind::Completed | TickKind::Stuck),
        {
            matches!(self, Self::Completed | Self::Stuck)
        }
    }

    impl JobReportSeq {
        /// Return the underlying raw `u64` value in `1..=9223372036854775807`.
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 9_223_372_036_854_775_807,
        {
            self.as_inner().get()
        }

        /// Validate `raw` (`1..=9223372036854775807`) and construct a [`JobReportSeq`].
        #[inline]
        #[must_use]
        pub fn try_from_u64(raw: u64) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= 9_223_372_036_854_775_807) <==> out is Some,
                out matches Some(seq) ==> seq@ == raw,
        {
            let nz = NonZeroU64::new(raw)?;
            Self::try_new(nz).ok()
        }

        /// Specification predicate: `true` when a strictly greater [`JobReportSeq`] exists.
        pub open spec fn spec_has_next(self) -> bool {
            self@ < 9_223_372_036_854_775_807
        }

        /// Return the next strictly greater [`JobReportSeq`], or `None` at [`Self::MAX`].
        #[inline]
        #[must_use]
        pub fn next(self) -> (out: Option<Self>)
            ensures
                self.spec_has_next() <==> out is Some,
                out matches Some(next) ==> (next@ == self@ + 1 && next@ <= 9_223_372_036_854_775_807),
                out is None ==> self@ == 9_223_372_036_854_775_807,
        {
            let raw = self.as_u64();
            if raw < 9_223_372_036_854_775_807 {
                Self::try_from_u64(raw + 1)
            } else {
                None
            }
        }
    }

    /// Canonical specification classifying `received` against the `expected` [`JobReportSeq`].
    pub open spec fn spec_classify_report_seq(
        expected: JobReportSeq,
        received: JobReportSeq,
    ) -> ReportSeqDisposition {
        if received@ == expected@ {
            ReportSeqDisposition::InOrder
        } else if received@ > expected@ {
            ReportSeqDisposition::OutOfOrderFuture
        } else {
            ReportSeqDisposition::StaleOrDuplicate
        }
    }

    /// Classify a received per-job report sequence number against the next expected sequence.
    #[inline]
    #[must_use]
    pub const fn check_report_seq(
        expected: JobReportSeq,
        received: JobReportSeq,
    ) -> (out: ReportSeqDisposition)
        ensures
            out == spec_classify_report_seq(expected, received),
            matches!(out, ReportSeqDisposition::InOrder) <==> received@ == expected@,
            matches!(out, ReportSeqDisposition::OutOfOrderFuture) <==> received@ > expected@,
            matches!(out, ReportSeqDisposition::StaleOrDuplicate) <==> received@ < expected@,
    {
        let exp = expected.as_u64();
        let rec = received.as_u64();
        if rec == exp {
            ReportSeqDisposition::InOrder
        } else if rec > exp {
            ReportSeqDisposition::OutOfOrderFuture
        } else {
            ReportSeqDisposition::StaleOrDuplicate
        }
    }

    /// Prove trichotomy: every `(expected, received)` sequence pair classifies uniquely.
    pub proof fn report_seq_trichotomy(expected: JobReportSeq, received: JobReportSeq)
        ensures
            (spec_classify_report_seq(expected, received) == ReportSeqDisposition::InOrder)
                <==> (received@ == expected@),
            (spec_classify_report_seq(expected, received) == ReportSeqDisposition::OutOfOrderFuture)
                <==> (received@ > expected@),
            (spec_classify_report_seq(expected, received) == ReportSeqDisposition::StaleOrDuplicate)
                <==> (received@ < expected@),
    {
    }

    /// Monotonic durable per-job worker report cursor tracking either the next
    /// expected [`JobReportSeq`] or sequence exhaustion after consuming
    /// [`JobReportSeq::MAX`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum JobReportCursor {
        /// Next expected monotonic [`JobReportSeq`].
        Next(JobReportSeq),
        /// Sequence space ([`JobReportSeq::MAX`]) was consumed; no further sequences exist.
        Exhausted,
    }

    impl JobReportCursor {
        /// Spec predicate: `true` when `seq` has already been consumed according to `self`.
        pub open spec fn spec_is_consumed(self, seq: JobReportSeq) -> bool {
            match self {
                Self::Next(next_expected) => seq@ < next_expected@,
                Self::Exhausted => true,
            }
        }

        /// Advance past a consumed [`JobReportSeq`], returning [`Self::Exhausted`]
        /// when `seq` is [`JobReportSeq::MAX`].
        #[inline]
        #[must_use]
        pub fn after_consumed(seq: JobReportSeq) -> (out: Self)
            ensures
                seq.spec_has_next() <==> (out matches JobReportCursor::Next(_)),
                out matches JobReportCursor::Next(next) ==> (next@ == seq@ + 1 && next@ <= 9_223_372_036_854_775_807),
                (out is Exhausted) <==> (seq@ == 9_223_372_036_854_775_807),
                out.spec_is_consumed(seq),
        {
            match seq.next() {
                Some(next) => Self::Next(next),
                None => Self::Exhausted,
            }
        }

        /// Return `true` when `seq` has already been consumed according to `self`.
        #[inline]
        #[must_use]
        pub const fn is_consumed(self, seq: JobReportSeq) -> (out: bool)
            ensures
                out == self.spec_is_consumed(seq),
        {
            match self {
                Self::Next(next_expected) => seq.as_u64() < next_expected.as_u64(),
                Self::Exhausted => true,
            }
        }

        /// Return the next expected [`JobReportSeq`], or `None` when [`Self::Exhausted`].
        #[inline]
        #[must_use]
        pub const fn next_seq(self) -> (out: Option<JobReportSeq>)
            ensures
                match self {
                    JobReportCursor::Next(seq) => out == Some(seq),
                    JobReportCursor::Exhausted => out is None,
                },
        {
            match self {
                Self::Next(seq) => Some(seq),
                Self::Exhausted => None,
            }
        }

        /// Return `true` when sequence space is exhausted ([`JobReportSeq::MAX`] consumed).
        #[inline]
        #[must_use]
        pub const fn is_exhausted(self) -> (out: bool)
            ensures
                out <==> (self is Exhausted),
        {
            matches!(self, Self::Exhausted)
        }

        /// Return `true` when `self` counts every sequence as consumed that `other` does.
        #[inline]
        #[must_use]
        pub(crate) const fn covers(self, other: Self) -> (out: bool)
            ensures
                out ==> forall|seq: JobReportSeq| #[trigger] other.spec_is_consumed(seq)
                    ==> self.spec_is_consumed(seq),
                !out ==> (self matches JobReportCursor::Next(next)
                    && other.spec_is_consumed(next)),
        {
            match (self, other) {
                (Self::Exhausted, _) => true,
                (Self::Next(_), Self::Exhausted) => false,
                (Self::Next(a), Self::Next(b)) => a.as_u64() >= b.as_u64(),
            }
        }

        /// Return the monotonic maximum of `self` and `other`, treating
        /// [`Self::Exhausted`] as strictly greater than every [`Self::Next`].
        #[inline]
        #[must_use]
        pub const fn max_cursor(self, other: Self) -> (out: Self)
            ensures
                forall|seq: JobReportSeq|
                    #[trigger] out.spec_is_consumed(seq)
                        <==> (self.spec_is_consumed(seq) || other.spec_is_consumed(seq)),
        {
            match (self, other) {
                (Self::Exhausted, _) | (_, Self::Exhausted) => Self::Exhausted,
                (Self::Next(a), Self::Next(b)) => {
                    if a.as_u64() >= b.as_u64() {
                        Self::Next(a)
                    } else {
                        Self::Next(b)
                    }
                }
            }
        }
    }

    impl WorkerJobOwnership {
        /// Return `true` when the worker actively owns in-flight state or an unacknowledged report for the `Job`.
        #[inline]
        #[must_use]
        pub const fn is_owned(self) -> (out: bool)
            ensures
                out <==> matches!(self, WorkerJobOwnership::Owned),
        {
            matches!(self, Self::Owned)
        }
    }

    impl WorkerRetentionState {
        /// Return `true` when the worker holds zero retained work.
        #[inline]
        #[must_use]
        pub const fn is_clean(self) -> (out: bool)
            ensures
                out <==> matches!(self, WorkerRetentionState::Clean),
        {
            matches!(self, Self::Clean)
        }

        /// Return `true` when the worker holds dispatched, queued, in-flight, or unacknowledged work.
        #[inline]
        #[must_use]
        pub const fn has_retained_work(self) -> (out: bool)
            ensures
                out <==> matches!(self, WorkerRetentionState::RetainingWork),
        {
            matches!(self, Self::RetainingWork)
        }
    }

    impl LogTailHealth {
        /// Return `true` when an unacknowledged incomplete trailing line was observed at EOF.
        #[inline]
        #[must_use]
        pub const fn is_torn(self) -> (out: bool)
            ensures
                out <==> matches!(self, LogTailHealth::TornTrailingLine),
        {
            matches!(self, Self::TornTrailingLine)
        }
    }

    impl LogDigestStatus {
        /// Spec definition of [`LogDigestStatus::combine`].
        pub open spec fn spec_combine(self, other: Self) -> Self {
            match (self, other) {
                (Self::Verified, Self::Verified) => Self::Verified,
                _ => Self::LegacyUnchecked,
            }
        }

        /// Verified implementation of [`LogDigestStatus::is_verified`].
        #[inline]
        #[must_use]
        pub(crate) const fn verified_is_verified(self) -> (out: bool)
            ensures
                out <==> matches!(self, LogDigestStatus::Verified),
        {
            matches!(self, Self::Verified)
        }

        /// Verified implementation of [`LogDigestStatus::is_legacy_unchecked`].
        #[inline]
        #[must_use]
        pub(crate) const fn verified_is_legacy_unchecked(self) -> (out: bool)
            ensures
                out <==> matches!(self, LogDigestStatus::LegacyUnchecked),
        {
            matches!(self, Self::LegacyUnchecked)
        }

        /// Verified implementation of [`LogDigestStatus::combine`].
        #[inline]
        #[must_use]
        pub(crate) const fn verified_combine(self, other: Self) -> (out: Self)
            ensures
                out == self.spec_combine(other),
                (out == LogDigestStatus::Verified)
                    <==> (self == LogDigestStatus::Verified && other == LogDigestStatus::Verified),
                (out == LogDigestStatus::LegacyUnchecked)
                    <==> (self == LogDigestStatus::LegacyUnchecked
                        || other == LogDigestStatus::LegacyUnchecked),
        {
            match (self, other) {
                (Self::Verified, Self::Verified) => Self::Verified,
                _ => Self::LegacyUnchecked,
            }
        }
    }

    /// Formal proof that [`LogDigestStatus::combine`] forms a commutative
    /// idempotent monoid with identity [`LogDigestStatus::Verified`] and
    /// absorbing element [`LogDigestStatus::LegacyUnchecked`].
    pub proof fn lemma_log_digest_status_monoid(
        a: LogDigestStatus,
        b: LogDigestStatus,
        c: LogDigestStatus,
    )
        ensures
            a.spec_combine(b) == b.spec_combine(a),
            a.spec_combine(b).spec_combine(c) == a.spec_combine(b.spec_combine(c)),
            a.spec_combine(a) == a,
            a.spec_combine(LogDigestStatus::Verified) == a,
            LogDigestStatus::Verified.spec_combine(a) == a,
            a.spec_combine(LogDigestStatus::LegacyUnchecked) == LogDigestStatus::LegacyUnchecked,
            LogDigestStatus::LegacyUnchecked.spec_combine(a) == LogDigestStatus::LegacyUnchecked,
    {
    }

    impl TickMode {
        /// Return `true` only when `self` permits submitting new `Created` `Job`s.
        #[inline]
        #[must_use]
        pub const fn allows_job_submission(self) -> (out: bool)
            ensures
                out <==> matches!(self, TickMode::Normal),
        {
            matches!(self, Self::Normal)
        }
    }

    /// Typed error returned when a persisted artifact declares an unsupported
    /// future `format_version` strictly greater than [`FormatVersion::CURRENT`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct UnsupportedFormatVersion {
        artifact: PersistedArtifactKind,
        found: u64,
        max_supported: FormatVersion,
    }

    impl UnsupportedFormatVersion {
        /// Spec accessor for the persisted artifact kind whose version was rejected.
        pub closed spec fn spec_artifact(self) -> PersistedArtifactKind {
            self.artifact
        }

        /// Spec accessor for the unsupported numeric `format_version` observed on disk.
        pub closed spec fn spec_found(self) -> u64 {
            self.found
        }

        /// Spec accessor for the maximum supported [`FormatVersion`].
        pub closed spec fn spec_max_supported(self) -> FormatVersion {
            self.max_supported
        }

        /// Return the persisted artifact kind whose `format_version` was rejected.
        #[inline]
        #[must_use]
        pub const fn artifact(self) -> (out: PersistedArtifactKind)
            ensures
                out == self.spec_artifact(),
        {
            self.artifact
        }

        /// Return the unsupported numeric `format_version` observed on disk.
        #[inline]
        #[must_use]
        pub const fn found(self) -> (out: u64)
            ensures
                out == self.spec_found(),
        {
            self.found
        }

        /// Return the maximum supported [`FormatVersion`].
        #[inline]
        #[must_use]
        pub const fn max_supported(self) -> (out: FormatVersion)
            ensures
                out == self.spec_max_supported(),
        {
            self.max_supported
        }
    }

    /// Canonical specification decoding an optional raw `format_version` integer
    /// into a bounded [`FormatVersion`] or failing closed on future versions.
    pub open spec fn spec_decode_format_version(raw: Option<u64>) -> Option<int> {
        match raw {
            None => Some(0int),
            Some(v) => if v <= 3u64 {
                Some(v as int)
            } else {
                None
            },
        }
    }

    impl FormatVersion {
        /// Verified implementation of [`FormatVersion::legacy_v0`].
        #[inline]
        #[must_use]
        pub(crate) const fn verified_legacy_v0() -> (out: Self)
            ensures
                out@ == 0int,
        {
            Self::const_new::<0>()
        }

        /// Verified implementation of [`FormatVersion::current`].
        #[inline]
        #[must_use]
        pub(crate) const fn verified_current() -> (out: Self)
            ensures
                out@ == 3int,
        {
            Self::const_new::<3>()
        }

        /// Verified implementation of [`FormatVersion::as_u8`].
        #[inline]
        #[must_use]
        pub(crate) const fn verified_as_u8(self) -> (out: u8)
            ensures
                out as int == self@,
                out <= 3u8,
        {
            *self.as_inner()
        }

        /// Verified implementation of [`FormatVersion::is_legacy`].
        #[inline]
        #[must_use]
        pub(crate) const fn verified_is_legacy(self) -> (out: bool)
            ensures
                out <==> self@ == 0int,
        {
            self.verified_as_u8() == 0
        }

        /// Verified implementation of [`FormatVersion::is_current`].
        #[inline]
        #[must_use]
        pub(crate) const fn verified_is_current(self) -> (out: bool)
            ensures
                out <==> self@ == 3int,
        {
            self.verified_as_u8() == 3
        }

        /// Verified implementation of [`FormatVersion::requires_line_digest`].
        #[inline]
        #[must_use]
        pub(crate) const fn verified_requires_line_digest(self) -> (out: bool)
            ensures
                out <==> self@ == 3int,
                !out <==> self@ <= 2int,
        {
            self.verified_as_u8() == 3
        }

        /// Verified implementation of [`FormatVersion::decode_optional`].
        ///
        /// # Errors
        ///
        /// Returns [`UnsupportedFormatVersion`] when `raw` is `Some(found)` with
        /// `found > 3`.
        #[inline]
        pub(crate) const fn verified_decode_optional(
            artifact: PersistedArtifactKind,
            raw: Option<u64>,
        ) -> (out: Result<Self, UnsupportedFormatVersion>)
            ensures
                match out {
                    Ok(ver) => spec_decode_format_version(raw) == Some(ver@),
                    Err(err) => {
                        spec_decode_format_version(raw) is None
                            && err.spec_artifact() == artifact
                            && raw == Some(err.spec_found())
                            && err.spec_found() > 3u64
                            && err.spec_max_supported()@ == 3int
                    }
                },
        {
            match raw {
                None | Some(0) => Ok(Self::verified_legacy_v0()),
                Some(1) => Ok(Self::const_new::<1>()),
                Some(2) => Ok(Self::const_new::<2>()),
                Some(3) => Ok(Self::verified_current()),
                Some(found) => Err(UnsupportedFormatVersion {
                    artifact,
                    found,
                    max_supported: Self::verified_current(),
                }),
            }
        }
    }

    /// Verified implementation of [`check_line_digest_requirement`].
    #[inline]
    pub(crate) const fn verified_check_line_digest_requirement(
        version: FormatVersion,
        has_verified_digest: bool,
    ) -> (out: Result<LogDigestStatus, CorruptLogReason>)
        ensures
            (version@ == 3int && has_verified_digest)
                <==> (out == Ok(LogDigestStatus::Verified)),
            (version@ <= 2int && !has_verified_digest)
                <==> (out == Ok(LogDigestStatus::LegacyUnchecked)),
            (version@ == 3int && !has_verified_digest)
                <==> (out == Err(CorruptLogReason::LineDigestMissing)),
            (version@ <= 2int && has_verified_digest)
                <==> (out == Err(CorruptLogReason::LineDigestMismatch)),
    {
        if version.verified_requires_line_digest() {
            if has_verified_digest {
                Ok(LogDigestStatus::Verified)
            } else {
                Err(CorruptLogReason::LineDigestMissing)
            }
        } else if has_verified_digest {
            Err(CorruptLogReason::LineDigestMismatch)
        } else {
            Ok(LogDigestStatus::LegacyUnchecked)
        }
    }

    /// Closed four-state input to the Verus-verified total [`diagnose_tick_outcome`] function.
    ///
    /// Both `Selected` and `Blocked` carry Verus-proven non-empty [`BlockedCounts`],
    /// so [`diagnose_tick_outcome`] is unconditionally total with zero fallback arms.
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    pub enum TickDiagnosisInput<T> {
        /// Scheduler selected `Created` `Job`s while diagnosing without submitting;
        /// carries the Verus-proven non-empty [`BlockedCounts`].
        Selected(BlockedCounts),
        /// Scheduler reported `Blocked` with Verus-proven non-empty [`BlockedCounts`].
        Blocked(BlockedCounts),
        /// Scheduler reported `Stuck` with non-empty unmatched guarded `Token`s.
        Stuck(T),
        /// Scheduler reported `Waiting`; completion depends on root exit and drained scopes.
        Waiting {
            /// Whether the root `WorkflowNet` `exit` place holds at least one `Token`.
            root_exited: bool,
            /// Whether every `ScopeInstance` has zero active work.
            scopes_drained: bool,
        },
    }

    /// Closed four-state Verus-verified classification returned by [`diagnose_tick_outcome`].
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    pub enum DiagnosedTickOutcome<T> {
        /// Root `WorkflowNet` returned exit output and every `ScopeInstance` drained.
        Completed,
        /// Admitted or queued `Created` `Job`s prevent further progress without mutation.
        Blocked(BlockedCounts),
        /// Unmatched guarded `Token`s exist with zero ready work or open `Job`s.
        Stuck(T),
        /// Quiescent `Session` awaiting external input or `StartSession`.
        Idle,
    }

    impl<T> DiagnosedTickOutcome<T> {
        /// Return the closed [`TickKind`] corresponding to this diagnosed outcome.
        #[inline]
        #[must_use]
        pub const fn kind(&self) -> (out: TickKind)
            ensures
                self is Completed <==> out == TickKind::Completed,
                self is Blocked <==> out == TickKind::Blocked,
                self is Stuck <==> out == TickKind::Stuck,
                self is Idle <==> out == TickKind::Idle,
        {
            match self {
                Self::Completed => TickKind::Completed,
                Self::Blocked(_) => TickKind::Blocked,
                Self::Stuck(_) => TickKind::Stuck,
                Self::Idle => TickKind::Idle,
            }
        }
    }

    /// Total Verus-verified mapping from scheduler disposition and completion flags
    /// to a non-mutating [`DiagnosedTickOutcome`].
    ///
    /// Unconditionally total with zero fallback arms:
    /// - `Selected(counts)` and `Blocked(counts)` always map to `Blocked(counts)`
    ///   and never collapse to `Idle`.
    /// - `Stuck(tokens)` always maps to `Stuck(tokens)`.
    /// - `Waiting { root_exited, scopes_drained }` maps to `Completed` if and only
    ///   if `root_exited && scopes_drained`, otherwise `Idle`.
    #[inline]
    #[must_use]
    pub fn diagnose_tick_outcome<T>(
        input: TickDiagnosisInput<T>,
    ) -> (out: DiagnosedTickOutcome<T>)
        ensures
            match input {
                TickDiagnosisInput::Selected(counts)
                | TickDiagnosisInput::Blocked(counts) => {
                    out == DiagnosedTickOutcome::Blocked(counts)
                }
                TickDiagnosisInput::Stuck(tokens) => out == DiagnosedTickOutcome::Stuck(tokens),
                TickDiagnosisInput::Waiting { root_exited, scopes_drained } => {
                    if root_exited && scopes_drained {
                        out == DiagnosedTickOutcome::Completed
                    } else {
                        out == DiagnosedTickOutcome::Idle
                    }
                }
            },
            (input is Selected || input is Blocked) ==> !(out is Idle),
            out is Completed <==> (
                input matches TickDiagnosisInput::Waiting { root_exited: true, scopes_drained: true }
            ),
    {
        match input {
            TickDiagnosisInput::Selected(counts) | TickDiagnosisInput::Blocked(counts) => {
                DiagnosedTickOutcome::Blocked(counts)
            }
            TickDiagnosisInput::Stuck(tokens) => DiagnosedTickOutcome::Stuck(tokens),
            TickDiagnosisInput::Waiting { root_exited, scopes_drained } => {
                if root_exited && scopes_drained {
                    DiagnosedTickOutcome::Completed
                } else {
                    DiagnosedTickOutcome::Idle
                }
            }
        }
    }

    impl StoreErrorKind {
        /// Spec classification partitioning every [`StoreErrorKind`] into
        /// [`StoreFailureClass::Permanent`] or [`StoreFailureClass::Transient`].
        pub open spec fn spec_failure_class(self) -> StoreFailureClass {
            match self {
                StoreErrorKind::LockHeld | StoreErrorKind::Io => StoreFailureClass::Transient,
                StoreErrorKind::DuplicateEvent
                | StoreErrorKind::RecordTooLarge
                | StoreErrorKind::InvalidRecord
                | StoreErrorKind::UnsupportedFormatVersion
                | StoreErrorKind::CapacityExceeded
                | StoreErrorKind::UnsupportedOperation
                | StoreErrorKind::CausalViolation
                | StoreErrorKind::ContextIntegrity
                | StoreErrorKind::CorruptLog
                | StoreErrorKind::InvalidPath
                | StoreErrorKind::Poisoned
                | StoreErrorKind::IdentityLost
                | StoreErrorKind::RollbackFailed => StoreFailureClass::Permanent,
            }
        }

        /// Spec predicate identifying permanent payload-level rejections.
        pub open spec fn spec_is_permanent_record_error(self) -> bool {
            matches!(self, StoreErrorKind::RecordTooLarge | StoreErrorKind::InvalidRecord)
        }

        /// Classify this [`StoreErrorKind`] totally into [`StoreFailureClass::Permanent`]
        /// or [`StoreFailureClass::Transient`].
        #[inline]
        #[must_use]
        pub const fn failure_class(self) -> (out: StoreFailureClass)
            ensures
                out == self.spec_failure_class(),
        {
            match self {
                Self::LockHeld | Self::Io => StoreFailureClass::Transient,
                Self::DuplicateEvent
                | Self::RecordTooLarge
                | Self::InvalidRecord
                | Self::UnsupportedFormatVersion
                | Self::CapacityExceeded
                | Self::UnsupportedOperation
                | Self::CausalViolation
                | Self::ContextIntegrity
                | Self::CorruptLog
                | Self::InvalidPath
                | Self::Poisoned
                | Self::IdentityLost
                | Self::RollbackFailed => StoreFailureClass::Permanent,
            }
        }

        /// Return `true` when retrying this failure class may succeed.
        #[inline]
        #[must_use]
        pub const fn is_transient(self) -> (out: bool)
            ensures
                out <==> (self.spec_failure_class() == StoreFailureClass::Transient),
        {
            matches!(self.failure_class(), StoreFailureClass::Transient)
        }

        /// Return `true` when this failure class is permanent.
        #[inline]
        #[must_use]
        pub const fn is_permanent(self) -> (out: bool)
            ensures
                out <==> (self.spec_failure_class() == StoreFailureClass::Permanent),
        {
            matches!(self.failure_class(), StoreFailureClass::Permanent)
        }

        /// Return `true` when this error is a permanent payload-level rejection
        /// (`RecordTooLarge` or `InvalidRecord`).
        #[inline]
        #[must_use]
        pub const fn is_permanent_record_error(self) -> (out: bool)
            ensures
                out == self.spec_is_permanent_record_error(),
                out ==> self.spec_failure_class() == StoreFailureClass::Permanent,
        {
            matches!(self, Self::RecordTooLarge | Self::InvalidRecord)
        }
    }

    /// Formal proof that [`StoreErrorKind::failure_class`] partitions all fifteen store error
    /// kinds cleanly into permanent vs transient and every permanent record error is permanent.
    pub proof fn lemma_store_error_kind_partition(kind: StoreErrorKind)
        ensures
            (kind.spec_failure_class() == StoreFailureClass::Transient)
                != (kind.spec_failure_class() == StoreFailureClass::Permanent),
            kind.spec_is_permanent_record_error()
                ==> kind.spec_failure_class() == StoreFailureClass::Permanent,
            StoreErrorKind::LockHeld.spec_failure_class() == StoreFailureClass::Transient,
            StoreErrorKind::Io.spec_failure_class() == StoreFailureClass::Transient,
            StoreErrorKind::DuplicateEvent.spec_failure_class() == StoreFailureClass::Permanent,
            StoreErrorKind::RecordTooLarge.spec_failure_class() == StoreFailureClass::Permanent,
            StoreErrorKind::InvalidRecord.spec_failure_class() == StoreFailureClass::Permanent,
            StoreErrorKind::UnsupportedFormatVersion.spec_failure_class()
                == StoreFailureClass::Permanent,
            StoreErrorKind::CapacityExceeded.spec_failure_class() == StoreFailureClass::Permanent,
            StoreErrorKind::UnsupportedOperation.spec_failure_class()
                == StoreFailureClass::Permanent,
            StoreErrorKind::CausalViolation.spec_failure_class() == StoreFailureClass::Permanent,
            StoreErrorKind::ContextIntegrity.spec_failure_class() == StoreFailureClass::Permanent,
            StoreErrorKind::CorruptLog.spec_failure_class() == StoreFailureClass::Permanent,
            StoreErrorKind::InvalidPath.spec_failure_class() == StoreFailureClass::Permanent,
            StoreErrorKind::Poisoned.spec_failure_class() == StoreFailureClass::Permanent,
            StoreErrorKind::IdentityLost.spec_failure_class() == StoreFailureClass::Permanent,
            StoreErrorKind::RollbackFailed.spec_failure_class() == StoreFailureClass::Permanent,
    {
    }

    /// Prove that [`ReportRefusalKind`] partitions into causal vs domain refusal classes.
    impl ReportRefusalKind {
        /// Spec predicate returning `true` when this refusal came from a kernel domain check.
        pub open spec fn spec_is_domain(self) -> bool {
            self == ReportRefusalKind::DomainRejected
        }

        /// Return `true` when this refusal came from a kernel domain check rather than causal log rules.
        #[inline]
        #[must_use]
        pub const fn is_domain(self) -> (out: bool)
            ensures
                out == self.spec_is_domain(),
        {
            matches!(self, Self::DomainRejected)
        }

        /// Return `true` when this refusal came from causal `EventLog` rules.
        #[inline]
        #[must_use]
        pub const fn is_causal(self) -> (out: bool)
            ensures
                out == !self.spec_is_domain(),
        {
            !self.is_domain()
        }
    }

    /// Formal proof that [`ReportRefusalKind::is_causal`] and [`ReportRefusalKind::is_domain`]
    /// cleanly partition all five closed refusal kinds.
    pub proof fn lemma_report_refusal_kind_partition(kind: ReportRefusalKind)
        ensures
            kind.spec_is_domain() != (!kind.spec_is_domain()),
            ReportRefusalKind::DomainRejected.spec_is_domain(),
            !ReportRefusalKind::RepeatedAcceptedId.spec_is_domain(),
            !ReportRefusalKind::RepeatedRejectedId.spec_is_domain(),
            !ReportRefusalKind::MissingCause.spec_is_domain(),
            !ReportRefusalKind::NonMonotonicProducerCause.spec_is_domain(),
    {
    }

    /// Spec predicate stating that a hash-chain step function `hash_step(tip, payload)`
    /// is collision-resistant (injective on `(tip, payload)`) and has no fixed points
    /// (`hash_step(tip, payload) != tip`).
    pub open spec fn spec_hash_step_collision_resistant(
        hash_step: spec_fn(int, int) -> int,
    ) -> bool {
        (forall|t1: int, p1: int, t2: int, p2: int|
            #[trigger] hash_step(t1, p1) == #[trigger] hash_step(t2, p2)
                ==> t1 == t2 && p1 == p2)
            && (forall|t: int, p: int| #[trigger] hash_step(t, p) != t)
    }

    /// Rolling cryptographic chain tip after sealing `prefixes` from `genesis`.
    pub open spec fn spec_line_chain_tip(
        genesis: int,
        hash_step: spec_fn(int, int) -> int,
        prefixes: Seq<int>,
    ) -> int
        decreases prefixes.len(),
    {
        if prefixes.len() == 0 {
            genesis
        } else {
            hash_step(
                spec_line_chain_tip(genesis, hash_step, prefixes.drop_last()),
                prefixes.last(),
            )
        }
    }

    /// Predicate stating that every line `i` in `(prefixes, digests)` carries the
    /// exact chained digest `hash_step(tip_i, prefixes[i])`.
    pub open spec fn spec_line_chain_valid(
        genesis: int,
        hash_step: spec_fn(int, int) -> int,
        prefixes: Seq<int>,
        digests: Seq<int>,
    ) -> bool {
        prefixes.len() == digests.len()
            && forall|i: int|
                0 <= i < prefixes.len() ==> #[trigger] digests[i] == hash_step(
                    spec_line_chain_tip(genesis, hash_step, prefixes.take(i)),
                    prefixes[i],
                )
    }

    /// Prove that every prefix `0..k` of a valid chained log remains valid,
    /// preserving clean crash-prefix and torn-trailing-line recovery semantics.
    pub proof fn lemma_line_chain_prefix_valid(
        genesis: int,
        hash_step: spec_fn(int, int) -> int,
        prefixes: Seq<int>,
        digests: Seq<int>,
        k: int,
    )
        requires
            spec_line_chain_valid(genesis, hash_step, prefixes, digests),
            0 <= k <= prefixes.len(),
        ensures
            spec_line_chain_valid(genesis, hash_step, prefixes.take(k), digests.take(k)),
    {
        assert forall|i: int| 0 <= i < k implies #[trigger] digests.take(k)[i] == hash_step(
            spec_line_chain_tip(genesis, hash_step, prefixes.take(k).take(i)),
            prefixes.take(k)[i],
        ) by {
            assert(prefixes.take(k).take(i) =~= prefixes.take(i));
            assert(digests.take(k)[i] == digests[i]);
            assert(prefixes.take(k)[i] == prefixes[i]);
        }
    }

    /// Prove that altering any line's payload bytes without recomputing its digest
    /// breaks chain validity under a collision-resistant step function.
    pub proof fn lemma_line_chain_tamper_rejected(
        genesis: int,
        hash_step: spec_fn(int, int) -> int,
        prefixes: Seq<int>,
        digests: Seq<int>,
        idx: int,
        new_prefix: int,
    )
        requires
            spec_hash_step_collision_resistant(hash_step),
            spec_line_chain_valid(genesis, hash_step, prefixes, digests),
            0 <= idx < prefixes.len(),
            new_prefix != prefixes[idx],
        ensures
            !spec_line_chain_valid(
                genesis,
                hash_step,
                prefixes.update(idx, new_prefix),
                digests,
            ),
    {
        let p2 = prefixes.update(idx, new_prefix);
        assert(p2.take(idx) =~= prefixes.take(idx));
        let tip = spec_line_chain_tip(genesis, hash_step, prefixes.take(idx));
        assert(digests[idx] == hash_step(tip, prefixes[idx]));
        if spec_line_chain_valid(genesis, hash_step, p2, digests) {
            assert(digests[idx] == hash_step(tip, p2[idx]));
            assert(hash_step(tip, new_prefix) == hash_step(tip, prefixes[idx]));
        }
    }

    /// Prove that deleting any non-final line (`0 <= idx < n - 1`) breaks chain
    /// validity under a collision-resistant, fixed-point-free step function.
    pub proof fn lemma_line_chain_non_final_deletion_rejected(
        genesis: int,
        hash_step: spec_fn(int, int) -> int,
        prefixes: Seq<int>,
        digests: Seq<int>,
        idx: int,
    )
        requires
            spec_hash_step_collision_resistant(hash_step),
            spec_line_chain_valid(genesis, hash_step, prefixes, digests),
            0 <= idx,
            idx + 1 < prefixes.len(),
        ensures
            !spec_line_chain_valid(
                genesis,
                hash_step,
                prefixes.remove(idx),
                digests.remove(idx),
            ),
    {
        let p2 = prefixes.remove(idx);
        let d2 = digests.remove(idx);
        assert(p2.take(idx) =~= prefixes.take(idx));
        assert(prefixes.take(idx + 1).drop_last() =~= prefixes.take(idx));
        assert(prefixes.take(idx + 1).last() == prefixes[idx]);
        let tip_idx = spec_line_chain_tip(genesis, hash_step, prefixes.take(idx));
        let tip_next = spec_line_chain_tip(genesis, hash_step, prefixes.take(idx + 1));
        assert(tip_next == hash_step(tip_idx, prefixes[idx]));
        assert(tip_next != tip_idx);
        assert(digests[idx + 1] == hash_step(tip_next, prefixes[idx + 1]));
        if spec_line_chain_valid(genesis, hash_step, p2, d2) {
            assert(d2[idx] == hash_step(tip_idx, p2[idx]));
            assert(d2[idx] == digests[idx + 1]);
            assert(p2[idx] == prefixes[idx + 1]);
            assert(hash_step(tip_idx, prefixes[idx + 1]) == hash_step(tip_next, prefixes[idx + 1]));
        }
    }

    /// Prove that swapping any two adjacent lines (`idx` and `idx + 1`) breaks chain
    /// validity even if both lines carried identical payloads.
    pub proof fn lemma_line_chain_adjacent_swap_rejected(
        genesis: int,
        hash_step: spec_fn(int, int) -> int,
        prefixes: Seq<int>,
        digests: Seq<int>,
        idx: int,
    )
        requires
            spec_hash_step_collision_resistant(hash_step),
            spec_line_chain_valid(genesis, hash_step, prefixes, digests),
            0 <= idx,
            idx + 1 < prefixes.len(),
        ensures
            !spec_line_chain_valid(
                genesis,
                hash_step,
                prefixes.update(idx, prefixes[idx + 1]).update(idx + 1, prefixes[idx]),
                digests.update(idx, digests[idx + 1]).update(idx + 1, digests[idx]),
            ),
    {
        let p2 = prefixes.update(idx, prefixes[idx + 1]).update(idx + 1, prefixes[idx]);
        let d2 = digests.update(idx, digests[idx + 1]).update(idx + 1, digests[idx]);
        assert(p2.take(idx) =~= prefixes.take(idx));
        assert(prefixes.take(idx + 1).drop_last() =~= prefixes.take(idx));
        assert(prefixes.take(idx + 1).last() == prefixes[idx]);
        let tip_idx = spec_line_chain_tip(genesis, hash_step, prefixes.take(idx));
        let tip_next = spec_line_chain_tip(genesis, hash_step, prefixes.take(idx + 1));
        assert(tip_next == hash_step(tip_idx, prefixes[idx]));
        assert(tip_next != tip_idx);
        assert(digests[idx + 1] == hash_step(tip_next, prefixes[idx + 1]));
        if spec_line_chain_valid(genesis, hash_step, p2, d2) {
            assert(d2[idx] == hash_step(tip_idx, p2[idx]));
            assert(d2[idx] == digests[idx + 1]);
            assert(p2[idx] == prefixes[idx + 1]);
            assert(hash_step(tip_idx, prefixes[idx + 1]) == hash_step(tip_next, prefixes[idx + 1]));
        }
    }

    /// Prove that duplicating any line immediately after itself breaks chain validity.
    pub proof fn lemma_line_chain_duplication_rejected(
        genesis: int,
        hash_step: spec_fn(int, int) -> int,
        prefixes: Seq<int>,
        digests: Seq<int>,
        idx: int,
    )
        requires
            spec_hash_step_collision_resistant(hash_step),
            spec_line_chain_valid(genesis, hash_step, prefixes, digests),
            0 <= idx < prefixes.len(),
        ensures
            !spec_line_chain_valid(
                genesis,
                hash_step,
                prefixes.insert(idx + 1, prefixes[idx]),
                digests.insert(idx + 1, digests[idx]),
            ),
    {
        let p2 = prefixes.insert(idx + 1, prefixes[idx]);
        let d2 = digests.insert(idx + 1, digests[idx]);
        assert(p2.take(idx + 1) =~= prefixes.take(idx + 1));
        assert(prefixes.take(idx + 1).drop_last() =~= prefixes.take(idx));
        assert(prefixes.take(idx + 1).last() == prefixes[idx]);
        let tip_idx = spec_line_chain_tip(genesis, hash_step, prefixes.take(idx));
        let tip_next = spec_line_chain_tip(genesis, hash_step, prefixes.take(idx + 1));
        assert(tip_next == hash_step(tip_idx, prefixes[idx]));
        assert(tip_next != tip_idx);
        assert(digests[idx] == hash_step(tip_idx, prefixes[idx]));
        if spec_line_chain_valid(genesis, hash_step, p2, d2) {
            assert(d2[idx + 1] == hash_step(tip_next, p2[idx + 1]));
            assert(d2[idx + 1] == digests[idx]);
            assert(p2[idx + 1] == prefixes[idx]);
            assert(hash_step(tip_next, prefixes[idx]) == hash_step(tip_idx, prefixes[idx]));
        }
    }

    /// Prove every [`FormatVersion`] is in `{0, 1, 2, 3}` and `spec_decode_format_version`
    /// accepts omitted/`0`/`1`/`2`/`3` while failing closed on `future > 3`.
    pub proof fn format_version_partition_and_fail_closed(
        tracked ver: FormatVersion,
        future: u64,
    )
        requires
            future > 3u64,
        ensures
            (ver@ == 0int) || (ver@ == 1int) || (ver@ == 2int) || (ver@ == 3int),
            spec_decode_format_version(None) == Some(0int),
            spec_decode_format_version(Some(0u64)) == Some(0int),
            spec_decode_format_version(Some(1u64)) == Some(1int),
            spec_decode_format_version(Some(2u64)) == Some(2int),
            spec_decode_format_version(Some(3u64)) == Some(3int),
            spec_decode_format_version(Some(future)) is None,
    {
        vstd::prelude::use_type_invariant(&ver);
    }
}

impl LogDigestStatus {
    /// Return `true` when every complete log record carried a verified line digest.
    #[inline]
    #[must_use]
    pub const fn is_verified(self) -> bool {
        self.verified_is_verified()
    }

    /// Return `true` when at least one legacy record was not digest-checked.
    #[inline]
    #[must_use]
    pub const fn is_legacy_unchecked(self) -> bool {
        self.verified_is_legacy_unchecked()
    }

    /// Combine two [`LogDigestStatus`] observations monotonically so any
    /// unchecked legacy record propagates across the entire replayed log.
    #[inline]
    #[must_use]
    pub const fn combine(self, other: Self) -> Self {
        self.verified_combine(other)
    }
}

impl FormatVersion {
    /// Return the legacy pre-versioning [`FormatVersion`] (`0`) for serde defaults.
    #[inline]
    #[must_use]
    pub const fn legacy_v0() -> Self {
        Self::verified_legacy_v0()
    }

    /// Return the current [`FormatVersion`] (`3`) emitted on all newly written artifacts.
    #[inline]
    #[must_use]
    pub const fn current() -> Self {
        Self::verified_current()
    }

    /// Return the numeric `u8` value of this [`FormatVersion`].
    #[inline]
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self.verified_as_u8()
    }

    /// Return `true` when this [`FormatVersion`] is legacy pre-versioning (`0`).
    #[inline]
    #[must_use]
    pub const fn is_legacy(self) -> bool {
        self.verified_is_legacy()
    }

    /// Return `true` when this [`FormatVersion`] is the current format (`3`).
    #[inline]
    #[must_use]
    pub const fn is_current(self) -> bool {
        self.verified_is_current()
    }

    /// Return `true` when JSONL records at this [`FormatVersion`] require a
    /// canonical trailing cryptographic SHA-256 `line_digest` field (`3`).
    #[inline]
    #[must_use]
    pub const fn requires_line_digest(self) -> bool {
        self.verified_requires_line_digest()
    }

    /// Decode an optional raw `format_version` discriminator for `artifact`.
    ///
    /// - `None` decodes explicitly as [`Self::LEGACY_V0`] (`0`).
    /// - `Some(0)` decodes as [`Self::LEGACY_V0`] (`0`).
    /// - `Some(1)` decodes as [`Self::V1`] (`1`).
    /// - `Some(2)` decodes as [`Self::V2`] (`2`).
    /// - `Some(3)` decodes as [`Self::CURRENT`] (`3`).
    /// - Any `Some(found)` strictly greater than `3` fails closed with
    ///   [`UnsupportedFormatVersion`].
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedFormatVersion`] when `raw` exceeds `3`.
    #[inline]
    pub const fn decode_optional(
        artifact: PersistedArtifactKind,
        raw: Option<u64>,
    ) -> Result<Self, UnsupportedFormatVersion> {
        Self::verified_decode_optional(artifact, raw)
    }
}

/// Verify the exact biconditional between a line's [`FormatVersion`] and
/// whether a verified trailing SHA-256 `line_digest` was present.
///
/// - `FormatVersion` `3` with a verified digest yields [`LogDigestStatus::Verified`].
/// - `FormatVersion` `0..=2` without a digest yields [`LogDigestStatus::LegacyUnchecked`].
/// - `FormatVersion` `3` without a verified digest fails closed with
///   [`CorruptLogReason::LineDigestMissing`].
/// - `FormatVersion` `0..=2` with a trailing digest fails closed with
///   [`CorruptLogReason::LineDigestMismatch`].
///
/// # Errors
///
/// Returns [`CorruptLogReason::LineDigestMissing`] or
/// [`CorruptLogReason::LineDigestMismatch`] when the digest requirement is violated.
#[inline]
pub const fn check_line_digest_requirement(
    version: FormatVersion,
    has_verified_digest: bool,
) -> Result<LogDigestStatus, CorruptLogReason> {
    verified_check_line_digest_requirement(version, has_verified_digest)
}

impl fmt::Display for UnsupportedFormatVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unsupported format_version {} in `{}` (maximum supported: {})",
            self.found,
            self.artifact.as_str(),
            self.max_supported.as_u8()
        )
    }
}

impl core::error::Error for UnsupportedFormatVersion {}

impl SessionOriginDigest {
    /// Compute the deterministic 128-bit FNV-1a [`SessionOriginDigest`] of `bytes`.
    #[inline]
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self::from_u128(fnv1a_128(bytes))
    }
}

impl fmt::Display for SessionOriginDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}{:016x}", self.high, self.low)
    }
}

impl fmt::Display for SessionBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "session {} ({})", self.session_id, self.origin_digest)
    }
}

impl fmt::Display for WorkerSessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyBound(existing) => {
                write!(f, "worker port is already bound to {existing}")
            }
            Self::DirtyUnbound => f.write_str("unbound worker port already holds retained work"),
        }
    }
}

impl core::error::Error for WorkerSessionError {}

#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionOriginDigestWire {
    high: u64,
    low: u64,
}

#[cfg(feature = "serde")]
impl serde::Serialize for SessionOriginDigest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SessionOriginDigestWire { high: self.high(), low: self.low() }.serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for SessionOriginDigest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = SessionOriginDigestWire::deserialize(deserializer)?;
        Ok(Self::from_parts(wire.high, wire.low))
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionBindingWire {
    session_id: SessionId,
    origin_digest: SessionOriginDigest,
}

#[cfg(feature = "serde")]
impl serde::Serialize for SessionBinding {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SessionBindingWire { session_id: self.session_id(), origin_digest: self.origin_digest() }
            .serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for SessionBinding {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = SessionBindingWire::deserialize(deserializer)?;
        Ok(Self::new(wire.session_id, wire.origin_digest))
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerSessionSlotWire {
    bound: Option<SessionBinding>,
}

#[cfg(feature = "serde")]
impl serde::Serialize for WorkerSessionSlot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        WorkerSessionSlotWire { bound: self.binding() }.serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for WorkerSessionSlot {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = WorkerSessionSlotWire::deserialize(deserializer)?;
        Ok(Self { bound: wire.bound })
    }
}

impl JobReportCursor {
    /// Initial cursor expecting [`JobReportSeq::INITIAL`] (`1`).
    pub const INITIAL: Self = Self::Next(JobReportSeq::INITIAL);
}

#[cfg(feature = "serde")]
impl serde::Serialize for JobReportCursor {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.next_seq().serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for JobReportCursor {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Option::<JobReportSeq>::deserialize(deserializer)? {
            Some(seq) => Ok(Self::Next(seq)),
            None => Ok(Self::Exhausted),
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/domain.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/domain.rs"]
mod proptests;
