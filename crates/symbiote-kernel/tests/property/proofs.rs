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

mod dedup_contributions_in_port_order {
    use std::collections::BTreeSet;

    use proptest::prelude::*;

    use super::super::{KERNEL_MAX_CONTEXT_ITEMS, dedup_contributions_in_port_order};

    proptest! {
        #[test]
        fn matches_reference_first_seen_dedup_and_bound(
            entries in prop::collection::vec(((0u16..4, 0u64..8), 0usize..=80), 0..=16),
        ) {
            let mut seen = BTreeSet::new();
            let mut expected_kept = Vec::new();
            let mut expected_total: u128 = 0;
            for (idx, &(key, len)) in entries.iter().enumerate() {
                if seen.insert(key) {
                    expected_kept.push(idx);
                    expected_total += len as u128;
                }
            }
            let actual = dedup_contributions_in_port_order(&entries);
            if expected_total <= KERNEL_MAX_CONTEXT_ITEMS as u128 {
                prop_assert_eq!(actual, Some((expected_kept, expected_total as usize)));
            } else {
                prop_assert_eq!(actual, None);
            }
        }
    }
}

mod assign_place_ports_greedy {
    use proptest::prelude::*;

    use super::super::assign_place_ports_greedy;

    fn brute_force_exists(
        ports: &[Option<u16>],
        token_tags: &[u16],
        p: usize,
        used: &mut [bool],
    ) -> bool {
        if p == ports.len() {
            return true;
        }
        for (idx, &tag) in token_tags.iter().enumerate() {
            if used[idx] {
                continue;
            }
            if let Some(req) = ports[p]
                && tag != req
            {
                continue;
            }
            used[idx] = true;
            if brute_force_exists(ports, token_tags, p + 1, used) {
                return true;
            }
            used[idx] = false;
        }
        false
    }

    proptest! {
        #[test]
        fn sound_and_complete_against_exhaustive_oracle(
            ports in prop::collection::vec(prop::option::of(1u16..=4), 0..=6),
            token_tags in prop::collection::vec(1u16..=4, 0..=6),
        ) {
            let mut used = vec![false; token_tags.len()];
            let satisfiable = brute_force_exists(&ports, &token_tags, 0, &mut used);
            let assigned = assign_place_ports_greedy(&ports, &token_tags);
            prop_assert_eq!(assigned.is_some(), satisfiable);
            if let Some(chosen) = assigned {
                prop_assert_eq!(chosen.len(), ports.len());
                let mut seen = vec![false; token_tags.len()];
                for (p, &t) in chosen.iter().enumerate() {
                    prop_assert!(t < token_tags.len());
                    prop_assert!(!seen[t]);
                    seen[t] = true;
                    if let Some(req) = ports[p] {
                        prop_assert_eq!(token_tags[t], req);
                    }
                }
            }
        }
    }
}
