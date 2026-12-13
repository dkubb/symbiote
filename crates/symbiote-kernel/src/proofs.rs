//! Verus-verified lifecycle transition laws and revision ordering proofs for `symbiote-kernel`.

use symbiote_context::MAX_CONTEXT_ITEMS;
use symbiote_petri::GuardTag;
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, SpecNeg, View, int};

use crate::domain::{
    ExpansionState, FailureKind, JobPhase, LateNotificationCount, RetryEvidenceCount, RevisionId,
    ScopeOutputState, SessionLateNotificationCount, SpliceAdmissibility,
};

const _: () = assert!(KERNEL_MAX_CONTEXT_ITEMS == MAX_CONTEXT_ITEMS);

/// Default outcome `GuardTag` (`1`) derived when entering a zero-port composite `Transition`.
pub const DEFAULT_COMPOSITE_ENTRY_OUTCOME: GuardTag = GuardTag::const_new::<1>();

#[cfg(not(all(feature = "verus", verus_keep_ghost)))]
/// Closed transition input for a materialized `Job` lifecycle check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LifecycleAction {
    /// Submit a `Created` `Job`.
    Submit,
    /// Mark a `Submitted` `Job` as `Running`.
    MarkRunning,
    /// Mark a `Submitted` or `Running` `Job` as `InDoubt`.
    MarkInDoubt,
    /// Reconcile an `InDoubt` `Job` back to `Running`.
    ReconcileRunning,
    /// Acknowledge an active cancellation signal on a `Running` `Job`.
    AcknowledgeCancel,
    /// Complete a `Running` `Job` with an output `Token`.
    Succeed,
    /// Terminate an open `Job` without emitting data tokens.
    Fail(FailureKind),
    /// Supersede an `InDoubt` `Job` after accepted retry safety evidence.
    Retry,
}

#[cfg(not(all(feature = "verus", verus_keep_ghost)))]
/// Verified output of one `Job` lifecycle transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TransitionOutcome {
    /// Next [`JobPhase`] after the transition fires.
    pub next_phase: JobPhase,
    /// `true` only when the transition authorizes emitting data tokens.
    pub emits_data_tokens: bool,
    /// Exact signed change to the active admission count (`-1`, `0`, or `+1`).
    pub admission_delta: i8,
}

#[cfg(not(all(feature = "verus", verus_keep_ghost)))]
/// Closed structural role of a `ScopeInstance` for scope validation checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScopeRole {
    /// Root `ScopeInstance` installed by `StartSession`.
    Root,
    /// Child `ScopeInstance` opened by `EnterComposite`.
    Child,
}

#[cfg(not(all(feature = "verus", verus_keep_ghost)))]
/// Closed kernel operation targeting a `ScopeInstance`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScopeAction {
    /// Materialize an atomic `Transition` into a `Created` `Job`.
    CreateJob,
    /// Enter a composite `Transition` to open a nested child `ScopeInstance`.
    EnterComposite,
    /// Reject entering a composite `Transition` without opening a child `ScopeInstance`.
    RejectCompositeEntry,
    /// Admit a pending dynamic `Splice` expansion into the scope's `WorkflowNet`.
    AdmitSplice,
    /// Reject an inadmissible pending dynamic `Splice` expansion in the scope.
    RejectSplice,
    /// Return a child `ScopeInstance`'s `exit` `Token` to its parent scope.
    ExitComposite,
}

#[cfg(not(all(feature = "verus", verus_keep_ghost)))]
/// Closed terminal resolution action targeting a pending dynamic `Splice` expansion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExpansionAction {
    /// Admit an admissible pending `Splice` under a strictly greater `RevisionId`.
    Admit,
    /// Reject an inadmissible pending `Splice` without mutating the `WorkflowNet`.
    Reject,
}

#[cfg(all(feature = "verus", verus_keep_ghost))]
#[allow(
    missing_docs,
    reason = "private Verus mirror module duplicates documented enums under verus_keep_ghost"
)]
mod verus_types {
    use crate::domain::{FailureKind, JobPhase};

    vstd::prelude::verus! {
        /// Closed structural role of a `ScopeInstance` for scope validation checks.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum ScopeRole {
            /// Root `ScopeInstance` installed by `StartSession`.
            Root,
            /// Child `ScopeInstance` opened by `EnterComposite`.
            Child,
        }

        /// Closed kernel operation targeting a `ScopeInstance`.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum ScopeAction {
            /// Materialize an atomic `Transition` into a `Created` `Job`.
            CreateJob,
            /// Enter a composite `Transition` to open a nested child `ScopeInstance`.
            EnterComposite,
            /// Reject entering a composite `Transition` without opening a child `ScopeInstance`.
            RejectCompositeEntry,
            /// Admit a pending dynamic `Splice` expansion into the scope's `WorkflowNet`.
            AdmitSplice,
            /// Reject an inadmissible pending dynamic `Splice` expansion in the scope.
            RejectSplice,
            /// Return a child `ScopeInstance`'s `exit` `Token` to its parent scope.
            ExitComposite,
        }

        /// Closed terminal resolution action targeting a pending dynamic `Splice` expansion.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum ExpansionAction {
            /// Admit an admissible pending `Splice` under a strictly greater `RevisionId`.
            Admit,
            /// Reject an inadmissible pending `Splice` without mutating the `WorkflowNet`.
            Reject,
        }

        /// Closed transition input for a materialized `Job` lifecycle check.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum LifecycleAction {
            /// Submit a `Created` `Job`.
            Submit,
            /// Mark a `Submitted` `Job` as `Running`.
            MarkRunning,
            /// Mark a `Submitted` or `Running` `Job` as `InDoubt`.
            MarkInDoubt,
            /// Reconcile an `InDoubt` `Job` back to `Running`.
            ReconcileRunning,
            /// Acknowledge an active cancellation signal on a `Running` `Job`.
            AcknowledgeCancel,
            /// Complete a `Running` `Job` with an output `Token`.
            Succeed,
            /// Terminate an open `Job` without emitting data tokens.
            Fail(FailureKind),
            /// Supersede an `InDoubt` `Job` after accepted retry safety evidence.
            Retry,
        }

        /// Verified output of one `Job` lifecycle transition.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub struct TransitionOutcome {
            /// Next [`JobPhase`] after the transition fires.
            pub next_phase: JobPhase,
            /// `true` only when the transition authorizes emitting data tokens.
            pub emits_data_tokens: bool,
            /// Exact signed change to the active admission count (`-1`, `0`, or `+1`).
            pub admission_delta: i8,
        }
    }
}

#[cfg(all(feature = "verus", verus_keep_ghost))]
pub use self::verus_types::{
    ExpansionAction, LifecycleAction, ScopeAction, ScopeRole, TransitionOutcome,
};

