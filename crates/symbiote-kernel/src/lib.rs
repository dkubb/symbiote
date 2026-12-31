//! Lowered Petri execution authority and replayable state kernel for Symbiote.
//!
//! This Tier 1b crate defines bounded domain identifiers, closed lifecycle sets,
//! sealed retry safety evidence, Verus-verified transition laws, witnessed
//! command admission, and replay-derived execution views.
//!
//! It also holds the shared proven rule for safe single-line Unicode text
//! ([`is_safe_unicode_line`]).

#![forbid(unsafe_code)]

mod contributions;
mod domain;
mod job_rules;
mod path_text;
mod proofs;
mod protocol;
mod revisions;
mod safe_line;
mod sha256;
mod state;

pub use crate::domain::{
    ArtifactDigest, ArtifactDigestError, CapabilityId, CompositeEntryRejectionReason,
    ConsumedGuidanceCount, CoordinatorSteeringState, DigestAlgorithm, EpochMillis, ExpansionState,
    FailureKind, INITIAL_REVISION_ID, JobId, JobLifecycle, JobPhase, KernelToken,
    LateNotificationCount, MAX_JOB_ID, MAX_LATE_NOTIFICATIONS_PER_JOB,
    MAX_LATE_NOTIFICATIONS_PER_SESSION, MAX_PENDING_STEERING_GUIDANCE, MAX_RETRY_EVIDENCE_PER_JOB,
    MAX_STEERING_GUIDANCE_BYTES, PendingSteeringGuidance, ROOT_SCOPE_ID, RetryEvidenceCount,
    RetrySafetyEvidence, RetrySafetyKind, RetryWitnessId, RetryWitnessIdError, RevisionId,
    ScopeDrainState, ScopeInstanceId, ScopeOutputState, SessionId, SessionLateNotificationCount,
    SessionRunSalt, SessionRunSaltError, SessionStatus, SpliceAdmissibility, SpliceRejectionReason,
    SteeringGuidance, fnv1a_128, fnv1a_128_hex,
};
pub use crate::path_text::{PathText, PathTextError};
pub use crate::proofs::{
    DEFAULT_COMPOSITE_ENTRY_OUTCOME, ExpansionAction, KERNEL_MAX_CONTEXT_ITEMS, LifecycleAction,
    ScopeAction, ScopeRole, SessionAction, SteeringAction, TransitionOutcome,
    check_cancel_observed_deadline_expired, check_composite_entry_outcome, check_context_ownership,
    check_expansion_resolution, check_late_notification_allowed, check_phase_transition,
    check_retry_evidence_allowed, check_revision_strictly_increasing, check_same_session_tokens,
    check_scope_action, check_session_admission_allowed, check_session_late_notification_allowed,
    check_session_transition, check_splice_admissibility, check_steering_guidance_queue_allowed,
    check_steering_transition, checked_provenance_join_len, event_ids_match,
    should_advance_session_head,
};
pub use crate::protocol::{
    Command, CompositeEntryInput, CreatedJobSummary, Fact, JobRecord, KernelError, ReadyTransition,
    ScopeRollup, SessionRecord, UnmatchedDataToken,
};
pub use crate::safe_line::{is_safe_unicode_line, is_safe_unicode_line_bytes};
#[cfg(verus_keep_ghost)]
pub use crate::safe_line::{
    spec_bytes_safe_unicode_line, spec_chars_safe_unicode_line, spec_is_safe_unicode_scalar,
};
pub use crate::sha256::{sha256, sha256_hex};
pub use crate::state::{ExecutionState, ExecutionView};
