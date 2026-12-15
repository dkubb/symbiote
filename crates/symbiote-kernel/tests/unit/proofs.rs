use symbiote_petri::GuardTag;

use super::{
    DEFAULT_COMPOSITE_ENTRY_OUTCOME, ExpansionAction, KERNEL_MAX_CONTEXT_ITEMS, LifecycleAction,
    ScopeAction, ScopeRole, TransitionOutcome, check_composite_entry_outcome,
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
        check_phase_transition(JobPhase::InDoubt, false, false, LifecycleAction::ReconcileRunning),
        Some(TransitionOutcome {
            next_phase: JobPhase::Running,
            emits_data_tokens: false,
            admission_delta: 0,
        })
    );
    assert_eq!(
        check_phase_transition(JobPhase::Running, false, false, LifecycleAction::AcknowledgeCancel),
        None
    );
    assert_eq!(
        check_phase_transition(JobPhase::Running, true, false, LifecycleAction::AcknowledgeCancel),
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
        check_phase_transition(JobPhase::CancelObserved, true, false, LifecycleAction::MarkInDoubt),
        None
    );
    assert_eq!(check_phase_transition(JobPhase::InDoubt, true, true, LifecycleAction::Retry), None);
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
        check_scope_action(ScopeOutputState::Pending, ScopeRole::Child, ScopeAction::ExitComposite),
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
        check_scope_action(ScopeOutputState::Pending, ScopeRole::Root, ScopeAction::ExitComposite),
        None
    );
    assert_eq!(
        check_scope_action(ScopeOutputState::Returned, ScopeRole::Root, ScopeAction::ExitComposite),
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
        for admissibility in [SpliceAdmissibility::Admissible, SpliceAdmissibility::Inadmissible] {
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
        assert_eq!(checked_provenance_join_len(&[100, 100, 56]), Some(KERNEL_MAX_CONTEXT_ITEMS));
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
            assert_eq!(check_retry_evidence_allowed(phase, false, RetryEvidenceCount::ZERO), None);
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
