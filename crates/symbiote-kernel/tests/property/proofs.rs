use proptest::prelude::*;
use symbiote_event_log::EventId;
use symbiote_petri::GuardTag;

use symbiote_kernel::{
    EpochMillis, ExpansionAction, ExpansionState, FailureKind, JobLifecycle, JobPhase,
    KERNEL_MAX_CONTEXT_ITEMS, LifecycleAction, RevisionId, ScopeAction, ScopeOutputState,
    ScopeRole, SpliceAdmissibility, check_cancel_observed_deadline_expired,
    check_composite_entry_outcome, check_expansion_resolution, check_phase_transition,
    check_revision_strictly_increasing, check_scope_action, check_splice_admissibility,
    checked_provenance_join_len, event_ids_match,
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

fn arb_lifecycle(
    phase_idx: usize,
    cancel_requested: bool,
    in_doubt_ev: EventId,
    cancel_ev: EventId,
    ack_ev: EventId,
    deadline: Option<EpochMillis>,
) -> JobLifecycle {
    let cancel_opt = cancel_requested.then_some(cancel_ev);
    match JobPhase::members()[phase_idx] {
        JobPhase::Created => JobLifecycle::Created,
        JobPhase::Submitted => JobLifecycle::Submitted { cancel_request: cancel_opt },
        JobPhase::Running => JobLifecycle::Running { cancel_request: cancel_opt },
        JobPhase::InDoubt => {
            JobLifecycle::InDoubt { in_doubt_event: in_doubt_ev, cancel_request: cancel_opt }
        }
        JobPhase::CancelObserved => JobLifecycle::CancelObserved {
            cancel_event: cancel_ev,
            ack_event: ack_ev,
            bounding_deadline: deadline,
        },
        JobPhase::Succeeded => JobLifecycle::Succeeded { cancel_request: cancel_opt },
        JobPhase::Failed => JobLifecycle::Failed { cancel_request: cancel_opt },
        JobPhase::Cancelled => JobLifecycle::Cancelled { cancel_request: cancel_opt },
        JobPhase::Retried => JobLifecycle::Retried,
    }
}

fn arb_action(
    action_idx: usize,
    in_doubt_ev: EventId,
    cancel_ev: EventId,
    ack_ev: EventId,
    deadline: Option<EpochMillis>,
) -> LifecycleAction {
    match action_idx {
        0 => LifecycleAction::Submit,
        1 => LifecycleAction::MarkRunning,
        2 => LifecycleAction::MarkInDoubt(in_doubt_ev),
        3 => LifecycleAction::ReconcileRunning,
        4 => LifecycleAction::RequestCancel(cancel_ev),
        5 => LifecycleAction::AcknowledgeCancel {
            cancel_event: cancel_ev,
            ack_event: ack_ev,
            bounding_deadline: deadline,
        },
        6 => LifecycleAction::Succeed,
        7 => LifecycleAction::Fail(FailureKind::CapabilityError),
        8 => LifecycleAction::Fail(FailureKind::ValidationRejected),
        9 => LifecycleAction::Fail(FailureKind::TimedOut),
        10 => LifecycleAction::Fail(FailureKind::Cancelled),
        _ => LifecycleAction::Retry,
    }
}

proptest! {
    #[test]
    fn failed_retry_keeps_admission_and_requires_evidence(seq in 1u64..=100) {
        let cancel = EventId::try_new(1, seq).map_err(|err| TestCaseError::fail(err.to_string()))?;
        for cancel_request in [None, Some(cancel)] {
            let failed = JobLifecycle::Failed { cancel_request };
            prop_assert_eq!(check_phase_transition(failed, false, LifecycleAction::Retry), None);
            let expected = cancel_request.is_none().then_some(symbiote_kernel::TransitionOutcome {
                next_lifecycle: JobLifecycle::Retried,
                emits_data_tokens: false,
                admission_delta: 0,
            });
            prop_assert_eq!(check_phase_transition(failed, true, LifecycleAction::Retry), expected);
        }
    }

    #[test]
    fn phase_transition_always_preserves_admission_delta_and_safety_laws(
        phase_idx in 0usize..9,
        action_idx in 0usize..12,
        cancel_requested in any::<bool>(),
        matching_cancel in any::<bool>(),
        has_retry_evidence in any::<bool>(),
        deadline_ms in prop::option::of(0u64..=100_000),
    ) {
        let Ok(in_doubt_ev) = EventId::try_new(1, 2) else {
            return Ok(());
        };
        let Ok(cancel_ev) = EventId::try_new(1, 3) else {
            return Ok(());
        };
        let Ok(other_cancel_ev) = EventId::try_new(1, 9) else {
            return Ok(());
        };
        let Ok(ack_ev) = EventId::try_new(2, 4) else {
            return Ok(());
        };
        let deadline = deadline_ms.map(EpochMillis::from_millis);
        let lifecycle =
            arb_lifecycle(phase_idx, cancel_requested, in_doubt_ev, cancel_ev, ack_ev, deadline);
        let action_cancel = if matching_cancel { cancel_ev } else { other_cancel_ev };
        let action = arb_action(action_idx, in_doubt_ev, action_cancel, ack_ev, deadline);
        let phase = lifecycle.phase();
        if let Some(outcome) = check_phase_transition(
            lifecycle,
            has_retry_evidence,
            action,
        ) {
            let next_phase = outcome.next_phase();
            let pre_weight = i8::from(phase.is_admitted());
            let post_weight = i8::from(next_phase.is_admitted());
            prop_assert_eq!(post_weight - pre_weight, outcome.admission_delta);
            if outcome.emits_data_tokens {
                prop_assert_eq!(action, LifecycleAction::Succeed);
                prop_assert_eq!(next_phase, JobPhase::Succeeded);
            }
            if next_phase == JobPhase::Running {
                prop_assert!(
                    matches!(phase, JobPhase::Submitted | JobPhase::InDoubt)
                        || (phase == JobPhase::Running
                            && matches!(action, LifecycleAction::RequestCancel(_)))
                );
            }
            if action == LifecycleAction::Retry {
                prop_assert!(has_retry_evidence);
                prop_assert!(!lifecycle.is_cancel_requested());
                prop_assert!(matches!(phase, JobPhase::InDoubt | JobPhase::Failed));
            }
            if matches!(action, LifecycleAction::MarkInDoubt(_)) {
                prop_assert!(matches!(phase, JobPhase::Submitted | JobPhase::Running));
                prop_assert_eq!(next_phase, JobPhase::InDoubt);
                prop_assert_eq!(outcome.admission_delta, 0);
            }
            if let LifecycleAction::AcknowledgeCancel { cancel_event, .. } = action {
                prop_assert_eq!(phase, JobPhase::Running);
                prop_assert_eq!(lifecycle.cancel_requested_event(), Some(cancel_event));
                prop_assert!(event_ids_match(cancel_event, cancel_ev));
            }
            prop_assert!(!(phase == JobPhase::CancelObserved && action == LifecycleAction::Succeed));
            prop_assert!(
                !(phase == JobPhase::CancelObserved
                    && matches!(action, LifecycleAction::MarkInDoubt(_)))
            );
        }
    }

    #[test]
    fn cancel_observed_deadline_expiry_agrees_with_timestamp_order(
        deadline_ms in prop::option::of(0u64..=100_000),
        now_ms in 0u64..=100_000,
    ) {
        let Ok(cancel_ev) = EventId::try_new(1, 3) else {
            return Ok(());
        };
        let Ok(ack_ev) = EventId::try_new(2, 4) else {
            return Ok(());
        };
        let lifecycle = JobLifecycle::CancelObserved {
            cancel_event: cancel_ev,
            ack_event: ack_ev,
            bounding_deadline: deadline_ms.map(EpochMillis::from_millis),
        };
        let now = EpochMillis::from_millis(now_ms);
        let expired = check_cancel_observed_deadline_expired(lifecycle, now);
        prop_assert_eq!(expired, deadline_ms.is_some_and(|d| now_ms >= d));
        if expired {
            let outcome =
                check_phase_transition(lifecycle, false, LifecycleAction::Fail(FailureKind::TimedOut));
            prop_assert!(outcome.is_some());
        }
    }

    #[test]
    fn revision_strictly_increasing_matches_u64_gt(a in 1u64..=10_000, b in 1u64..=10_000) {
        let ra = RevisionId::try_from_u64(a);
        let rb = RevisionId::try_from_u64(b);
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
        if let Some(default_outcome) = GuardTag::try_from_u16(default_raw) {
            let first_tag = tags.first().and_then(|&raw| GuardTag::try_from_u16(raw));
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
        if let Ok(count) = symbiote_kernel::LateNotificationCount::try_new(count_raw) {
            let res = symbiote_kernel::check_late_notification_allowed(phase, count);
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
    use symbiote_event_log::EventId;

    use super::arb_lifecycle;
    use symbiote_kernel::check_retry_evidence_allowed;
    use symbiote_kernel::{JobPhase, RetryEvidenceCount};

    proptest! {
        #[test]
        fn matches_in_doubt_uncancelled_and_per_job_cap(
            phase_idx in 0usize..9,
            cancel_requested in any::<bool>(),
            count_raw in 0u8..=16,
        ) {
            let Ok(in_doubt_ev) = EventId::try_new(1, 2) else {
                return Ok(());
            };
            let Ok(cancel_ev) = EventId::try_new(1, 3) else {
                return Ok(());
            };
            let Ok(ack_ev) = EventId::try_new(2, 4) else {
                return Ok(());
            };
            let lifecycle =
                arb_lifecycle(phase_idx, cancel_requested, in_doubt_ev, cancel_ev, ack_ev, None);
            if let Ok(count) = RetryEvidenceCount::try_new(count_raw) {
                let res = check_retry_evidence_allowed(lifecycle, count);
                let expected_ok =
                    lifecycle.phase() == JobPhase::InDoubt && !cancel_requested && count_raw < 16;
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

    use symbiote_kernel::check_session_late_notification_allowed;
    use symbiote_kernel::{JobPhase, LateNotificationCount, SessionLateNotificationCount};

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

mod check_steering_transition {
    use proptest::prelude::*;
    use symbiote_kernel::{
        CoordinatorSteeringState, MAX_PENDING_STEERING_GUIDANCE, SteeringAction,
        check_steering_guidance_queue_allowed, check_steering_transition,
    };

    proptest! {
        #[test]
        fn steering_transition_and_guidance_capacity_match_spec(
            state_idx in 0usize..CoordinatorSteeringState::members().len(),
            is_pause in any::<bool>(),
            queue_len in 0usize..=128,
        ) {
            let current = CoordinatorSteeringState::members()[state_idx];
            let action = if is_pause { SteeringAction::Pause } else { SteeringAction::Resume };
            let next = check_steering_transition(current, action);
            match (current, action) {
                (CoordinatorSteeringState::Running, SteeringAction::Pause) => {
                    prop_assert_eq!(next, Some(CoordinatorSteeringState::Paused));
                }
                (CoordinatorSteeringState::Paused, SteeringAction::Resume) => {
                    prop_assert_eq!(next, Some(CoordinatorSteeringState::Running));
                }
                _ => prop_assert_eq!(next, None),
            }
            prop_assert_eq!(
                check_steering_guidance_queue_allowed(queue_len),
                queue_len < MAX_PENDING_STEERING_GUIDANCE
            );
        }
    }
}

mod check_session_transition {
    use proptest::prelude::*;

    use symbiote_kernel::SessionStatus;
    use symbiote_kernel::{SessionAction, check_session_transition};

    proptest! {
        #[test]
        fn active_transitions_and_terminal_absorbs(
            status_idx in 0usize..SessionStatus::members().len(),
            ready_to_complete in any::<bool>(),
            is_complete in any::<bool>(),
        ) {
            let status = SessionStatus::members()[status_idx];
            let action = if is_complete { SessionAction::Complete } else { SessionAction::Cancel };
            let next = check_session_transition(status, ready_to_complete, action);
            match (status, action) {
                (SessionStatus::Active, SessionAction::Complete) if ready_to_complete => {
                    prop_assert_eq!(next, Some(SessionStatus::Completed));
                }
                (SessionStatus::Active, SessionAction::Cancel) => {
                    prop_assert_eq!(next, Some(SessionStatus::Cancelled));
                }
                _ => prop_assert_eq!(next, None),
            }
        }
    }
}

mod check_session_admission_allowed {
    use proptest::prelude::*;

    use symbiote_kernel::check_session_admission_allowed;
    use symbiote_kernel::{CoordinatorSteeringState, SessionStatus};

    proptest! {
        #[test]
        fn matches_conjunction_of_active_and_running_states(
            status_idx in 0usize..SessionStatus::members().len(),
            global_idx in 0usize..CoordinatorSteeringState::members().len(),
            sess_idx in 0usize..CoordinatorSteeringState::members().len(),
        ) {
            let status = SessionStatus::members()[status_idx];
            let global = CoordinatorSteeringState::members()[global_idx];
            let sess = CoordinatorSteeringState::members()[sess_idx];
            prop_assert_eq!(
                check_session_admission_allowed(global, sess, status),
                global.allows_admissions() && sess.allows_admissions() && status.is_active()
            );
        }
    }
}

mod check_context_ownership {
    use proptest::prelude::*;

    use symbiote_kernel::SessionId;
    use symbiote_kernel::check_context_ownership;

    proptest! {
        #[test]
        fn allows_none_or_matching_owner(
            existing_raw in prop::option::of(1u64..=100),
            requester_raw in 1u64..=100,
        ) {
            if let Some(requester) = SessionId::try_from_u64(requester_raw) {
                let existing = existing_raw.and_then(SessionId::try_from_u64);
                prop_assert_eq!(
                    check_context_ownership(existing, requester),
                    existing.is_none_or(|owner| owner == requester)
                );
            }
        }
    }
}

mod check_same_session_tokens {
    use proptest::prelude::*;

    use symbiote_kernel::SessionId;
    use symbiote_kernel::check_same_session_tokens;

    proptest! {
        #[test]
        fn returns_true_iff_session_ids_are_equal(
            a_raw in 1u64..=16,
            b_raw in 1u64..=16,
        ) {
            if let (Some(a), Some(b)) = (SessionId::try_from_u64(a_raw), SessionId::try_from_u64(b_raw)) {
                prop_assert_eq!(check_same_session_tokens(a, b), a == b);
            }
        }
    }
}

mod should_advance_session_head {
    use proptest::prelude::*;
    use symbiote_event_log::{CausalDepth, EventId};

    use symbiote_kernel::should_advance_session_head;

    proptest! {
        #[test]
        fn forms_strict_total_order_and_commutative_join(
            d1 in 0u16..=4,
            p1 in 1u16..=3,
            s1 in 1u64..=4,
            d2 in 0u16..=4,
            p2 in 1u16..=3,
            s2 in 1u64..=4,
        ) {
            if let (Ok(depth1), Ok(ev1), Ok(depth2), Ok(ev2)) = (
                CausalDepth::try_new(d1),
                EventId::try_new(p1, s1),
                CausalDepth::try_new(d2),
                EventId::try_new(p2, s2),
            ) {
                let ab = should_advance_session_head(depth1, ev1, depth2, ev2);
                let ba = should_advance_session_head(depth2, ev2, depth1, ev1);
                let equal = (d1, p1, s1) == (d2, p2, s2);
                prop_assert_eq!(ab, (d2, p2, s2) > (d1, p1, s1));
                prop_assert!(!(ab && ba));
                prop_assert_eq!(!ab && !ba, equal);
            }
        }
    }
}

mod check_phase_transition {
    use proptest::prelude::*;
    use symbiote_event_log::EventId;
    use symbiote_kernel::{JobLifecycle, LifecycleAction, check_phase_transition};

    proptest! {
        #[test]
        fn in_doubt_retry_requires_recorded_evidence(seq in 1u64..=100) {
            let Ok(ev1) = EventId::try_new(1, seq) else {
                return Err(proptest::test_runner::TestCaseError::fail("valid event id"));
            };
            let in_doubt = JobLifecycle::InDoubt {
                in_doubt_event: ev1,
                cancel_request: None,
            };
            prop_assert_eq!(
                check_phase_transition(in_doubt, false, LifecycleAction::Retry),
                None
            );
            prop_assert!(
                check_phase_transition(in_doubt, true, LifecycleAction::Retry).is_some()
            );
        }
    }
}