verin::verus! {

    /// Admission capacity weight (`1` for admitted phases, `0` otherwise).
    pub open spec fn spec_admitted_weight(phase: JobPhase) -> int {
        if phase.spec_is_admitted() {
            1
        } else {
            0
        }
    }

    /// Canonical specification of valid lowered `Job` lifecycle transitions.
    pub open spec fn spec_valid_transition(
        phase: JobPhase,
        cancel_requested: bool,
        has_retry_evidence: bool,
        action: LifecycleAction,
    ) -> Option<TransitionOutcome> {
        match (phase, action) {
            (JobPhase::Created, LifecycleAction::Submit) => Some(TransitionOutcome {
                next_phase: JobPhase::Submitted,
                emits_data_tokens: false,
                admission_delta: 1i8,
            }),
            (JobPhase::Submitted, LifecycleAction::MarkRunning)
            | (JobPhase::InDoubt, LifecycleAction::ReconcileRunning) => Some(TransitionOutcome {
                next_phase: JobPhase::Running,
                emits_data_tokens: false,
                admission_delta: 0i8,
            }),
            (JobPhase::Submitted | JobPhase::Running, LifecycleAction::MarkInDoubt) => {
                Some(TransitionOutcome {
                    next_phase: JobPhase::InDoubt,
                    emits_data_tokens: false,
                    admission_delta: 0i8,
                })
            }
            (JobPhase::Running, LifecycleAction::AcknowledgeCancel) if cancel_requested => {
                Some(TransitionOutcome {
                    next_phase: JobPhase::CancelObserved,
                    emits_data_tokens: false,
                    admission_delta: 0i8,
                })
            }
            (JobPhase::Running, LifecycleAction::Succeed) => Some(TransitionOutcome {
                next_phase: JobPhase::Succeeded,
                emits_data_tokens: true,
                admission_delta: -1i8,
            }),
            (JobPhase::CancelObserved, LifecycleAction::Fail(FailureKind::Cancelled)) => {
                Some(TransitionOutcome {
                    next_phase: JobPhase::Cancelled,
                    emits_data_tokens: false,
                    admission_delta: -1i8,
                })
            }
            (JobPhase::CancelObserved, LifecycleAction::Fail(FailureKind::TimedOut)) => {
                Some(TransitionOutcome {
                    next_phase: JobPhase::Failed,
                    emits_data_tokens: false,
                    admission_delta: -1i8,
                })
            }
            (JobPhase::Created, LifecycleAction::Fail(reason)) => Some(TransitionOutcome {
                next_phase: match reason {
                    FailureKind::Cancelled => JobPhase::Cancelled,
                    FailureKind::CapabilityError
                    | FailureKind::ValidationRejected
                    | FailureKind::TimedOut => JobPhase::Failed,
                },
                emits_data_tokens: false,
                admission_delta: 0i8,
            }),
            (
                JobPhase::Submitted | JobPhase::Running | JobPhase::InDoubt,
                LifecycleAction::Fail(reason),
            ) => Some(TransitionOutcome {
                next_phase: match reason {
                    FailureKind::Cancelled => JobPhase::Cancelled,
                    FailureKind::CapabilityError
                    | FailureKind::ValidationRejected
                    | FailureKind::TimedOut => JobPhase::Failed,
                },
                emits_data_tokens: false,
                admission_delta: -1i8,
            }),
            (JobPhase::InDoubt, LifecycleAction::Retry)
                if has_retry_evidence && !cancel_requested =>
            {
                Some(TransitionOutcome {
                    next_phase: JobPhase::Retried,
                    emits_data_tokens: false,
                    admission_delta: -1i8,
                })
            }
            _ => None,
        }
    }

    /// Check one lowered `Job` lifecycle transition and return its verified outcome.
    #[must_use]
    pub const fn check_phase_transition(
        phase: JobPhase,
        cancel_requested: bool,
        has_retry_evidence: bool,
        action: LifecycleAction,
    ) -> (out: Option<TransitionOutcome>)
        ensures
            out == spec_valid_transition(phase, cancel_requested, has_retry_evidence, action),
            out matches Some(res) ==> (res.emits_data_tokens ==> action == LifecycleAction::Succeed),
            (phase == JobPhase::CancelObserved && action == LifecycleAction::Succeed) ==> out is None,
            (phase == JobPhase::CancelObserved && action == LifecycleAction::MarkInDoubt) ==> out is None,
            (action == LifecycleAction::Retry && !has_retry_evidence) ==> out is None,
            (action == LifecycleAction::Retry && cancel_requested) ==> out is None,
            out matches Some(res) ==> (
                res.next_phase == JobPhase::Running
                    ==> (phase == JobPhase::Submitted || phase == JobPhase::InDoubt)
            ),
            out matches Some(res) ==> (
                spec_admitted_weight(res.next_phase) - spec_admitted_weight(phase)
                    == res.admission_delta as int
            ),
    {
        match (phase, action) {
            (JobPhase::Created, LifecycleAction::Submit) => Some(TransitionOutcome {
                next_phase: JobPhase::Submitted,
                emits_data_tokens: false,
                admission_delta: 1i8,
            }),
            (JobPhase::Submitted, LifecycleAction::MarkRunning)
            | (JobPhase::InDoubt, LifecycleAction::ReconcileRunning) => Some(TransitionOutcome {
                next_phase: JobPhase::Running,
                emits_data_tokens: false,
                admission_delta: 0i8,
            }),
            (JobPhase::Submitted | JobPhase::Running, LifecycleAction::MarkInDoubt) => {
                Some(TransitionOutcome {
                    next_phase: JobPhase::InDoubt,
                    emits_data_tokens: false,
                    admission_delta: 0i8,
                })
            }
            (JobPhase::Running, LifecycleAction::AcknowledgeCancel) if cancel_requested => {
                Some(TransitionOutcome {
                    next_phase: JobPhase::CancelObserved,
                    emits_data_tokens: false,
                    admission_delta: 0i8,
                })
            }
            (JobPhase::Running, LifecycleAction::Succeed) => Some(TransitionOutcome {
                next_phase: JobPhase::Succeeded,
                emits_data_tokens: true,
                admission_delta: -1i8,
            }),
            (JobPhase::CancelObserved, LifecycleAction::Fail(FailureKind::Cancelled)) => {
                Some(TransitionOutcome {
                    next_phase: JobPhase::Cancelled,
                    emits_data_tokens: false,
                    admission_delta: -1i8,
                })
            }
            (JobPhase::CancelObserved, LifecycleAction::Fail(FailureKind::TimedOut)) => {
                Some(TransitionOutcome {
                    next_phase: JobPhase::Failed,
                    emits_data_tokens: false,
                    admission_delta: -1i8,
                })
            }
            (JobPhase::Created, LifecycleAction::Fail(reason)) => Some(TransitionOutcome {
                next_phase: match reason {
                    FailureKind::Cancelled => JobPhase::Cancelled,
                    FailureKind::CapabilityError
                    | FailureKind::ValidationRejected
                    | FailureKind::TimedOut => JobPhase::Failed,
                },
                emits_data_tokens: false,
                admission_delta: 0i8,
            }),
            (
                JobPhase::Submitted | JobPhase::Running | JobPhase::InDoubt,
                LifecycleAction::Fail(reason),
            ) => Some(TransitionOutcome {
                next_phase: match reason {
                    FailureKind::Cancelled => JobPhase::Cancelled,
                    FailureKind::CapabilityError
                    | FailureKind::ValidationRejected
                    | FailureKind::TimedOut => JobPhase::Failed,
                },
                emits_data_tokens: false,
                admission_delta: -1i8,
            }),
            (JobPhase::InDoubt, LifecycleAction::Retry)
                if has_retry_evidence && !cancel_requested =>
            {
                Some(TransitionOutcome {
                    next_phase: JobPhase::Retried,
                    emits_data_tokens: false,
                    admission_delta: -1i8,
                })
            }
            _ => None,
        }
    }

    /// Check that `proposed` is strictly greater than `current`.
    #[inline]
    #[must_use]
    pub const fn check_revision_strictly_increasing(
        current: RevisionId,
        proposed: RevisionId,
    ) -> (out: bool)
        ensures
            out <==> proposed@ > current@,
    {
        proposed.as_u64() > current.as_u64()
    }

    /// Prove that only `LifecycleAction::Succeed` authorizes emitting data tokens.
    pub proof fn only_succeed_emits_data_tokens(
        phase: JobPhase,
        cancel_requested: bool,
        has_retry_evidence: bool,
        action: LifecycleAction,
    )
        ensures
            spec_valid_transition(phase, cancel_requested, has_retry_evidence, action)
                matches Some(res) ==> (
                    res.emits_data_tokens
                        ==> (action == LifecycleAction::Succeed
                            && res.next_phase == JobPhase::Succeeded)
                ),
    {
    }

    /// Prove that `JobPhase::CancelObserved` forbids `LifecycleAction::Succeed`.
    pub proof fn observed_cancel_forbids_success(
        cancel_requested: bool,
        has_retry_evidence: bool,
    )
        ensures
            spec_valid_transition(
                JobPhase::CancelObserved,
                cancel_requested,
                has_retry_evidence,
                LifecycleAction::Succeed,
            ) is None,
    {
    }

    /// Prove that `JobPhase::CancelObserved` forbids `LifecycleAction::MarkInDoubt`
    /// so observed cancellation cannot re-enter `Running` through `InDoubt`.
    pub proof fn observed_cancel_forbids_in_doubt(
        cancel_requested: bool,
        has_retry_evidence: bool,
    )
        ensures
            spec_valid_transition(
                JobPhase::CancelObserved,
                cancel_requested,
                has_retry_evidence,
                LifecycleAction::MarkInDoubt,
            ) is None,
    {
    }

    /// Prove that `LifecycleAction::Retry` requires accepted retry safety evidence.
    pub proof fn retry_requires_accepted_evidence(
        phase: JobPhase,
        cancel_requested: bool,
    )
        ensures
            spec_valid_transition(phase, cancel_requested, false, LifecycleAction::Retry) is None,
    {
    }

    /// Prove that an active `CancelRequested` signal forbids `LifecycleAction::Retry`
    /// so no replacement `Job` can descend from a cancelled `Job` lineage.
    pub proof fn cancel_requested_forbids_retry(
        phase: JobPhase,
        has_retry_evidence: bool,
    )
        ensures
            spec_valid_transition(phase, true, has_retry_evidence, LifecycleAction::Retry) is None,
    {
    }

    /// Specification predicate: `true` when `phase` is a terminal non-success phase
    /// eligible to audit late worker notifications (`Retried`, `Failed`, or `Cancelled`).
    pub open spec fn spec_accepts_late_notification_phase(phase: JobPhase) -> bool {
        matches!(phase, JobPhase::Retried | JobPhase::Failed | JobPhase::Cancelled)
    }

    /// Canonical specification of bounded per-job late notification admission.
    pub open spec fn spec_valid_late_notification(
        phase: JobPhase,
        recorded_count: LateNotificationCount,
    ) -> bool {
        spec_accepts_late_notification_phase(phase) && recorded_count.spec_can_record()
    }

    /// Check whether a `Job` in `phase` with `recorded_count` late notifications may
    /// record one more durable late notification, returning the incremented count when valid.
    #[inline]
    #[must_use]
    pub fn check_late_notification_allowed(
        phase: JobPhase,
        recorded_count: LateNotificationCount,
    ) -> (out: Option<LateNotificationCount>)
        ensures
            spec_valid_late_notification(phase, recorded_count) <==> out is Some,
            out matches Some(next) ==> (
                spec_accepts_late_notification_phase(phase)
                    && next@ == recorded_count@ + 1
                    && next@ <= 64
            ),
            !spec_accepts_late_notification_phase(phase) ==> out is None,
            !recorded_count.spec_can_record() ==> out is None,
    {
        if matches!(phase, JobPhase::Retried | JobPhase::Failed | JobPhase::Cancelled) {
            recorded_count.increment()
        } else {
            None
        }
    }

    /// Prove that non-terminal and `Succeeded` phases forbid recording late notifications.
    pub proof fn late_notification_requires_terminal_non_success(
        phase: JobPhase,
        recorded_count: LateNotificationCount,
    )
        requires
            !spec_accepts_late_notification_phase(phase),
        ensures
            !spec_valid_late_notification(phase, recorded_count),
    {
    }

    /// Prove that reaching `LateNotificationCount::MAX` (`64`) forbids additional late notifications.
    pub proof fn late_notification_respects_per_job_bound(
        phase: JobPhase,
        recorded_count: LateNotificationCount,
    )
        requires
            !recorded_count.spec_can_record(),
        ensures
            !spec_valid_late_notification(phase, recorded_count),
    {
    }

    /// Canonical specification of bounded per-job and session-wide late notification admission.
    pub open spec fn spec_valid_session_late_notification(
        phase: JobPhase,
        job_count: LateNotificationCount,
        session_count: SessionLateNotificationCount,
    ) -> bool {
        spec_valid_late_notification(phase, job_count) && session_count.spec_can_record()
    }

    /// Check whether a `Job` in `phase` with `job_count` per-job and `session_count`
    /// session-wide late notifications may record one more durable late notification.
    #[inline]
    #[must_use]
    pub fn check_session_late_notification_allowed(
        phase: JobPhase,
        job_count: LateNotificationCount,
        session_count: SessionLateNotificationCount,
    ) -> (out: Option<(LateNotificationCount, SessionLateNotificationCount)>)
        ensures
            spec_valid_session_late_notification(phase, job_count, session_count) <==> out is Some,
            out matches Some((next_job, next_session)) ==> (
                spec_accepts_late_notification_phase(phase)
                    && next_job@ == job_count@ + 1
                    && next_job@ <= 64
                    && next_session@ == session_count@ + 1
                    && next_session@ <= 512
            ),
            !spec_accepts_late_notification_phase(phase) ==> out is None,
            !job_count.spec_can_record() ==> out is None,
            !session_count.spec_can_record() ==> out is None,
    {
        match (check_late_notification_allowed(phase, job_count), session_count.increment()) {
            (Some(next_job), Some(next_session)) => Some((next_job, next_session)),
            _ => None,
        }
    }

    /// Prove that reaching `SessionLateNotificationCount::MAX` (`512`) forbids additional
    /// late notifications across the entire session regardless of per-job count.
    pub proof fn late_notification_respects_session_bound(
        phase: JobPhase,
        job_count: LateNotificationCount,
        session_count: SessionLateNotificationCount,
    )
        requires
            !session_count.spec_can_record(),
        ensures
            !spec_valid_session_late_notification(phase, job_count, session_count),
    {
    }

    /// Canonical specification of bounded per-job retry-safety evidence admission.
    pub open spec fn spec_valid_retry_evidence(
        phase: JobPhase,
        cancel_requested: bool,
        recorded_count: RetryEvidenceCount,
    ) -> bool {
        matches!(phase, JobPhase::InDoubt) && !cancel_requested && recorded_count.spec_can_record()
    }

    /// Check whether a `Job` in `phase` with `cancel_requested` and `recorded_count`
    /// evidence records may record one more durable `RetryEvidenceRecorded` fact,
    /// returning the incremented count when valid.
    #[inline]
    #[must_use]
    pub fn check_retry_evidence_allowed(
        phase: JobPhase,
        cancel_requested: bool,
        recorded_count: RetryEvidenceCount,
    ) -> (out: Option<RetryEvidenceCount>)
        ensures
            spec_valid_retry_evidence(phase, cancel_requested, recorded_count) <==> out is Some,
            out matches Some(next) ==> (
                matches!(phase, JobPhase::InDoubt)
                    && !cancel_requested
                    && next@ == recorded_count@ + 1
                    && next@ <= 16
            ),
            !matches!(phase, JobPhase::InDoubt) ==> out is None,
            cancel_requested ==> out is None,
            !recorded_count.spec_can_record() ==> out is None,
    {
        if matches!(phase, JobPhase::InDoubt) && !cancel_requested {
            recorded_count.increment()
        } else {
            None
        }
    }

    /// Prove that non-`InDoubt` phases forbid recording retry-safety evidence.
    pub proof fn retry_evidence_requires_in_doubt(
        phase: JobPhase,
        cancel_requested: bool,
        recorded_count: RetryEvidenceCount,
    )
        requires
            !matches!(phase, JobPhase::InDoubt),
        ensures
            !spec_valid_retry_evidence(phase, cancel_requested, recorded_count),
    {
    }

    /// Prove that an active `CancelRequested` signal forbids recording retry-safety evidence.
    pub proof fn retry_evidence_forbids_cancel_requested(
        phase: JobPhase,
        recorded_count: RetryEvidenceCount,
    )
        ensures
            !spec_valid_retry_evidence(phase, true, recorded_count),
    {
    }

    /// Prove that reaching `RetryEvidenceCount::MAX` (`16`) forbids additional evidence records.
    pub proof fn retry_evidence_respects_per_job_bound(
        phase: JobPhase,
        cancel_requested: bool,
        recorded_count: RetryEvidenceCount,
    )
        requires
            !recorded_count.spec_can_record(),
        ensures
            !spec_valid_retry_evidence(phase, cancel_requested, recorded_count),
    {
    }

    /// Prove that reaching `JobPhase::Running` requires `Submitted` or `InDoubt`.
    pub proof fn running_requires_submitted_or_in_doubt(
        phase: JobPhase,
        cancel_requested: bool,
        has_retry_evidence: bool,
        action: LifecycleAction,
    )
        ensures
            spec_valid_transition(phase, cancel_requested, has_retry_evidence, action)
                matches Some(res) ==> (
                    res.next_phase == JobPhase::Running
                        ==> (phase == JobPhase::Submitted || phase == JobPhase::InDoubt)
                ),
    {
    }

    /// Prove that every valid transition preserves exact admission count delta.
    pub proof fn admission_delta_exact(
        phase: JobPhase,
        cancel_requested: bool,
        has_retry_evidence: bool,
        action: LifecycleAction,
    )
        ensures
            spec_valid_transition(phase, cancel_requested, has_retry_evidence, action)
                matches Some(res)
                ==> spec_admitted_weight(res.next_phase) - spec_admitted_weight(phase)
                    == res.admission_delta as int,
    {
    }

    /// Canonical specification of valid `ScopeInstance` operations by role and output-return state.
    ///
    /// `ExitComposite` requires `ScopeRole::Child` and is valid in both
    /// `ScopeOutputState::Pending` and `ScopeOutputState::Returned`, advancing
    /// monotonically to `ScopeOutputState::Returned` so multi-token child `exit`
    /// places forward every `Token` isomorphically to root and `Splice`. All
    /// remaining operations (`CreateJob`, `EnterComposite`, `RejectCompositeEntry`,
    /// `AdmitSplice`, `RejectSplice`) preserve the current `ScopeOutputState` so
    /// nested `Terminal` side-branches and concurrent sibling branches execute
    /// identically to the root `WorkflowNet`.
    pub open spec fn spec_valid_scope_action(
        output_state: ScopeOutputState,
        role: ScopeRole,
        action: ScopeAction,
    ) -> Option<ScopeOutputState> {
        match action {
            ScopeAction::CreateJob
            | ScopeAction::EnterComposite
            | ScopeAction::RejectCompositeEntry
            | ScopeAction::AdmitSplice
            | ScopeAction::RejectSplice => Some(output_state),
            ScopeAction::ExitComposite => match role {
                ScopeRole::Child => Some(ScopeOutputState::Returned),
                ScopeRole::Root => None,
            },
        }
    }

    /// Check one `ScopeInstance` operation and return the next [`ScopeOutputState`] if valid.
    #[inline]
    #[must_use]
    pub const fn check_scope_action(
        output_state: ScopeOutputState,
        role: ScopeRole,
        action: ScopeAction,
    ) -> (out: Option<ScopeOutputState>)
        ensures
            out == spec_valid_scope_action(output_state, role, action),
            (action == ScopeAction::ExitComposite && role == ScopeRole::Root) ==> out is None,
            (action == ScopeAction::ExitComposite && role == ScopeRole::Child)
                ==> out == Some(ScopeOutputState::Returned),
            (action != ScopeAction::ExitComposite) ==> out == Some(output_state),
    {
        match action {
            ScopeAction::CreateJob
            | ScopeAction::EnterComposite
            | ScopeAction::RejectCompositeEntry
            | ScopeAction::AdmitSplice
            | ScopeAction::RejectSplice => Some(output_state),
            ScopeAction::ExitComposite => match role {
                ScopeRole::Child => Some(ScopeOutputState::Returned),
                ScopeRole::Root => None,
            },
        }
    }

    /// Prove that `ExitComposite` on a child `ScopeInstance` is valid in both
    /// `Pending` and `Returned` states and transitions monotonically to `Returned`.
    pub proof fn child_exit_monotone_returned(output_state: ScopeOutputState)
        ensures
            spec_valid_scope_action(
                output_state,
                ScopeRole::Child,
                ScopeAction::ExitComposite,
            ) == Some(ScopeOutputState::Returned),
    {
    }

    /// Prove that `ExitComposite` is always forbidden on the root `ScopeInstance`.
    pub proof fn root_scope_forbids_exit_composite(output_state: ScopeOutputState)
        ensures
            spec_valid_scope_action(output_state, ScopeRole::Root, ScopeAction::ExitComposite)
                is None,
    {
    }

    /// Prove that returning composite output never blocks remaining transitions or splices.
    pub proof fn returned_output_preserves_remaining_work(
        output_state: ScopeOutputState,
        role: ScopeRole,
        action: ScopeAction,
    )
        requires
            action != ScopeAction::ExitComposite,
        ensures
            spec_valid_scope_action(output_state, role, action) == Some(output_state),
    {
    }

    /// Prove that `RejectCompositeEntry` remains valid in both `Pending` and `Returned` scopes.
    pub proof fn reject_composite_entry_preserves_output_state(
        output_state: ScopeOutputState,
        role: ScopeRole,
    )
        ensures
            spec_valid_scope_action(output_state, role, ScopeAction::RejectCompositeEntry)
                == Some(output_state),
    {
    }

    /// Prove that strictly increasing revisions are irreflexive and transitive.
    pub proof fn revision_strictly_increasing(
        first: RevisionId,
        second: RevisionId,
        third: RevisionId,
    )
        requires
            second@ > first@,
            third@ > second@,
        ensures
            third@ > first@,
            first@ != second@,
            second@ != third@,
            first@ != third@,
    {
    }

    /// Compute effective [`SpliceAdmissibility`] from structural splice validity
    /// and the highest assigned `RevisionId`.
    #[inline]
    #[must_use]
    pub const fn check_splice_admissibility(
        structural_admissibility: SpliceAdmissibility,
        highest_revision: RevisionId,
    ) -> (out: SpliceAdmissibility)
        ensures
            out.spec_is_admissible()
                <==> (structural_admissibility.spec_is_admissible()
                    && highest_revision.spec_has_next()),
    {
        if structural_admissibility.is_admissible() && highest_revision.has_next() {
            SpliceAdmissibility::Admissible
        } else {
            SpliceAdmissibility::Inadmissible
        }
    }

    /// Canonical specification of valid pending `Splice` expansion resolution transitions.
    ///
    /// Every `ExpansionState::Pending` proposal resolves into exactly one terminal state:
    /// `ExpansionState::Admitted` when structurally admissible and a strictly greater
    /// `RevisionId` exists below `RevisionId::MAX`, or `ExpansionState::Rejected` when
    /// structurally inadmissible or revision space is exhausted. Once resolved, no further
    /// resolution action succeeds.
    pub open spec fn spec_valid_expansion_resolution(
        state: ExpansionState,
        structural_admissibility: SpliceAdmissibility,
        highest_revision: RevisionId,
        action: ExpansionAction,
    ) -> Option<ExpansionState> {
        let effectively_admissible =
            structural_admissibility.spec_is_admissible() && highest_revision.spec_has_next();
        match (state, effectively_admissible, action) {
            (ExpansionState::Pending, true, ExpansionAction::Admit) => {
                Some(ExpansionState::Admitted)
            }
            (ExpansionState::Pending, false, ExpansionAction::Reject) => {
                Some(ExpansionState::Rejected)
            }
            _ => None,
        }
    }

    /// Check one pending `Splice` expansion resolution action and return its terminal [`ExpansionState`].
    #[inline]
    #[must_use]
    pub const fn check_expansion_resolution(
        state: ExpansionState,
        structural_admissibility: SpliceAdmissibility,
        highest_revision: RevisionId,
        action: ExpansionAction,
    ) -> (out: Option<ExpansionState>)
        ensures
            out == spec_valid_expansion_resolution(
                state,
                structural_admissibility,
                highest_revision,
                action,
            ),
            state.spec_is_resolved() ==> out is None,
            (action == ExpansionAction::Admit
                && (!structural_admissibility.spec_is_admissible()
                    || !highest_revision.spec_has_next()))
                ==> out is None,
            (action == ExpansionAction::Reject
                && structural_admissibility.spec_is_admissible()
                && highest_revision.spec_has_next())
                ==> out is None,
            out matches Some(next) ==> (state == ExpansionState::Pending && next.spec_is_resolved()),
    {
        match (
            state,
            check_splice_admissibility(structural_admissibility, highest_revision),
            action,
        ) {
            (
                ExpansionState::Pending,
                SpliceAdmissibility::Admissible,
                ExpansionAction::Admit,
            ) => Some(ExpansionState::Admitted),
            (
                ExpansionState::Pending,
                SpliceAdmissibility::Inadmissible,
                ExpansionAction::Reject,
            ) => Some(ExpansionState::Rejected),
            _ => None,
        }
    }

    /// Prove that every resolved expansion rejects all subsequent resolution attempts.
    pub proof fn expansion_resolves_at_most_once(
        state: ExpansionState,
        structural_admissibility: SpliceAdmissibility,
        highest_revision: RevisionId,
        action: ExpansionAction,
    )
        requires
            state.spec_is_resolved(),
        ensures
            spec_valid_expansion_resolution(
                state,
                structural_admissibility,
                highest_revision,
                action,
            ) is None,
    {
    }

    /// Prove that every pending expansion has a unique valid terminal action for any
    /// structural admissibility and `highest_revision`, and admission implies a strictly
    /// greater `RevisionId` exists.
    pub proof fn pending_expansion_has_unique_valid_action(
        structural_admissibility: SpliceAdmissibility,
        highest_revision: RevisionId,
    )
        ensures
            (spec_valid_expansion_resolution(
                ExpansionState::Pending,
                structural_admissibility,
                highest_revision,
                ExpansionAction::Admit,
            ) == Some(ExpansionState::Admitted)
                && highest_revision.spec_has_next()
                && spec_valid_expansion_resolution(
                    ExpansionState::Pending,
                    structural_admissibility,
                    highest_revision,
                    ExpansionAction::Reject,
                ) is None)
                || (spec_valid_expansion_resolution(
                    ExpansionState::Pending,
                    structural_admissibility,
                    highest_revision,
                    ExpansionAction::Reject,
                ) == Some(ExpansionState::Rejected)
                    && spec_valid_expansion_resolution(
                        ExpansionState::Pending,
                        structural_admissibility,
                        highest_revision,
                        ExpansionAction::Admit,
                    ) is None),
    {
    }

    /// Prove that exhausting `RevisionId::MAX` precludes any strictly greater revision
    /// and uniquely selects `ExpansionAction::Reject` for every pending expansion.
    pub proof fn revision_exhaustion_uniquely_rejects_pending_expansion(
        structural_admissibility: SpliceAdmissibility,
        highest_revision: RevisionId,
        proposed: RevisionId,
    )
        requires
            !highest_revision.spec_has_next(),
            proposed@ <= 9_223_372_036_854_775_807,
        ensures
            !(proposed@ > highest_revision@),
            spec_valid_expansion_resolution(
                ExpansionState::Pending,
                structural_admissibility,
                highest_revision,
                ExpansionAction::Admit,
            ) is None,
            spec_valid_expansion_resolution(
                ExpansionState::Pending,
                structural_admissibility,
                highest_revision,
                ExpansionAction::Reject,
            ) == Some(ExpansionState::Rejected),
    {
    }

    /// Prove that every valid expansion resolution moves strictly from `Pending` to a resolved state.
    pub proof fn expansion_resolution_always_terminates(
        state: ExpansionState,
        structural_admissibility: SpliceAdmissibility,
        highest_revision: RevisionId,
        action: ExpansionAction,
    )
        ensures
            spec_valid_expansion_resolution(
                state,
                structural_admissibility,
                highest_revision,
                action,
            ) matches Some(next)
                ==> (state == ExpansionState::Pending && next.spec_is_resolved()),
    {
    }

    /// Canonical specification of authoritative composite entry `GuardTag` derivation
    /// from consumed parent `Token` tags in declared input-port order.
    ///
    /// When at least one parent `Token` is consumed, the derived entry outcome equals
    /// the first consumed `Token`'s `GuardTag`. When zero `Token`s are consumed, the
    /// derived entry outcome equals `default_outcome`.
    pub open spec fn spec_composite_entry_outcome(
        consumed_tags: Seq<GuardTag>,
        default_outcome: GuardTag,
    ) -> GuardTag {
        if consumed_tags.len() > 0 {
            consumed_tags[0]
        } else {
            default_outcome
        }
    }

    /// Canonical specification of composite entry `GuardTag` derivation from an
    /// optional first consumed parent `Token` tag.
    pub open spec fn spec_composite_entry_outcome_from_first(
        first_consumed_tag: Option<GuardTag>,
        default_outcome: GuardTag,
    ) -> GuardTag {
        match first_consumed_tag {
            Some(tag) => tag,
            None => default_outcome,
        }
    }

    /// Derive the authoritative composite entry `GuardTag` from the optional first
    /// consumed parent `Token` tag and `default_outcome`.
    #[inline]
    #[must_use]
    pub const fn check_composite_entry_outcome(
        first_consumed_tag: Option<GuardTag>,
        default_outcome: GuardTag,
    ) -> (out: GuardTag)
        ensures
            out == spec_composite_entry_outcome_from_first(first_consumed_tag, default_outcome),
            first_consumed_tag matches Some(tag) ==> out == tag,
            first_consumed_tag is None ==> out == default_outcome,
    {
        match first_consumed_tag {
            Some(tag) => tag,
            None => default_outcome,
        }
    }

    /// Prove that deriving from `first_consumed_tag` agrees with the full port-order
    /// `Seq<GuardTag>` specification for every consumed tag sequence.
    pub proof fn composite_entry_outcome_first_tag_consistency(
        consumed_tags: Seq<GuardTag>,
        default_outcome: GuardTag,
    )
        ensures
            spec_composite_entry_outcome_from_first(
                if consumed_tags.len() > 0 {
                    Some(consumed_tags[0])
                } else {
                    None
                },
                default_outcome,
            ) == spec_composite_entry_outcome(consumed_tags, default_outcome),
    {
    }

    /// Prove that non-empty composite inputs always derive the first consumed `GuardTag`
    /// and ignore trailing input ports.
    pub proof fn composite_entry_outcome_uses_first_and_ignores_trailing(
        left: Seq<GuardTag>,
        right: Seq<GuardTag>,
        default_outcome: GuardTag,
    )
        requires
            left.len() > 0,
            right.len() > 0,
            left[0] == right[0],
        ensures
            spec_composite_entry_outcome(left, default_outcome) == left[0],
            spec_composite_entry_outcome(left, default_outcome)
                == spec_composite_entry_outcome(right, default_outcome),
    {
    }

    /// Prove that zero-port composite entry always derives `default_outcome`.
    pub proof fn composite_entry_outcome_uses_default_when_empty(default_outcome: GuardTag)
        ensures
            spec_composite_entry_outcome(Seq::empty(), default_outcome) == default_outcome,
    {
    }

    /// Prove that any claimed outcome differing from the authoritative derived outcome
    /// contradicts both the non-empty first-port rule and the empty default rule.
    pub proof fn composite_entry_outcome_rejects_forgery(
        consumed_tags: Seq<GuardTag>,
        default_outcome: GuardTag,
        claimed_outcome: GuardTag,
    )
        requires
            claimed_outcome != spec_composite_entry_outcome(consumed_tags, default_outcome),
        ensures
            consumed_tags.len() > 0 ==> claimed_outcome != consumed_tags[0],
            consumed_tags.len() == 0 ==> claimed_outcome != default_outcome,
    {
    }

    /// Local mirror of `symbiote_context::MAX_CONTEXT_ITEMS` verified at compile time.
    pub const KERNEL_MAX_CONTEXT_ITEMS: usize = 256;

    /// Mathematical sum of the first `count` delta lengths in `lens`.
    pub open spec fn spec_sum_upto(lens: Seq<usize>, count: int) -> int
        decreases count,
    {
        if count <= 0 || lens.len() == 0 {
            0
        } else {
            spec_sum_upto(lens, count - 1) + lens[count - 1] as int
        }
    }

    /// Mathematical sum of all delta lengths in `lens`.
    pub open spec fn spec_sum(lens: Seq<usize>) -> int {
        spec_sum_upto(lens, lens.len() as int)
    }

    /// Prove that partial sums of non-negative `usize` lengths are monotonically non-decreasing.
    proof fn lemma_sum_upto_mono(lens: Seq<usize>, lo: int, hi: int)
        requires
            0 <= lo && lo <= hi && hi <= lens.len(),
        ensures
            spec_sum_upto(lens, lo) <= spec_sum_upto(lens, hi),
        decreases hi - lo,
    {
        if lo < hi {
            lemma_sum_upto_mono(lens, lo, hi - 1);
            assert(lens[hi - 1] as int >= 0);
        }
    }

    /// Compute the exact bounded sum of provenance-deduplicated ancestor delta
    /// lengths, returning `None` when the mathematical total exceeds
    /// [`KERNEL_MAX_CONTEXT_ITEMS`] (`256`).
    #[must_use]
    pub fn checked_provenance_join_len(delta_lens: &[usize]) -> (out: Option<usize>)
        ensures
            out matches Some(total) ==> (
                total as int == spec_sum(delta_lens@)
                && total <= KERNEL_MAX_CONTEXT_ITEMS
            ),
            out is None ==> spec_sum(delta_lens@) > KERNEL_MAX_CONTEXT_ITEMS,
    {
        let mut total: usize = 0;
        let mut idx: usize = 0;
        while idx < delta_lens.len()
            invariant
                idx <= delta_lens@.len(),
                total <= KERNEL_MAX_CONTEXT_ITEMS,
                total as int == spec_sum_upto(delta_lens@, idx as int),
            decreases delta_lens@.len() - idx,
        {
            let delta = delta_lens[idx];
            if delta > KERNEL_MAX_CONTEXT_ITEMS - total {
                proof {
                    assert(spec_sum_upto(delta_lens@, (idx + 1) as int) == total as int + delta as int);
                    lemma_sum_upto_mono(delta_lens@, (idx + 1) as int, delta_lens@.len() as int);
                }
                return None;
            }
            total += delta;
            idx += 1;
        }
        Some(total)
    }
}

