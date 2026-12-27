//! Pure read-only capacity `Scheduler` over [`symbiote_kernel::ExecutionView`].
//!
//! This Tier 1c crate defines bounded `Scheduler` domain types, Verus-verified
//! admission bounds and tie-breaking proofs, deterministic `Ranker` policies,
//! and four-state `SessionDisposition` diagnosis without mutating kernel state.

#![forbid(unsafe_code)]

mod domain;
mod plan;
mod policy;
mod proofs;

pub use crate::domain::{
    AdmissionCount, AvailableCapacity, BlockedCounts, BlockedCountsError, Capacity,
    CreatedJobCount, CreatedQueueState, DispositionKind, ReadyWorkState, TieBreakKey,
    UnmatchedTokenState,
};
pub use crate::plan::{
    DiagnosisDisposition, MAX_SELECTED_BATCH, SelectedBatch, SelectedBatchError,
    SessionDisposition, UnmatchedTokenBatch, UnmatchedTokenBatchError, plan_diagnosis,
    plan_session_submissions, plan_submissions, rank_created_jobs, verify_ranked_prefix,
};
pub use crate::policy::{
    CapabilityPriorityRanker, CausalFifoRanker, Ranker, SchedulerPolicy, SessionPriorityRanker,
};
pub use crate::proofs::{
    EligibleQueueCounts, PlannedDisposition, SelectedDisposition, classify_disposition,
    compare_tie_break, plan_disposition_action_with_eligible, remaining_capacity,
    selected_batch_limit, selected_count,
};
