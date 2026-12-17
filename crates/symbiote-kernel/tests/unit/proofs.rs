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

mod dedup_contributions_in_port_order {
    use super::super::{KERNEL_MAX_CONTEXT_ITEMS, dedup_contributions_in_port_order};

    #[test]
    fn preserves_first_seen_port_order_and_enforces_context_bound() {
        let entries = [((1, 1), 2), ((2, 1), 3), ((1, 1), 2), ((3, 2), 4), ((2, 1), 3)];
        assert_eq!(dedup_contributions_in_port_order(&entries), Some((vec![0, 1, 3], 9)));
        assert_eq!(
            dedup_contributions_in_port_order(&[((1, 1), KERNEL_MAX_CONTEXT_ITEMS)]),
            Some((vec![0], KERNEL_MAX_CONTEXT_ITEMS))
        );
        assert_eq!(
            dedup_contributions_in_port_order(&[((1, 1), KERNEL_MAX_CONTEXT_ITEMS), ((1, 1), 99),]),
            Some((vec![0], KERNEL_MAX_CONTEXT_ITEMS))
        );
        assert_eq!(
            dedup_contributions_in_port_order(&[((1, 1), KERNEL_MAX_CONTEXT_ITEMS), ((2, 1), 1)]),
            None
        );
    }
}

mod assign_place_ports_greedy {
    use super::super::assign_place_ports_greedy;

    #[test]
    fn reserves_guarded_tokens_for_later_ports_and_rejects_unsatisfiable_demands() {
        // Unguarded port 0 must skip token 0 (tag 2) so guarded port 1 (tag 2) can match it.
        assert_eq!(assign_place_ports_greedy(&[None, Some(2)], &[2, 1]), Some(vec![1, 0]));
        // Multiple tokens with tag 2 allow port 0 to take the lexicographically smallest index 0.
        assert_eq!(assign_place_ports_greedy(&[None, Some(2)], &[2, 2]), Some(vec![0, 1]));
        // Too few tokens overall.
        assert_eq!(assign_place_ports_greedy(&[None, None], &[1]), None);
        // Guard demand exceeds supply for tag 2.
        assert_eq!(assign_place_ports_greedy(&[Some(2), Some(2)], &[2, 1]), None);
    }
}

mod continuation_arena {
    use super::super::ContinuationArena;
    use crate::domain::RevisionId;

    #[test]
    fn preserves_minted_slots_and_total_lookups_across_appends() {
        let mut arena = ContinuationArena::new();
        let rev2 = RevisionId::const_new::<2>();
        let rev3 = RevisionId::const_new::<3>();
        let slot2 = arena.push(rev2, 20u32);
        let slot3 = arena.push(rev3, 30u32);

        assert_eq!(*arena.get(slot2), 20);
        assert_eq!(*arena.get(slot3), 30);
        *arena.get_mut(slot2) = 25;
        assert_eq!(*arena.get(slot2), 25);
        assert_eq!(arena.get_by_revision(rev2), Some(&25));
        assert_eq!(arena.get_by_revision(rev3), Some(&30));
        assert_eq!(arena.get_by_revision(RevisionId::const_new::<4>()), None);
        assert_eq!(arena.iter().collect::<Vec<_>>(), vec![(rev2, &25), (rev3, &30)]);
        assert_eq!(arena.iter_slots().collect::<Vec<_>>(), vec![(slot2, &25), (slot3, &30)]);
        assert_eq!(arena.values().copied().collect::<Vec<_>>(), vec![25, 30]);
    }
}
