//! Steppable `Runtime` `Coordinator` and injectable effect ports for Symbiote.
//!
//! This Tier 2 crate defines Verus-verified runtime domain types, ten
//! injectable Sans-I/O effect ports (`EventLogStore`, `ContextStoreSink`,
//! `WorkerPort`, `RuntimeEnv`, `ClockPort`, `DrainWaitPort`, `TempIdPort`,
//! `ArtifactStore`, `SoftLimitObserver`, and `SignalLogStore`) plus
//! re-exported `PatternCatalog`, a deterministic steppable `Coordinator` with
//! zero Tokio, network, or filesystem I/O, and optional `serde`-gated durable
//! on-disk persistence stores.
//!
//! # Crate-Local Vocabulary
//!
//! Cross-boundary runtime terms live in `spec/GLOSSARY.md`. Crate-local helper
//! enums stay documented here so the global glossary remains scoped to
//! cross-boundary contracts:
//!
//! - [`DrainWaitKind`]: Closed three-state classification (`BlockedPoll`,
//!   `WorkerDrain`, or `OrphanCleanup`) naming why a bounded drain or poll
//!   pause was requested through [`DrainWaitPort`].

#![forbid(unsafe_code)]

mod artifact_store;
mod babl_signal;
mod clock;
mod coordinator;
mod domain;
mod drain_wait;
mod env;
mod event_ledger;
mod event_store;
#[cfg(feature = "serde")]
mod file_store;
#[cfg(feature = "serde")]
mod format_version;
mod held_report;
mod job_watch;
mod producer;
mod refusal_limit;
mod rejected_reasons;
mod report_cursors;
mod soft_limit;
pub mod sync_probe;
mod temp_id;
mod worker;

pub use symbiote_atlas::PatternCatalog;
pub use symbiote_context::Context;
pub use symbiote_event_log::EventId;
pub use symbiote_kernel::EpochMillis;
pub use symbiote_scheduler::BlockedCounts;