#[cfg(test)]
mod tests {
    use symbiote_petri::GuardTag;

    use super::{
        DEFAULT_COMPOSITE_ENTRY_OUTCOME, ExpansionAction, KERNEL_MAX_CONTEXT_ITEMS,
        LifecycleAction, ScopeAction, ScopeRole, TransitionOutcome, check_composite_entry_outcome,
        check_expansion_resolution, check_phase_transition, check_revision_strictly_increasing,
        check_scope_action, check_splice_admissibility, checked_provenance_join_len,
    };
    use crate::domain::{
        ExpansionState, FailureKind, JobPhase, RevisionId, ScopeOutputState, SpliceAdmissibility,
    };

    #[test]
    fn check_phase_transition_enforces_all_lifecycle_laws() {
        assert_eq!(
            check_phase_transition(JobPhase::Created, false, false, LifecycleAction::Submit),
            Some(TransitionOutcome {
                next_phase: JobPhase::Submitted,
                emits_data_tokens: false,
                admission_delta: 1,
            })
        );
        assert_eq!(
            check_phase_transition(JobPhase::Submitted, false, false, LifecycleAction::MarkRunning),
            Some(TransitionOutcome {
                next_phase: JobPhase::Running,
                emits_data_tokens: false,
                admission_delta: 0,
            })
        );
        assert_eq!(
            check_phase_transition(JobPhase::Submitted, false, false, LifecycleAction::MarkInDoubt),
            Some(TransitionOutcome {
                next_phase: JobPhase::InDoubt,
                emits_data_tokens: false,
                admission_delta: 0,
            })
        );
        assert_eq!(
            check_phase_transition(
                JobPhase::InDoubt,
                false,
                false,
                LifecycleAction::ReconcileRunning
            ),
            Some(TransitionOutcome {
                next_phase: JobPhase::Running,
                emits_data_tokens: false,
                admission_delta: 0,
            })
        );
        assert_eq!(
            check_phase_transition(
                JobPhase::Running,
                false,
                false,
                LifecycleAction::AcknowledgeCancel
            ),
            None
        );
        assert_eq!(
            check_phase_transition(
                JobPhase::Running,
                true,
                false,
                LifecycleAction::AcknowledgeCancel
            ),
            Some(TransitionOutcome {
                next_phase: JobPhase::CancelObserved,
                emits_data_tokens: false,
                admission_delta: 0,
            })
        );
        assert_eq!(
            check_phase_transition(JobPhase::Running, true, false, LifecycleAction::Succeed),
            Some(TransitionOutcome {
                next_phase: JobPhase::Succeeded,
                emits_data_tokens: true,
                admission_delta: -1,
            })
        );
        assert_eq!(
            check_phase_transition(JobPhase::CancelObserved, true, false, LifecycleAction::Succeed),
            None
        );
        assert_eq!(
            check_phase_transition(JobPhase::InDoubt, false, false, LifecycleAction::Succeed),
            None
        );
        assert_eq!(
            check_phase_transition(JobPhase::InDoubt, false, false, LifecycleAction::Retry),
            None
        );
        assert_eq!(
            check_phase_transition(JobPhase::InDoubt, false, true, LifecycleAction::Retry),
            Some(TransitionOutcome {
                next_phase: JobPhase::Retried,
                emits_data_tokens: false,
                admission_delta: -1,
            })
        );
    }

