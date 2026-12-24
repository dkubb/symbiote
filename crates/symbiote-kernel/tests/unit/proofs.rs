use symbiote_event_log::EventId;
use symbiote_petri::GuardTag;

use super::{
    DEFAULT_COMPOSITE_ENTRY_OUTCOME, ExpansionAction, KERNEL_MAX_CONTEXT_ITEMS, LifecycleAction,
    ScopeAction, ScopeRole, TransitionOutcome, check_cancel_observed_deadline_expired,
    check_composite_entry_outcome, check_expansion_resolution, check_phase_transition,
    check_revision_strictly_increasing, check_scope_action, check_splice_admissibility,
    checked_provenance_join_len, event_ids_match,
};
use crate::domain::{
    EpochMillis, ExpansionState, FailureKind, JobLifecycle, JobPhase, RevisionId, ScopeOutputState,
    SpliceAdmissibility,
};

fn ev(producer: u16, seq: u64) -> Option<EventId> {
    EventId::try_new(producer, seq).ok()
}

#[test]
fn check_phase_transition_enforces_core_lifecycle_laws() {
    let checked = (|| -> Option<()> {
        let e_in_doubt = ev(1, 2)?;
        let e_cancel = ev(1, 3)?;
        let e_wrong_cancel = ev(1, 99)?;
        assert_eq!(
            check_phase_transition(JobLifecycle::Created, false, LifecycleAction::Submit),
            Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Submitted { cancel_request: None },
                emits_data_tokens: false,
                admission_delta: 1,
            })
        );
        assert_eq!(
            check_phase_transition(
                JobLifecycle::Submitted { cancel_request: None },
                false,
                LifecycleAction::MarkRunning
            ),
            Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Running { cancel_request: None },
                emits_data_tokens: false,
                admission_delta: 0,
            })
        );
        assert_eq!(
            check_phase_transition(
                JobLifecycle::Submitted { cancel_request: None },
                false,
                LifecycleAction::RequestCancel(e_cancel)
            ),
            Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Submitted { cancel_request: Some(e_cancel) },
                emits_data_tokens: false,
                admission_delta: 0,
            })
        );
        assert_eq!(
            check_phase_transition(
                JobLifecycle::Submitted { cancel_request: Some(e_cancel) },
                false,
                LifecycleAction::RequestCancel(e_wrong_cancel)
            ),
            None
        );
        assert_eq!(
            check_phase_transition(
                JobLifecycle::Submitted { cancel_request: None },
                false,
                LifecycleAction::MarkInDoubt(e_in_doubt)
            ),
            Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::InDoubt {
                    in_doubt_event: e_in_doubt,
                    cancel_request: None,
                },
                emits_data_tokens: false,
                admission_delta: 0,
            })
        );
        assert_eq!(
            check_phase_transition(
                JobLifecycle::InDoubt { in_doubt_event: e_in_doubt, cancel_request: None },
                false,
                LifecycleAction::ReconcileRunning
            ),
            Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Running { cancel_request: None },
                emits_data_tokens: false,
                admission_delta: 0,
            })
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn check_phase_transition_enforces_cancel_ack_and_retry_laws() {
    let checked = (|| -> Option<()> {
        let e_in_doubt = ev(1, 2)?;
        let e_cancel = ev(1, 3)?;
        let e_wrong_cancel = ev(1, 99)?;
        let e_ack = ev(2, 4)?;
        let deadline = Some(EpochMillis::from_millis(5_000));
        let ack_action = |cancel_event| LifecycleAction::AcknowledgeCancel {
            cancel_event,
            ack_event: e_ack,
            bounding_deadline: deadline,
        };
        assert_eq!(
            check_phase_transition(
                JobLifecycle::Running { cancel_request: None },
                false,
                ack_action(e_cancel),
            ),
            None
        );
        assert_eq!(
            check_phase_transition(
                JobLifecycle::Running { cancel_request: Some(e_cancel) },
                false,
                ack_action(e_wrong_cancel),
            ),
            None
        );
        let observed = check_phase_transition(
            JobLifecycle::Running { cancel_request: Some(e_cancel) },
            false,
            ack_action(e_cancel),
        );
        assert_eq!(
            observed,
            Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::CancelObserved {
                    cancel_event: e_cancel,
                    ack_event: e_ack,
                    bounding_deadline: deadline,
                },
                emits_data_tokens: false,
                admission_delta: 0,
            })
        );
        assert_eq!(observed.map(TransitionOutcome::next_phase), Some(JobPhase::CancelObserved));
        assert_eq!(
            check_phase_transition(
                JobLifecycle::Running { cancel_request: Some(e_cancel) },
                false,
                LifecycleAction::Succeed
            ),
            Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Succeeded { cancel_request: Some(e_cancel) },
                emits_data_tokens: true,
                admission_delta: -1,
            })
        );
        assert_eq!(
            check_phase_transition(
                JobLifecycle::CancelObserved {
                    cancel_event: e_cancel,
                    ack_event: e_ack,
                    bounding_deadline: deadline,
                },
                false,
                LifecycleAction::Succeed
            ),
            None
        );
        assert_eq!(
            check_phase_transition(
                JobLifecycle::InDoubt { in_doubt_event: e_in_doubt, cancel_request: None },
                false,
                LifecycleAction::Succeed
            ),
            None
        );
        assert_eq!(
            check_phase_transition(
                JobLifecycle::InDoubt { in_doubt_event: e_in_doubt, cancel_request: None },
                false,
                LifecycleAction::Retry
            ),
            None
        );
        assert_eq!(
            check_phase_transition(
                JobLifecycle::InDoubt { in_doubt_event: e_in_doubt, cancel_request: None },
                true,
                LifecycleAction::Retry
            ),
            Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Retried,
                emits_data_tokens: false,
                admission_delta: -1,
            })
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn check_phase_transition_allows_running_mark_in_doubt_and_forbids_cancel_observed() {
    let checked = (|| -> Option<()> {
        let e_in_doubt = ev(1, 2)?;
        let e_cancel = ev(1, 3)?;
        let e_ack = ev(2, 4)?;
        assert_eq!(
            check_phase_transition(
                JobLifecycle::Running { cancel_request: None },
                false,
                LifecycleAction::MarkInDoubt(e_in_doubt)
            ),
            Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::InDoubt {
                    in_doubt_event: e_in_doubt,
                    cancel_request: None,
                },
                emits_data_tokens: false,
                admission_delta: 0,
            })
        );
        assert_eq!(
            check_phase_transition(
                JobLifecycle::Running { cancel_request: Some(e_cancel) },
                false,
                LifecycleAction::MarkInDoubt(e_in_doubt)
            ),
            Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::InDoubt {
                    in_doubt_event: e_in_doubt,
                    cancel_request: Some(e_cancel),
                },
                emits_data_tokens: false,
                admission_delta: 0,
            })
        );
        assert_eq!(
            check_phase_transition(
                JobLifecycle::CancelObserved {
                    cancel_event: e_cancel,
                    ack_event: e_ack,
                    bounding_deadline: None,
                },
                false,
                LifecycleAction::MarkInDoubt(e_in_doubt)
            ),
            None
        );
        assert_eq!(
            check_phase_transition(
                JobLifecycle::InDoubt {
                    in_doubt_event: e_in_doubt,
                    cancel_request: Some(e_cancel),
                },
                true,
                LifecycleAction::Retry
            ),
            None
        );
        assert_eq!(
            check_phase_transition(
                JobLifecycle::InDoubt { in_doubt_event: e_in_doubt, cancel_request: None },
                true,
                LifecycleAction::Retry
            ),
            Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Retried,
                emits_data_tokens: false,
                admission_delta: -1,
            })
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn check_phase_transition_handles_cancel_observed_failure_reasons() {
    let checked = (|| -> Option<()> {
        let e_cancel = ev(1, 3)?;
        let e_ack = ev(2, 4)?;
        let observed = JobLifecycle::CancelObserved {
            cancel_event: e_cancel,
            ack_event: e_ack,
            bounding_deadline: Some(EpochMillis::from_millis(1_000)),
        };
        assert!(!check_cancel_observed_deadline_expired(observed, EpochMillis::from_millis(999)));
        assert!(check_cancel_observed_deadline_expired(observed, EpochMillis::from_millis(1_000)));
        assert!(!check_cancel_observed_deadline_expired(
            JobLifecycle::Running { cancel_request: Some(e_cancel) },
            EpochMillis::from_millis(10_000)
        ));
        assert!(event_ids_match(e_cancel, e_cancel));
        assert!(!event_ids_match(e_cancel, e_ack));

        assert_eq!(
            check_phase_transition(observed, false, LifecycleAction::Fail(FailureKind::Cancelled)),
            Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Cancelled { cancel_request: Some(e_cancel) },
                emits_data_tokens: false,
                admission_delta: -1,
            })
        );
        assert_eq!(
            check_phase_transition(observed, false, LifecycleAction::Fail(FailureKind::TimedOut)),
            Some(TransitionOutcome {
                next_lifecycle: JobLifecycle::Failed { cancel_request: Some(e_cancel) },
                emits_data_tokens: false,
                admission_delta: -1,
            })
        );
        assert_eq!(
            check_phase_transition(
                observed,
                false,
                LifecycleAction::Fail(FailureKind::CapabilityError)
            ),
            None
        );
        assert_eq!(
            check_phase_transition(
                observed,
                false,
                LifecycleAction::Fail(FailureKind::ValidationRejected)
            ),
            None
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn check_phase_transition_handles_open_and_terminal_failure_reasons() {
    assert_eq!(
        check_phase_transition(
            JobLifecycle::Created,
            false,
            LifecycleAction::Fail(FailureKind::Cancelled)
        ),
        Some(TransitionOutcome {
            next_lifecycle: JobLifecycle::Cancelled { cancel_request: None },
            emits_data_tokens: false,
            admission_delta: 0,
        })
    );
    assert_eq!(
        check_phase_transition(
            JobLifecycle::Created,
            false,
            LifecycleAction::Fail(FailureKind::ValidationRejected)
        ),
        Some(TransitionOutcome {
            next_lifecycle: JobLifecycle::Failed { cancel_request: None },
            emits_data_tokens: false,
            admission_delta: 0,
        })
    );
    assert_eq!(
        check_phase_transition(
            JobLifecycle::Submitted { cancel_request: None },
            false,
            LifecycleAction::Fail(FailureKind::Cancelled)
        ),
        Some(TransitionOutcome {
            next_lifecycle: JobLifecycle::Cancelled { cancel_request: None },
            emits_data_tokens: false,
            admission_delta: -1,
        })
    );
    assert_eq!(
        check_phase_transition(
            JobLifecycle::Running { cancel_request: None },
            false,
            LifecycleAction::Fail(FailureKind::CapabilityError)
        ),
        Some(TransitionOutcome {
            next_lifecycle: JobLifecycle::Failed { cancel_request: None },
            emits_data_tokens: false,
            admission_delta: -1,
        })
    );
    assert_eq!(
        check_phase_transition(
            JobLifecycle::Succeeded { cancel_request: None },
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
    use symbiote_event_log::EventId;

    use super::super::check_retry_evidence_allowed;
    use crate::domain::{JobLifecycle, RetryEvidenceCount};

    #[test]
    fn enforces_in_doubt_cancel_and_per_job_cap() {
        let checked = (|| -> Option<()> {
            let in_doubt_ev = EventId::try_new(1, 2).ok()?;
            let cancel_ev = EventId::try_new(1, 3).ok()?;
            let ack_ev = EventId::try_new(2, 4).ok()?;
            assert_eq!(
                check_retry_evidence_allowed(
                    JobLifecycle::InDoubt { in_doubt_event: in_doubt_ev, cancel_request: None },
                    RetryEvidenceCount::ZERO
                )
                .map(RetryEvidenceCount::as_u8),
                Some(1)
            );
            assert_eq!(
                check_retry_evidence_allowed(
                    JobLifecycle::InDoubt { in_doubt_event: in_doubt_ev, cancel_request: None },
                    RetryEvidenceCount::MAX
                ),
                None
            );
            assert_eq!(
                check_retry_evidence_allowed(
                    JobLifecycle::InDoubt {
                        in_doubt_event: in_doubt_ev,
                        cancel_request: Some(cancel_ev),
                    },
                    RetryEvidenceCount::ZERO
                ),
                None
            );
            for lifecycle in [
                JobLifecycle::Created,
                JobLifecycle::Submitted { cancel_request: None },
                JobLifecycle::Running { cancel_request: None },
                JobLifecycle::CancelObserved {
                    cancel_event: cancel_ev,
                    ack_event: ack_ev,
                    bounding_deadline: None,
                },
                JobLifecycle::Succeeded { cancel_request: None },
                JobLifecycle::Failed { cancel_request: None },
                JobLifecycle::Cancelled { cancel_request: None },
                JobLifecycle::Retried,
            ] {
                assert_eq!(check_retry_evidence_allowed(lifecycle, RetryEvidenceCount::ZERO), None);
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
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
    use super::super::{ContinuationArena, ScopeWorkflowOwner};
    use crate::domain::RevisionId;

    #[test]
    fn preserves_minted_slots_and_total_lookups_across_appends() {
        let mut arena = ContinuationArena::new();
        let rev2 = RevisionId::const_new::<2>();
        let rev3 = RevisionId::const_new::<3>();
        let slot2 = arena.push(rev2, ScopeWorkflowOwner::Active, 20u32);
        let slot3 = arena.push(rev3, ScopeWorkflowOwner::Active, 30u32);

        assert_eq!(*arena.get(slot2), 20);
        assert_eq!(*arena.get(slot3), 30);
        *arena.get_mut(slot2) = 25;
        assert_eq!(*arena.get(slot2), 25);
        assert_eq!(arena.get_by_revision(rev2), Some(&25));
        assert_eq!(arena.get_by_revision(rev3), Some(&30));
        assert_eq!(arena.get_by_revision(RevisionId::const_new::<4>()), None);
        assert_eq!(arena.iter().collect::<Vec<_>>(), vec![(rev2, &25), (rev3, &30)]);
        assert_eq!(arena.values().copied().collect::<Vec<_>>(), vec![25, 30]);
    }

    #[test]
    fn walks_outwards_through_every_enclosing_net() {
        use ScopeWorkflowOwner::{Active, Continuation};
        let mut arena = ContinuationArena::new();
        let outer = Continuation(arena.push(RevisionId::const_new::<2>(), Active, ()));
        let sibling = Continuation(arena.push(RevisionId::const_new::<3>(), Active, ()));
        let inner = Continuation(arena.push(RevisionId::const_new::<4>(), outer, ()));

        assert_eq!(arena.outer_nets(inner), vec![outer, Active]);
        assert_eq!(arena.outer_nets(sibling), vec![Active]);
        assert_eq!(arena.outer_nets(Active), vec![]);
        assert_eq!(arena.other_nets(sibling), vec![Active, outer, inner]);
        assert_eq!(arena.other_nets(Active), vec![outer, sibling, inner]);
    }
}

mod exit_places {
    use symbiote_petri::{ExitOutputFanout, PlaceId};

    use super::super::{
        ContinuationArena, OuterNet, OutputRole, ScopeWorkflowOwner, exit_places, exit_reservation,
    };
    use crate::domain::RevisionId;

    #[test]
    fn follows_every_exit_outwards_and_reserves_the_same_places() {
        let [a, b, c, exit] = [
            PlaceId::const_new::<1>(),
            PlaceId::const_new::<2>(),
            PlaceId::const_new::<3>(),
            PlaceId::const_new::<4>(),
        ];
        let active = ScopeWorkflowOwner::Active;
        let nested = ScopeWorkflowOwner::Continuation(ContinuationArena::new().push(
            RevisionId::const_new::<2>(),
            active,
            (),
        ));
        let nets = [
            OuterNet {
                net: nested,
                outputs: vec![
                    (exit, OutputRole::Exit),
                    (a, OutputRole::Interior),
                    (exit, OutputRole::Exit),
                ],
            },
            OuterNet {
                net: active,
                outputs: vec![(b, OutputRole::Terminal), (c, OutputRole::Exit)],
            },
        ];

        let places = exit_places(&nets);

        assert_eq!(
            places.iter().map(|at| (at.net, at.place)).collect::<Vec<_>>(),
            vec![(nested, a), (active, b), (active, c), (active, b), (active, c)]
        );
        assert_eq!(exit_reservation(&places), (vec![b, b], ExitOutputFanout::const_new::<5>()));
        assert_eq!(exit_reservation(&[]), (vec![], ExitOutputFanout::ONE));
        assert!(exit_places(&[]).is_empty());

        let no_exit_pass = [
            OuterNet { net: nested, outputs: vec![(a, OutputRole::Interior)] },
            OuterNet { net: active, outputs: vec![(b, OutputRole::Terminal)] },
        ];
        assert_eq!(
            exit_places(&no_exit_pass).iter().map(|at| (at.net, at.place)).collect::<Vec<_>>(),
            vec![(nested, a)]
        );
    }
}

mod check_steering_transition {
    use super::super::{SteeringAction, check_steering_transition};
    use crate::domain::CoordinatorSteeringState;

    #[test]
    fn strictly_alternates_running_and_paused_without_self_loops() {
        assert_eq!(
            check_steering_transition(CoordinatorSteeringState::Running, SteeringAction::Pause),
            Some(CoordinatorSteeringState::Paused)
        );
        assert_eq!(
            check_steering_transition(CoordinatorSteeringState::Paused, SteeringAction::Pause),
            None
        );
        assert_eq!(
            check_steering_transition(CoordinatorSteeringState::Paused, SteeringAction::Resume),
            Some(CoordinatorSteeringState::Running)
        );
        assert_eq!(
            check_steering_transition(CoordinatorSteeringState::Running, SteeringAction::Resume),
            None
        );
    }
}

mod check_steering_guidance_queue_allowed {
    use super::super::check_steering_guidance_queue_allowed;
    use crate::domain::MAX_PENDING_STEERING_GUIDANCE;

    #[test]
    fn allows_strictly_below_max_pending_capacity() {
        assert!(check_steering_guidance_queue_allowed(0));
        assert!(check_steering_guidance_queue_allowed(MAX_PENDING_STEERING_GUIDANCE - 1));
        assert!(!check_steering_guidance_queue_allowed(MAX_PENDING_STEERING_GUIDANCE));
        assert!(!check_steering_guidance_queue_allowed(MAX_PENDING_STEERING_GUIDANCE + 1));
    }
}

mod job_doubt {
    use symbiote_event_log::EventId;

    use super::super::JobDoubt;
    use crate::domain::{JobLifecycle, RetryEvidenceCount};

    #[test]
    fn tracks_current_doubt_evidence_and_saturates_count_at_cap() {
        let checked = (|| -> Option<()> {
            let mut doubt = JobDoubt::none();
            assert_eq!(doubt.evidence(), []);
            assert_eq!(doubt.evidence_count(), RetryEvidenceCount::const_new::<0>());
            let e1 = EventId::try_new(1, 1).ok()?;
            let e2 = EventId::try_new(1, 2).ok()?;
            // Recording outside an active doubt is a no-op.
            doubt.record_evidence(e1);
            assert_eq!(doubt.evidence(), []);
            assert!(!doubt.has_evidence(e1));

            doubt.enter_lifecycle(JobLifecycle::InDoubt {
                in_doubt_event: e1,
                cancel_request: None,
            });
            for seq in 2..=18u64 {
                doubt.record_evidence(EventId::try_new(1, seq).ok()?);
            }
            assert_eq!(doubt.evidence().len(), 17);
            assert_eq!(doubt.evidence_count(), RetryEvidenceCount::MAX);
            assert!(doubt.has_evidence(e2));
            assert!(!doubt.has_evidence(EventId::try_new(1, 99).ok()?));

            doubt.enter_lifecycle(JobLifecycle::Running { cancel_request: None });
            assert_eq!(doubt.evidence(), []);
            assert_eq!(doubt.evidence_count(), RetryEvidenceCount::const_new::<0>());
            assert!(!doubt.has_evidence(e2));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod check_session_transition {
    use super::super::{SessionAction, check_session_transition};
    use crate::domain::SessionStatus;

    #[test]
    fn transitions_only_from_active_and_absorbs_terminal_statuses() {
        assert_eq!(
            check_session_transition(SessionStatus::Active, true, SessionAction::Complete),
            Some(SessionStatus::Completed)
        );
        assert_eq!(
            check_session_transition(SessionStatus::Active, false, SessionAction::Complete),
            None
        );
        assert_eq!(
            check_session_transition(SessionStatus::Active, false, SessionAction::Cancel),
            Some(SessionStatus::Cancelled)
        );
        assert_eq!(
            check_session_transition(SessionStatus::Active, true, SessionAction::Cancel),
            Some(SessionStatus::Cancelled)
        );
        for terminal in [SessionStatus::Completed, SessionStatus::Cancelled] {
            for ready in [false, true] {
                assert_eq!(
                    check_session_transition(terminal, ready, SessionAction::Complete),
                    None
                );
                assert_eq!(check_session_transition(terminal, ready, SessionAction::Cancel), None);
            }
        }
    }
}

mod check_session_admission_allowed {
    use super::super::check_session_admission_allowed;
    use crate::domain::{CoordinatorSteeringState, SessionStatus};

    #[test]
    fn requires_active_session_and_running_global_and_session_steering() {
        assert!(check_session_admission_allowed(
            CoordinatorSteeringState::Running,
            CoordinatorSteeringState::Running,
            SessionStatus::Active,
        ));
        assert!(!check_session_admission_allowed(
            CoordinatorSteeringState::Running,
            CoordinatorSteeringState::Running,
            SessionStatus::Completed,
        ));
        assert!(!check_session_admission_allowed(
            CoordinatorSteeringState::Running,
            CoordinatorSteeringState::Running,
            SessionStatus::Cancelled,
        ));
        assert!(!check_session_admission_allowed(
            CoordinatorSteeringState::Paused,
            CoordinatorSteeringState::Running,
            SessionStatus::Active,
        ));
        assert!(!check_session_admission_allowed(
            CoordinatorSteeringState::Running,
            CoordinatorSteeringState::Paused,
            SessionStatus::Active,
        ));
    }
}

mod check_context_ownership {
    use super::super::check_context_ownership;
    use crate::domain::SessionId;

    #[test]
    fn allows_unclaimed_or_same_owner_and_rejects_foreign_owner() {
        let s1 = SessionId::const_new::<1>();
        let s2 = SessionId::const_new::<2>();
        assert!(check_context_ownership(None, s1));
        assert!(check_context_ownership(Some(s1), s1));
        assert!(!check_context_ownership(Some(s1), s2));
    }
}

mod check_same_session_tokens {
    use super::super::check_same_session_tokens;
    use crate::domain::SessionId;

    #[test]
    fn returns_true_iff_two_session_ids_match() {
        let s1 = SessionId::const_new::<1>();
        let s2 = SessionId::const_new::<2>();
        assert!(check_same_session_tokens(s1, s1));
        assert!(check_same_session_tokens(s2, s2));
        assert!(!check_same_session_tokens(s1, s2));
        assert!(!check_same_session_tokens(s2, s1));
    }
}

mod should_advance_session_head {
    use symbiote_event_log::{CausalDepth, EventId};

    use super::super::should_advance_session_head;

    #[test]
    fn compares_lexicographically_by_depth_then_producer_then_seq() {
        let checked = (|| -> Option<()> {
            let e1 = EventId::try_new(1, 1).ok()?;
            let e2 = EventId::try_new(1, 2).ok()?;
            let e_p2 = EventId::try_new(2, 1).ok()?;
            let d0 = CausalDepth::ZERO;
            let d1 = CausalDepth::try_new(1).ok()?;

            assert!(!should_advance_session_head(d0, e1, d0, e1));
            assert!(should_advance_session_head(d0, e1, d1, e1));
            assert!(!should_advance_session_head(d1, e1, d0, e2));
            assert!(should_advance_session_head(d0, e1, d0, e2));
            assert!(!should_advance_session_head(d0, e2, d0, e1));
            assert!(should_advance_session_head(d0, e1, d0, e_p2));
            assert!(!should_advance_session_head(d0, e_p2, d0, e2));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}
