//! Verus-verified lifecycle transition laws and revision ordering proofs for `symbiote-kernel`.

#[cfg(verus_keep_ghost)]
use vstd::prelude::{SpecNeg, View, int};

use crate::domain::{FailureKind, JobPhase, RevisionId};

#[cfg(not(all(feature = "verus", verus_keep_ghost)))]
/// Closed transition input for a materialized `Job` lifecycle check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LifecycleAction {
    /// Submit a `Created` `Job`.
    Submit,
    /// Mark a `Submitted` `Job` as `Running`.
    MarkRunning,
    /// Mark a `Submitted` `Job` as `InDoubt`.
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

#[cfg(all(feature = "verus", verus_keep_ghost))]
#[allow(missing_docs)]
mod verus_types {
    use crate::domain::{FailureKind, JobPhase};

    vstd::prelude::verus! {
        /// Closed transition input for a materialized `Job` lifecycle check.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum LifecycleAction {
            /// Submit a `Created` `Job`.
            Submit,
            /// Mark a `Submitted` `Job` as `Running`.
            MarkRunning,
            /// Mark a `Submitted` `Job` as `InDoubt`.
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
pub use self::verus_types::{LifecycleAction, TransitionOutcome};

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
            (JobPhase::Submitted, LifecycleAction::MarkInDoubt) => Some(TransitionOutcome {
                next_phase: JobPhase::InDoubt,
                emits_data_tokens: false,
                admission_delta: 0i8,
            }),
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
            (JobPhase::InDoubt, LifecycleAction::Retry) if has_retry_evidence => {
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
            (action == LifecycleAction::Retry && !has_retry_evidence) ==> out is None,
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
            (JobPhase::Submitted, LifecycleAction::MarkInDoubt) => Some(TransitionOutcome {
                next_phase: JobPhase::InDoubt,
                emits_data_tokens: false,
                admission_delta: 0i8,
            }),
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
            (JobPhase::InDoubt, LifecycleAction::Retry) if has_retry_evidence => {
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

    /// Prove that `LifecycleAction::Retry` requires accepted retry safety evidence.
    pub proof fn retry_requires_accepted_evidence(
        phase: JobPhase,
        cancel_requested: bool,
    )
        ensures
            spec_valid_transition(phase, cancel_requested, false, LifecycleAction::Retry) is None,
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
}

#[cfg(test)]
mod tests {
    use super::{
        LifecycleAction, TransitionOutcome, check_phase_transition,
        check_revision_strictly_increasing,
    };
    use crate::domain::{FailureKind, JobPhase, RevisionId};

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
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{LifecycleAction, check_phase_transition, check_revision_strictly_increasing};
    use crate::domain::{FailureKind, JobPhase, RevisionId};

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
                    prop_assert_eq!(phase, JobPhase::InDoubt);
                }
                prop_assert!(!(phase == JobPhase::CancelObserved && action == LifecycleAction::Succeed));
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
    }
}