    #[test]
    fn check_phase_transition_allows_running_mark_in_doubt_and_forbids_cancel_observed() {
        assert_eq!(
            check_phase_transition(JobPhase::Running, false, false, LifecycleAction::MarkInDoubt),
            Some(TransitionOutcome {
                next_phase: JobPhase::InDoubt,
                emits_data_tokens: false,
                admission_delta: 0,
            })
        );
        assert_eq!(
            check_phase_transition(JobPhase::Running, true, false, LifecycleAction::MarkInDoubt),
            Some(TransitionOutcome {
                next_phase: JobPhase::InDoubt,
                emits_data_tokens: false,
                admission_delta: 0,
            })
        );
        assert_eq!(
            check_phase_transition(
                JobPhase::CancelObserved,
                true,
                false,
                LifecycleAction::MarkInDoubt
            ),
            None
        );
        assert_eq!(
            check_phase_transition(JobPhase::InDoubt, true, true, LifecycleAction::Retry),
            None
        );
        assert_eq!(
            check_phase_transition(JobPhase::InDoubt, false, true, LifecycleAction::Retry),
            Some(TransitionOutcome {
                next_phase: JobPhase::Retried,
                emits_data_tokens: false,
                admission_delta: -1,
            })
        );
    }

    #[test]
    fn check_phase_transition_handles_cancel_observed_failure_reasons() {
        assert_eq!(
            check_phase_transition(
                JobPhase::CancelObserved,
                true,
                false,
                LifecycleAction::Fail(FailureKind::Cancelled)
            ),
            Some(TransitionOutcome {
                next_phase: JobPhase::Cancelled,
                emits_data_tokens: false,
                admission_delta: -1,
            })
        );
        assert_eq!(
            check_phase_transition(
                JobPhase::CancelObserved,
                true,
                false,
                LifecycleAction::Fail(FailureKind::TimedOut)
            ),
            Some(TransitionOutcome {
                next_phase: JobPhase::Failed,
                emits_data_tokens: false,
                admission_delta: -1,
            })
        );
        assert_eq!(
            check_phase_transition(
                JobPhase::CancelObserved,
                true,
                false,
                LifecycleAction::Fail(FailureKind::CapabilityError)
            ),
            None
        );
        assert_eq!(
            check_phase_transition(
                JobPhase::CancelObserved,
                true,
                false,
                LifecycleAction::Fail(FailureKind::ValidationRejected)
            ),
            None
        );
    }