pub use crate::artifact_store::{
    ArtifactLookup, ArtifactStore, ArtifactStoreError, DEFAULT_MAX_ARTIFACT_BYTES,
    InMemoryArtifactStore,
};
pub use crate::babl_signal::{
    BABL_SIGNAL_LOG_FILE_NAME, BablSignalLogError, EventLogSoftLimitObserver,
    FALLBACK_COMMIT_OID_HEX, InMemorySignalLogStore, MAX_BABL_SIGNAL_LINE_BYTES,
    RUN_PLAN_TELEMETRY_PRODUCER_ID, SOFT_LIMIT_PRODUCER_ID, SignalLogStore,
    allocate_next_signal_id, build_signal_subgraph, build_soft_limit_signal_event,
    resolve_commit_oid, soft_limit_subgraph, soft_limit_subgraph_spec,
};
#[cfg(feature = "serde")]
pub use crate::babl_signal::{
    BablSignalLogRecord, FileSignalLogStore, decode_babl_signal_log,
    decode_babl_signal_log_with_limits, decode_babl_signal_record, encode_babl_signal_record,
};
pub use crate::clock::{ClockPort, ManualClock, MonotonicInstant, SystemClock};
pub use crate::coordinator::{
    COORDINATOR_PRODUCER, CanonicalDigestEncoder, Coordinator, CoordinatorSteeringState,
    MAX_CANCEL_TERMINAL_WAIT_MILLIS, MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK,
    MAX_LATE_NOTIFICATION_DETAIL_BYTES, MAX_PENDING_STEERING_GUIDANCE, MAX_STEERING_GUIDANCE_BYTES,
    ReportDropCause, ReportRefusalReason, RuntimeError, SteeringError, SteeringGuidance,
    TickOutcome, WORKER_PRODUCER,
};
pub use crate::domain::{
    ArtifactDigest, ArtifactDigestError, ArtifactStatus, CorruptLogReason, DiagnosedTickOutcome,
    FormatVersion, FormatVersionError, InvalidRecordReason, JobReportCursor, JobReportSeq,
    LogDigestStatus, LogIntegrity, LogTailHealth, PersistedArtifactKind, ReportRefusalKind,
    ReportSeqDisposition, SessionBinding, SessionOriginDigest, SessionRunSalt, SessionRunSaltError,
    StoreCapacityResource, StoreCausalRefusalKind, StoreErrorKind, StoreFailureClass,
    StoreIdentityTarget, StoreIoErrorKind, StoreIoOp, StoreKind, StorePathError,
    StoreRollbackPhase, StoreUnsupportedOperation, TickDiagnosisInput, TickKind, TickMode,
    UnsupportedFormatVersion, WorkerJobOwnership, WorkerReportDigest, WorkerRetentionState,
    WorkerSessionError, WorkerSessionSlot, check_line_digest_requirement, check_report_seq,
    diagnose_tick_outcome, fnv1a_128_hex,
};
pub use crate::drain_wait::{
    ClockDrainWait, DrainWaitKind, DrainWaitPort, ManualDrainWait, drain_until,
};
pub use crate::env::{DeterministicEnv, EnvError, RuntimeEnv};
pub use crate::event_store::{
    AcceptedReportMetadata, ContextStoreSink, EventLogSnapshot, EventLogStore,
    ExpansionProposalIdentity, InMemoryEventLogStore, MAX_REJECTED_EVENTS,
    MAX_REJECTED_REASON_BYTES, MAX_REJECTED_REASON_TOTAL_BYTES, MAX_REPORT_CURSOR_RECORDS,
    NoopContextSink, StoreCausalViolation, StoreContextIntegrityError, StoreError,
};
#[cfg(feature = "serde")]
pub use crate::file_store::{
    ARTIFACTS_DIR_NAME, CONTEXT_LOG_FILE_NAME, CONTEXTS_FILE_NAME, DurableContextStore,
    EVENT_LOG_FILE_NAME, FileArtifactStore, FileContextLog, FileEventLogStore,
    MAX_CONTEXT_LOG_ENTRIES, MAX_CONTEXT_LOG_LINE_BYTES, MAX_CONTEXT_LOG_LINES,
    MAX_CONTEXTS_FILE_BYTES, MAX_EVENT_LOG_LINE_BYTES, MAX_JSON_NESTING_DEPTH, SessionPersistence,
    load_context_store, save_context_store, save_context_store_with_temp_id,
};
#[cfg(feature = "serde")]
pub use crate::format_version::{FormatVersionProbeError, probe_json_format_version};
pub use crate::producer::{
    ProducerDescriptor, ProducerDescriptorDecodeError, ProducerDescriptorLookup,
    ProducerPatternRef, ProducerProvenance, ProviderName, ProviderNameError, RecordedProducer,
};
pub use crate::refusal_limit::{MAX_STORED_REFUSALS_PER_JOB, RefusalLimit};
pub use crate::soft_limit::{
    BoundedResourceKind, NoopSoftLimitObserver, RecordingSoftLimitObserver, SoftLimitCrossing,
    SoftLimitObserver, observe_custom_soft_limit, observe_execution_soft_limits,
    observe_resource_soft_limit,
};
pub use crate::temp_id::{ManualTempIdPort, OsTempIdPort, TempIdPort};
pub use crate::worker::{
    CancelSignal, DispatchedJob, ExpansionProposal, JobDeadlineTarget, JobReportSequencer,
    MAX_OUT_OF_ORDER_REPORTS_PER_JOB, OrderedWorkerPort, PerJobReportOrderer, ReportOrderError,
    ResolvedExpansion, SequencedWorkerReport, WorkerError, WorkerPort, WorkerReport,
    WorkerSessionContextSlot, ownership_among, retention_of, retention_state_from_unacknowledged,
    verify_worker_session_binding, verify_worker_session_context_match,
};