    #[test]
    fn check_phase_transition_handles_open_and_terminal_failure_reasons() {
        assert_eq!(
            check_phase_transition(
                JobPhase::Created,
                false,
                false,
                LifecycleAction::Fail(FailureKind::Cancelled)
            ),
            Some(TransitionOutcome {
                next_phase: JobPhase::Cancelled,
                emits_data_tokens: false,
                admission_delta: 0,
            })
        );
        assert_eq!(
            check_phase_transition(
                JobPhase::Created,
                false,
                false,
                LifecycleAction::Fail(FailureKind::ValidationRejected)
            ),
            Some(TransitionOutcome {
                next_phase: JobPhase::Failed,
                emits_data_tokens: false,
                admission_delta: 0,
            })
        );
        assert_eq!(
            check_phase_transition(
                JobPhase::Submitted,
                false,
                false,
                LifecycleAction::Fail(FailureKind::Cancelled)
            ),
            Some(TransitionOutcome {
                next_phase: JobPhase::Cancelled,
                emits_data_tokens: false,
                admission_delta: -1,
            })
        );
        assert_eq!(
            check_phase_transition(
                JobPhase::Running,
                false,
                false,
                LifecycleAction::Fail(FailureKind::CapabilityError)
            ),
            Some(TransitionOutcome {
                next_phase: JobPhase::Failed,
                emits_data_tokens: false,
                admission_delta: -1,
            })
        );
        assert_eq!(
            check_phase_transition(
                JobPhase::Succeeded,
                false,
                false,
                LifecycleAction::Fail(FailureKind::TimedOut)
            ),
            None
        );
    }

    #[test]
    fn check_revision_strictly_increasing_enforces_strict_order() {
        let r1 = RevisionId::const_new::<1>();
        let r2 = RevisionId::const_new::<2>();
        assert!(check_revision_strictly_increasing(r1, r2));
        assert!(!check_revision_strictly_increasing(r1, r1));
        assert!(!check_revision_strictly_increasing(r2, r1));
    }

    #[test]
    fn check_scope_action_separates_output_return_from_remaining_work() {
        for role in [ScopeRole::Root, ScopeRole::Child] {
            for state in [ScopeOutputState::Pending, ScopeOutputState::Returned] {
                for action in [
                    ScopeAction::CreateJob,
                    ScopeAction::EnterComposite,
                    ScopeAction::RejectCompositeEntry,
                    ScopeAction::AdmitSplice,
                    ScopeAction::RejectSplice,
                ] {
                    assert_eq!(check_scope_action(state, role, action), Some(state));
                }
            }
        }
        assert_eq!(
            check_scope_action(
                ScopeOutputState::Pending,
                ScopeRole::Child,
                ScopeAction::ExitComposite
            ),
            Some(ScopeOutputState::Returned)
        );
        assert_eq!(
            check_scope_action(
                ScopeOutputState::Returned,
                ScopeRole::Child,
                ScopeAction::ExitComposite
            ),
            Some(ScopeOutputState::Returned)
        );
        assert_eq!(
            check_scope_action(
                ScopeOutputState::Pending,
                ScopeRole::Root,
                ScopeAction::ExitComposite
            ),
            None
        );
        assert_eq!(
            check_scope_action(
                ScopeOutputState::Returned,
                ScopeRole::Root,
                ScopeAction::ExitComposite
            ),
            None
        );
    }

    #[test]
    fn check_expansion_resolution_enforces_at_most_once_and_unique_outcome() {
        let rev_avail = RevisionId::const_new::<1>();
        let rev_max = RevisionId::MAX;
        assert_eq!(
            check_splice_admissibility(SpliceAdmissibility::Admissible, rev_avail),
            SpliceAdmissibility::Admissible
        );
        assert_eq!(
            check_splice_admissibility(SpliceAdmissibility::Admissible, rev_max),
            SpliceAdmissibility::Inadmissible
        );
        assert_eq!(
            check_splice_admissibility(SpliceAdmissibility::Inadmissible, rev_avail),
            SpliceAdmissibility::Inadmissible
        );
        assert_eq!(
            check_expansion_resolution(
                ExpansionState::Pending,
                SpliceAdmissibility::Admissible,
                rev_avail,
                ExpansionAction::Admit,
            ),
            Some(ExpansionState::Admitted)
        );
        assert_eq!(
            check_expansion_resolution(
                ExpansionState::Pending,
                SpliceAdmissibility::Admissible,
                rev_avail,
                ExpansionAction::Reject,
            ),
            None
        );
        assert_eq!(
            check_expansion_resolution(
                ExpansionState::Pending,
                SpliceAdmissibility::Admissible,
                rev_max,
                ExpansionAction::Admit,
            ),
            None
        );
        assert_eq!(
            check_expansion_resolution(
                ExpansionState::Pending,
                SpliceAdmissibility::Admissible,
                rev_max,
                ExpansionAction::Reject,
            ),
            Some(ExpansionState::Rejected)
        );
        assert_eq!(
            check_expansion_resolution(
                ExpansionState::Pending,
                SpliceAdmissibility::Inadmissible,
                rev_avail,
                ExpansionAction::Reject,
            ),
            Some(ExpansionState::Rejected)
        );
        assert_eq!(
            check_expansion_resolution(
                ExpansionState::Pending,
                SpliceAdmissibility::Inadmissible,
                rev_avail,
                ExpansionAction::Admit,
            ),
            None
        );
        for resolved in [ExpansionState::Admitted, ExpansionState::Rejected] {
            for admissibility in
                [SpliceAdmissibility::Admissible, SpliceAdmissibility::Inadmissible]
            {
                for highest_revision in [rev_avail, rev_max] {
                    for action in [ExpansionAction::Admit, ExpansionAction::Reject] {
                        assert_eq!(
                            check_expansion_resolution(
                                resolved,
                                admissibility,
                                highest_revision,
                                action,
                            ),
                            None
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn check_composite_entry_outcome_prefers_first_consumed_tag_and_falls_back_to_default() {
        let g1 = GuardTag::const_new::<1>();
        let g7 = GuardTag::const_new::<7>();
        assert_eq!(check_composite_entry_outcome(Some(g7), DEFAULT_COMPOSITE_ENTRY_OUTCOME), g7);
        assert_eq!(check_composite_entry_outcome(None, DEFAULT_COMPOSITE_ENTRY_OUTCOME), g1);
        assert_eq!(check_composite_entry_outcome(None, g7), g7);
    }

    mod checked_provenance_join_len {
        use super::*;

        #[test]
        fn sums_in_bound_deltas_and_rejects_overflow_fail_closed() {
            assert_eq!(checked_provenance_join_len(&[]), Some(0));
            assert_eq!(checked_provenance_join_len(&[0, 1, 2, 3]), Some(6));
            assert_eq!(
                checked_provenance_join_len(&[KERNEL_MAX_CONTEXT_ITEMS]),
                Some(KERNEL_MAX_CONTEXT_ITEMS)
            );
            assert_eq!(
                checked_provenance_join_len(&[100, 100, 56]),
                Some(KERNEL_MAX_CONTEXT_ITEMS)
            );
            assert_eq!(checked_provenance_join_len(&[KERNEL_MAX_CONTEXT_ITEMS + 1]), None);
            assert_eq!(checked_provenance_join_len(&[100, 100, 57]), None);
            assert_eq!(checked_provenance_join_len(&[1, usize::MAX]), None);
        }
    }

    #[test]
    fn check_late_notification_allowed_enforces_phase_and_cap() {
        use super::check_late_notification_allowed;
        use crate::domain::LateNotificationCount;

        for phase in [JobPhase::Retried, JobPhase::Failed, JobPhase::Cancelled] {
            assert_eq!(
                check_late_notification_allowed(phase, LateNotificationCount::ZERO)
                    .map(LateNotificationCount::as_u8),
                Some(1)
            );
            assert_eq!(check_late_notification_allowed(phase, LateNotificationCount::MAX), None);
        }
        for phase in [
            JobPhase::Created,
            JobPhase::Submitted,
            JobPhase::Running,
            JobPhase::InDoubt,
            JobPhase::CancelObserved,
            JobPhase::Succeeded,
        ] {
            assert_eq!(check_late_notification_allowed(phase, LateNotificationCount::ZERO), None);
        }
    }

    mod check_retry_evidence_allowed {
        use super::super::check_retry_evidence_allowed;
        use crate::domain::{JobPhase, RetryEvidenceCount};

        #[test]
        fn enforces_in_doubt_cancel_and_per_job_cap() {
            assert_eq!(
                check_retry_evidence_allowed(JobPhase::InDoubt, false, RetryEvidenceCount::ZERO)
                    .map(RetryEvidenceCount::as_u8),
                Some(1)
            );
            assert_eq!(
                check_retry_evidence_allowed(JobPhase::InDoubt, false, RetryEvidenceCount::MAX),
                None
            );
            assert_eq!(
                check_retry_evidence_allowed(JobPhase::InDoubt, true, RetryEvidenceCount::ZERO),
                None
            );
            for phase in [
                JobPhase::Created,
                JobPhase::Submitted,
                JobPhase::Running,
                JobPhase::CancelObserved,
                JobPhase::Succeeded,
                JobPhase::Failed,
                JobPhase::Cancelled,
                JobPhase::Retried,
            ] {
                assert_eq!(
                    check_retry_evidence_allowed(phase, false, RetryEvidenceCount::ZERO),
                    None
                );
            }
        }
    }

    mod check_session_late_notification_allowed {
        use super::super::check_session_late_notification_allowed;
        use crate::domain::{JobPhase, LateNotificationCount, SessionLateNotificationCount};

        #[test]
        fn enforces_phase_per_job_and_session_caps() {
            for phase in [JobPhase::Retried, JobPhase::Failed, JobPhase::Cancelled] {
                assert_eq!(
                    check_session_late_notification_allowed(
                        phase,
                        LateNotificationCount::ZERO,
                        SessionLateNotificationCount::ZERO,
                    )
                    .map(|(j, s)| (j.as_u8(), s.as_u16())),
                    Some((1, 1))
                );
                assert_eq!(
                    check_session_late_notification_allowed(
                        phase,
                        LateNotificationCount::MAX,
                        SessionLateNotificationCount::ZERO,
                    ),
                    None
                );
                assert_eq!(
                    check_session_late_notification_allowed(
                        phase,
                        LateNotificationCount::ZERO,
                        SessionLateNotificationCount::MAX,
                    ),
                    None
                );
            }
            for phase in [
                JobPhase::Created,
                JobPhase::Submitted,
                JobPhase::Running,
                JobPhase::InDoubt,
                JobPhase::CancelObserved,
                JobPhase::Succeeded,
            ] {
                assert_eq!(
                    check_session_late_notification_allowed(
                        phase,
                        LateNotificationCount::ZERO,
                        SessionLateNotificationCount::ZERO,
                    ),
                    None
                );
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_petri::GuardTag;

    use super::{
        ExpansionAction, KERNEL_MAX_CONTEXT_ITEMS, LifecycleAction, ScopeAction, ScopeRole,
        check_composite_entry_outcome, check_expansion_resolution, check_phase_transition,
        check_revision_strictly_increasing, check_scope_action, check_splice_admissibility,
        checked_provenance_join_len,
    };
    use crate::domain::{
        ExpansionState, FailureKind, JobPhase, RevisionId, ScopeOutputState, SpliceAdmissibility,
    };

    const ALL_SCOPE_ROLES: [ScopeRole; 2] = [ScopeRole::Root, ScopeRole::Child];
    const ALL_SCOPE_ACTIONS: [ScopeAction; 6] = [
        ScopeAction::CreateJob,
        ScopeAction::EnterComposite,
        ScopeAction::RejectCompositeEntry,
        ScopeAction::AdmitSplice,
        ScopeAction::RejectSplice,
        ScopeAction::ExitComposite,
    ];
    const ALL_EXPANSION_ACTIONS: [ExpansionAction; 2] =
        [ExpansionAction::Admit, ExpansionAction::Reject];

    const ALL_ACTIONS: [LifecycleAction; 11] = [
        LifecycleAction::Submit,
        LifecycleAction::MarkRunning,
        LifecycleAction::MarkInDoubt,
        LifecycleAction::ReconcileRunning,
        LifecycleAction::AcknowledgeCancel,
        LifecycleAction::Succeed,
        LifecycleAction::Fail(FailureKind::CapabilityError),
        LifecycleAction::Fail(FailureKind::ValidationRejected),
        LifecycleAction::Fail(FailureKind::TimedOut),
        LifecycleAction::Fail(FailureKind::Cancelled),
        LifecycleAction::Retry,
    ];

    proptest! {
        #[test]
        fn phase_transition_always_preserves_admission_delta_and_safety_laws(
            phase_idx in 0usize..9,
            action_idx in 0usize..11,
            cancel_requested in any::<bool>(),
            has_retry_evidence in any::<bool>(),
        ) {
            let phase = JobPhase::members()[phase_idx];
            let action = ALL_ACTIONS[action_idx];
            if let Some(outcome) = check_phase_transition(
                phase,
                cancel_requested,
                has_retry_evidence,
                action,
            ) {
                let pre_weight = i8::from(phase.is_admitted());
                let post_weight = i8::from(outcome.next_phase.is_admitted());
                prop_assert_eq!(post_weight - pre_weight, outcome.admission_delta);
                if outcome.emits_data_tokens {
                    prop_assert_eq!(action, LifecycleAction::Succeed);
                    prop_assert_eq!(outcome.next_phase, JobPhase::Succeeded);
                }
                if outcome.next_phase == JobPhase::Running {
                    prop_assert!(matches!(phase, JobPhase::Submitted | JobPhase::InDoubt));
                }
                if action == LifecycleAction::Retry {
                    prop_assert!(has_retry_evidence);
                    prop_assert!(!cancel_requested);
                    prop_assert_eq!(phase, JobPhase::InDoubt);
                }
                if action == LifecycleAction::MarkInDoubt {
                    prop_assert!(matches!(phase, JobPhase::Submitted | JobPhase::Running));
                    prop_assert_eq!(outcome.next_phase, JobPhase::InDoubt);
                    prop_assert_eq!(outcome.admission_delta, 0);
                }
                prop_assert!(!(phase == JobPhase::CancelObserved && action == LifecycleAction::Succeed));
                prop_assert!(
                    !(phase == JobPhase::CancelObserved && action == LifecycleAction::MarkInDoubt)
                );
            }
        }

        #[test]
        fn revision_strictly_increasing_matches_u64_gt(a in 1u64..=10_000, b in 1u64..=10_000) {
            let ra = RevisionId::try_new(a).ok();
            let rb = RevisionId::try_new(b).ok();
            if let (Some(curr), Some(next)) = (ra, rb) {
                prop_assert_eq!(check_revision_strictly_increasing(curr, next), b > a);
            }
        }

        #[test]
        fn scope_action_preserves_work_after_output_return_and_limits_exit(
            state_idx in 0usize..2,
            role_idx in 0usize..2,
            action_idx in 0usize..6,
        ) {
            let output_state = ScopeOutputState::members()[state_idx];
            let role = ALL_SCOPE_ROLES[role_idx];
            let action = ALL_SCOPE_ACTIONS[action_idx];
            let res = check_scope_action(output_state, role, action);
            if action == ScopeAction::ExitComposite {
                let expected = if role == ScopeRole::Child {
                    Some(ScopeOutputState::Returned)
                } else {
                    None
                };
                prop_assert_eq!(res, expected);
            } else {
                prop_assert_eq!(res, Some(output_state));
            }
        }

        #[test]
        fn expansion_resolution_terminates_uniquely_and_at_most_once(
            state_idx in 0usize..3,
            admissibility_idx in 0usize..2,
            exhausted in any::<bool>(),
            action_idx in 0usize..2,
        ) {
            let state = ExpansionState::members()[state_idx];
            let admissibility = SpliceAdmissibility::members()[admissibility_idx];
            let highest_revision = if exhausted { RevisionId::MAX } else { RevisionId::const_new::<1>() };
            let action = ALL_EXPANSION_ACTIONS[action_idx];
            let res = check_expansion_resolution(state, admissibility, highest_revision, action);
            if state.is_resolved() {
                prop_assert_eq!(res, None);
            } else {
                let effective = check_splice_admissibility(admissibility, highest_revision);
                let expected = match (effective, action) {
                    (SpliceAdmissibility::Admissible, ExpansionAction::Admit) => {
                        Some(ExpansionState::Admitted)
                    }
                    (SpliceAdmissibility::Inadmissible, ExpansionAction::Reject) => {
                        Some(ExpansionState::Rejected)
                    }
                    _ => None,
                };
                prop_assert_eq!(res, expected);
                if let Some(next) = res {
                    prop_assert!(next.is_resolved());
                }
            }
        }

        #[test]
        fn composite_entry_outcome_matches_first_consumed_or_default(
            tags in proptest::collection::vec(1u16..=1024, 0..=4),
            default_raw in 1u16..=1024,
        ) {
            if let Ok(default_outcome) = GuardTag::try_new(default_raw) {
                let first_tag = tags.first().and_then(|&raw| GuardTag::try_new(raw).ok());
                let derived = check_composite_entry_outcome(first_tag, default_outcome);
                prop_assert_eq!(derived, first_tag.unwrap_or(default_outcome));
            }
        }

        #[test]
        fn late_notification_allowed_matches_terminal_non_success_and_bound(
            phase_idx in 0usize..9,
            count_raw in 0u8..=64,
        ) {
            let phase = JobPhase::members()[phase_idx];
            if let Ok(count) = crate::domain::LateNotificationCount::try_new(count_raw) {
                let res = super::check_late_notification_allowed(phase, count);
                let terminal_non_success = matches!(
                    phase,
                    JobPhase::Retried | JobPhase::Failed | JobPhase::Cancelled
                );
                prop_assert_eq!(res.is_some(), terminal_non_success && count_raw < 64);
                if let Some(next) = res {
                    prop_assert_eq!(next.as_u8(), count_raw + 1);
                }
            }
        }
    }

    mod checked_provenance_join_len {
        use super::*;

        proptest! {
            #[test]
            fn agrees_with_exact_u128_sum_against_max_context_items(
                lens in prop::collection::vec(0usize..=140, 0..=12),
            ) {
                let exact: u128 = lens.iter().map(|&n| n as u128).sum();
                let res = checked_provenance_join_len(&lens);
                if exact <= KERNEL_MAX_CONTEXT_ITEMS as u128 {
                    prop_assert_eq!(res.map(|v| v as u128), Some(exact));
                } else {
                    prop_assert_eq!(res, None);
                }
            }
        }
    }

    mod check_retry_evidence_allowed {
        use proptest::prelude::*;

        use super::super::check_retry_evidence_allowed;
        use crate::domain::{JobPhase, RetryEvidenceCount};

        proptest! {
            #[test]
            fn matches_in_doubt_uncancelled_and_per_job_cap(
                phase_idx in 0usize..9,
                cancel_requested in any::<bool>(),
                count_raw in 0u8..=16,
            ) {
                let phase = JobPhase::members()[phase_idx];
                if let Ok(count) = RetryEvidenceCount::try_new(count_raw) {
                    let res = check_retry_evidence_allowed(phase, cancel_requested, count);
                    let expected_ok =
                        phase == JobPhase::InDoubt && !cancel_requested && count_raw < 16;
                    prop_assert_eq!(res.is_some(), expected_ok);
                    if let Some(next) = res {
                        prop_assert_eq!(next.as_u8(), count_raw + 1);
                    }
                }
            }
        }
    }

    mod check_session_late_notification_allowed {
        use proptest::prelude::*;

        use super::super::check_session_late_notification_allowed;
        use crate::domain::{JobPhase, LateNotificationCount, SessionLateNotificationCount};

        proptest! {
            #[test]
            fn matches_phase_per_job_and_session_bounds(
                phase_idx in 0usize..9,
                job_raw in 0u8..=64,
                session_raw in 0u16..=512,
            ) {
                let phase = JobPhase::members()[phase_idx];
                if let (Ok(job_count), Ok(session_count)) = (
                    LateNotificationCount::try_new(job_raw),
                    SessionLateNotificationCount::try_new(session_raw),
                ) {
                    let res = check_session_late_notification_allowed(
                        phase,
                        job_count,
                        session_count,
                    );
                    let terminal_non_success = matches!(
                        phase,
                        JobPhase::Retried | JobPhase::Failed | JobPhase::Cancelled
                    );
                    let expected_ok = terminal_non_success && job_raw < 64 && session_raw < 512;
                    prop_assert_eq!(res.is_some(), expected_ok);
                    if let Some((next_job, next_session)) = res {
                        prop_assert_eq!(next_job.as_u8(), job_raw + 1);
                        prop_assert_eq!(next_session.as_u16(), session_raw + 1);
                    }
                }
            }
        }
    }
}
