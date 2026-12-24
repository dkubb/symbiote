use proptest::prelude::*;
use symbiote_atlas::fan_out_join;
use symbiote_context::ContextId;
use symbiote_event_log::{EventId, Proposal};
use symbiote_kernel::{CapabilityId, Command, ExecutionState, JobId, ROOT_SCOPE_ID, SessionId};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_runtime::EventLogSnapshot;
use symbiote_scheduler::Capacity;

use super::{
    StateFingerprint, check_disjoint_event_ids, check_fingerprint_match, check_step_invariants,
    verify_replay_confluence,
};

mod state_fingerprint {
    use symbiote_atlas::sequence;
    use symbiote_kernel::RevisionId;
    use symbiote_petri::{InputPort, Marking, PetriNet, PlaceId, Transition, WorkflowNet};

    use super::*;

    fn build_three_branch_root_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let p5 = PlaceId::const_new::<5>();
        let p6 = PlaceId::const_new::<6>();
        let net = PetriNet::try_new(
            vec![p1, p2, p3, p4, p5, p6],
            vec![
                Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2, p3, p6],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?,
                Transition::try_atomic(
                    TransitionId::const_new::<2>(),
                    vec![InputPort::dependency(p2, None)],
                    vec![p4],
                    CapabilityId::const_new::<2>(),
                )
                .ok()?,
                Transition::try_atomic(
                    TransitionId::const_new::<3>(),
                    vec![InputPort::dependency(p3, None)],
                    vec![p4],
                    CapabilityId::const_new::<3>(),
                )
                .ok()?,
                Transition::try_atomic(
                    TransitionId::const_new::<5>(),
                    vec![InputPort::dependency(p6, None)],
                    vec![p4],
                    CapabilityId::const_new::<5>(),
                )
                .ok()?,
                Transition::try_atomic(
                    TransitionId::const_new::<4>(),
                    vec![InputPort::dependency(p4, None)],
                    vec![p5],
                    CapabilityId::const_new::<4>(),
                )
                .ok()?,
            ],
        )
        .ok()?;
        WorkflowNet::try_new(net, p1, p5, Vec::new()).ok()
    }

    fn build_two_continuation_state(
        first_cap_raw: u16,
        second_cap_raw: u16,
        first_ctx_raw: u64,
        second_ctx_raw: u64,
    ) -> Option<ExecutionState> {
        let root_wf = build_three_branch_root_workflow()?;
        let child_root = sequence(vec![CapabilityId::const_new::<50>()]).ok()?;
        let child_first = sequence(vec![CapabilityId::try_from_u16(first_cap_raw)?]).ok()?;
        let child_second = sequence(vec![CapabilityId::try_from_u16(second_cap_raw)?]).ok()?;
        let first_ctx = ContextId::try_from_u64(first_ctx_raw)?;
        let second_ctx = ContextId::try_from_u64(second_ctx_raw)?;
        let tag = GuardTag::const_new::<1>();
        let ctx1 = ContextId::const_new::<1>();
        let mut st = ExecutionState::new();
        let mut seq = 1u64;
        let mut apply_one = |cmd: Command| -> Option<EventId> {
            let eid = EventId::try_new(1, seq).ok()?;
            seq += 1;
            st.apply(Proposal::new(eid, cmd)).ok().map(|a| a.id())
        };
        let _ = apply_one(Command::StartSession {
            session: SessionId::const_new::<1>(),
            workflow: root_wf,
            initial_context_id: ctx1,
            entry_outcome: tag,
            run_salt: None,
        })?;
        for (job, tr, ctx) in [
            (JobId::const_new::<1>(), TransitionId::const_new::<1>(), ctx1),
            (JobId::const_new::<2>(), TransitionId::const_new::<2>(), ContextId::const_new::<2>()),
            (JobId::const_new::<3>(), TransitionId::const_new::<3>(), ContextId::const_new::<3>()),
            (JobId::const_new::<7>(), TransitionId::const_new::<5>(), ContextId::const_new::<4>()),
        ] {
            let _ = apply_one(Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job,
                transition: tr,
                selected_indices: vec![0],
            })?;
            let _ = apply_one(Command::SubmitJob {
                job,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
            })?;
            let _ = apply_one(Command::MarkRunning { job })?;
            let _ = apply_one(Command::ReportSuccess {
                job,
                outcome: tag,
                output_context_id: ctx,
                proposed_expansion: None,
            })?;
        }
        let job_root = JobId::const_new::<4>();
        let job_first = JobId::const_new::<5>();
        let job_second = JobId::const_new::<6>();
        for job in [job_root, job_first, job_second] {
            let _ = apply_one(Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job,
                transition: TransitionId::const_new::<4>(),
                selected_indices: vec![0],
            })?;
            let _ = apply_one(Command::SubmitJob {
                job,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
            })?;
            let _ = apply_one(Command::MarkRunning { job })?;
        }
        let res_root = apply_one(Command::ReportSuccess {
            job: job_root,
            outcome: tag,
            output_context_id: ContextId::const_new::<10>(),
            proposed_expansion: Some(child_root),
        })?;
        let res_first = apply_one(Command::ReportSuccess {
            job: job_first,
            outcome: tag,
            output_context_id: first_ctx,
            proposed_expansion: Some(child_first),
        })?;
        let res_second = apply_one(Command::ReportSuccess {
            job: job_second,
            outcome: tag,
            output_context_id: second_ctx,
            proposed_expansion: Some(child_second),
        })?;
        for (src, rev) in [
            (res_root, RevisionId::const_new::<2>()),
            (res_first, RevisionId::const_new::<3>()),
            (res_second, RevisionId::const_new::<4>()),
        ] {
            let _ = apply_one(Command::AdmitSplice {
                scope: ROOT_SCOPE_ID,
                source_result_event: src,
                new_revision: rev,
            })?;
        }
        Some(st)
    }

    mod from_view {
        use super::*;

        proptest! {
            #[test]
            fn distinguishes_distinct_isolated_continuation_capabilities_and_contexts(
                lhs_first_cap in 100u16..=200,
                rhs_first_cap in 100u16..=200,
                lhs_second_cap in 201u16..=300,
                rhs_second_cap in 201u16..=300,
                lhs_first_ctx in 20u64..=80,
                rhs_first_ctx in 20u64..=80,
                lhs_second_ctx in 81u64..=140,
                rhs_second_ctx in 81u64..=140,
            ) {
                let st_lhs = build_two_continuation_state(
                    lhs_first_cap,
                    lhs_second_cap,
                    lhs_first_ctx,
                    lhs_second_ctx,
                );
                let st_rhs = build_two_continuation_state(
                    rhs_first_cap,
                    rhs_second_cap,
                    rhs_first_ctx,
                    rhs_second_ctx,
                );
                prop_assert!(st_lhs.is_some());
                prop_assert!(st_rhs.is_some());
                if let (Some(st_lhs), Some(st_rhs)) = (st_lhs, st_rhs) {
                    let view_lhs = st_lhs.view();
                    let view_rhs = st_rhs.view();
                    let fp_lhs = StateFingerprint::from_view(&view_lhs);
                    let fp_rhs = StateFingerprint::from_view(&view_rhs);

                    for (view, fp) in [(&view_lhs, &fp_lhs), (&view_rhs, &fp_rhs)] {
                        let raw_conts = view.scope_continuations(ROOT_SCOPE_ID);
                        let expected_conts: Vec<(RevisionId, WorkflowNet<CapabilityId, GuardTag>)> =
                            raw_conts.iter().map(|&(rev, wf)| (rev, wf.clone())).collect();
                        let expected_markings: Vec<(RevisionId, Marking<symbiote_kernel::KernelToken>)> =
                            raw_conts
                                .iter()
                                .filter_map(|&(rev, _)| {
                                    view.scope_continuation_marking(ROOT_SCOPE_ID, rev)
                                        .map(|marking| (rev, marking.clone()))
                                })
                                .collect();
                        prop_assert_eq!(expected_conts.len(), 2);
                        prop_assert_eq!(expected_conts[0].0, RevisionId::const_new::<3>());
                        prop_assert_eq!(expected_conts[1].0, RevisionId::const_new::<4>());
                        prop_assert_ne!(&expected_conts[0].1, &expected_conts[1].1);
                        prop_assert_eq!(expected_markings.len(), 2);
                        prop_assert_eq!(expected_markings[0].0, RevisionId::const_new::<3>());
                        prop_assert_eq!(expected_markings[1].0, RevisionId::const_new::<4>());
                        prop_assert_ne!(&expected_markings[0].1, &expected_markings[1].1);
                        prop_assert_eq!(
                            fp.scope_continuations.get(&ROOT_SCOPE_ID),
                            Some(&expected_conts)
                        );
                        prop_assert_eq!(
                            fp.scope_continuation_markings.get(&ROOT_SCOPE_ID),
                            Some(&expected_markings)
                        );
                    }

                    let same_caps =
                        lhs_first_cap == rhs_first_cap && lhs_second_cap == rhs_second_cap;
                    let same_ctxs =
                        lhs_first_ctx == rhs_first_ctx && lhs_second_ctx == rhs_second_ctx;
                    prop_assert_eq!(
                        check_fingerprint_match(&fp_lhs, &fp_rhs).is_ok(),
                        same_caps && same_ctxs
                    );
                }
            }
        }
    }
}

mod check_disjoint_event_ids {
    use super::*;

    proptest! {
        #[test]
        fn rejects_if_and_only_if_sets_intersect(
            acc in prop::collection::vec(1u64..=16, 0..=8),
            rej in prop::collection::vec(1u64..=16, 0..=8),
        ) {
            let acc_ids: Vec<EventId> =
                acc.iter().filter_map(|&s| EventId::try_new(1, s).ok()).collect();
            let rej_ids: Vec<EventId> =
                rej.iter().filter_map(|&s| EventId::try_new(1, s).ok()).collect();
            let overlaps = rej_ids.iter().any(|id| acc_ids.contains(id));
            prop_assert_eq!(check_disjoint_event_ids(&acc_ids, &rej_ids).is_err(), overlaps);
        }
    }
}

mod strict_default_oracles {
    use super::super::{
        FaultFiredCounts, FaultFiredFloor, check_min_faults_fired, check_no_secret_echo,
        check_working_dir_contract,
    };
    use super::*;

    proptest! {
        #[test]
        fn secret_echo_fails_iff_any_nonempty_secret_is_a_substring(
            prefix in "[a-z0-9 ]{0,16}",
            secret in "[A-Z0-9_-]{0,12}",
            suffix in "[a-z0-9 ]{0,16}",
            inject in any::<bool>(),
        ) {
            let output = if inject {
                format!("{prefix}{secret}{suffix}")
            } else {
                format!("{prefix}{suffix}")
            };
            let res = check_no_secret_echo(&[output.as_str()], &[secret.as_str()]);
            let should_fail = !secret.is_empty() && output.contains(secret.as_str());
            prop_assert_eq!(res.is_err(), should_fail);
        }

        #[test]
        fn working_dir_contract_matches_exact_option_equality(
            expected in prop::option::of("[a-z0-9/_-]{1,16}"),
            observed in prop::option::of("[a-z0-9/_-]{1,16}"),
        ) {
            let res = check_working_dir_contract(expected.as_deref(), observed.as_deref());
            prop_assert_eq!(res.is_ok(), expected == observed);
        }

        #[test]
        fn min_faults_fired_holds_iff_every_axis_meets_floor(
            obs in prop::array::uniform6(0usize..=8),
            min in prop::array::uniform6(0usize..=8),
        ) {
            let counts = FaultFiredCounts {
                crashes: obs[0],
                store_faults: obs[1],
                retries: obs[2],
                cancel_races: obs[3],
                splices_rejected: obs[4],
                reports_refused: obs[5],
            };
            let floor = FaultFiredFloor {
                min_crashes: min[0],
                min_store_faults: min[1],
                min_retries: min[2],
                min_cancel_races: min[3],
                min_splices_rejected: min[4],
                min_reports_refused: min[5],
            };
            let all_met = (0..6).all(|i| obs[i] >= min[i]);
            prop_assert_eq!(check_min_faults_fired(counts, floor).is_ok(), all_met);
        }

        #[test]
        fn partial_secret_echo_catches_any_six_char_slice(
            secret in "[A-Z0-9]{8,16}",
            offset in 0usize..=10,
        ) {
            use super::super::check_no_partial_secret_echo;

            let max_off = secret.len() - 6;
            let start = offset.min(max_off);
            let slice = &secret[start..start + 6];
            let leaked = format!("prefix {slice} suffix");
            let res = check_no_partial_secret_echo(&[leaked.as_str()], &[secret.as_str()], 6);
            prop_assert!(res.is_err());
        }

        #[test]
        fn process_group_probe_exit_classification_fails_closed_on_errors(code in -10i32..=10) {
            use super::super::{ProcessGroupProbeStatus, classify_process_group_probe_exit};

            let res = classify_process_group_probe_exit(Some(code));
            match code {
                0 => prop_assert_eq!(res, Ok(ProcessGroupProbeStatus::Alive)),
                1 => prop_assert_eq!(res, Ok(ProcessGroupProbeStatus::Dead)),
                _ => prop_assert!(res.is_err()),
            }
        }
    }
}

mod check_fingerprint_match {
    use std::collections::BTreeMap;

    use symbiote_atlas::sequence;
    use symbiote_kernel::{
        INITIAL_REVISION_ID, KernelToken, RevisionId, SessionLateNotificationCount, SessionRunSalt,
    };
    use symbiote_petri::{Marking, PlaceId};

    use super::super::OracleError;
    use super::*;

    fn build_fingerprint(
        admission_count: usize,
        is_root_exited: bool,
        has_late: bool,
        cont_cap: u16,
        mark_ctx: u64,
    ) -> Option<StateFingerprint> {
        let eid = EventId::try_new(1, 1).ok()?;
        let mut late_notifications = BTreeMap::new();
        if has_late {
            drop(late_notifications.insert(JobId::const_new::<1>(), vec![eid]));
        }
        let mut scope_continuations = BTreeMap::new();
        if cont_cap > 0 {
            let cap = CapabilityId::try_from_u16(cont_cap)?;
            let wf = sequence(vec![cap]).ok()?;
            drop(
                scope_continuations.insert(ROOT_SCOPE_ID, vec![(RevisionId::const_new::<2>(), wf)]),
            );
        }
        let mut scope_continuation_markings = BTreeMap::new();
        if mark_ctx > 0 {
            let ctx = ContextId::try_from_u64(mark_ctx)?;
            let marking = Marking::with_token(
                PlaceId::const_new::<1>(),
                KernelToken::new(eid, ctx, GuardTag::const_new::<1>()),
            );
            drop(
                scope_continuation_markings
                    .insert(ROOT_SCOPE_ID, vec![(RevisionId::const_new::<2>(), marking)]),
            );
        }
        Some(StateFingerprint {
            session_id: None,
            sessions: BTreeMap::new(),
            context_owners: BTreeMap::new(),
            run_salt: None,
            highest_revision: INITIAL_REVISION_ID,
            session_late_notification_count: SessionLateNotificationCount::ZERO,
            admission_count,
            is_root_exited,
            root_exit_tokens: Vec::new(),
            scope_rollup: Vec::new(),
            created_jobs: Vec::new(),
            ready_atomic_transitions: Vec::new(),
            ready_composite_entries: Vec::new(),
            ready_composite_exits: Vec::new(),
            pending_expansions: Vec::new(),
            unmatched_guarded_tokens: Vec::new(),
            scope_markings: BTreeMap::new(),
            scope_workflows: BTreeMap::new(),
            scope_continuations,
            scope_continuation_markings,
            jobs: BTreeMap::new(),
            late_notifications,
            retry_evidence_events: BTreeMap::new(),
            current_retry_evidence: BTreeMap::new(),
            steering_state: symbiote_kernel::CoordinatorSteeringState::Running,
            pending_guidance: Vec::new(),
            session_pending_guidance: BTreeMap::new(),
            job_consumed_guidance: BTreeMap::new(),
        })
    }

    fn build_two_revision_continuation_fingerprint(
        first_cap: u16,
        second_cap: u16,
        first_ctx: u64,
        second_ctx: u64,
    ) -> Option<StateFingerprint> {
        let mut fp = build_fingerprint(1, false, false, 0, 0)?;
        let eid1 = EventId::try_new(1, 1).ok()?;
        let eid2 = EventId::try_new(1, 2).ok()?;
        let rev2 = RevisionId::const_new::<2>();
        let rev3 = RevisionId::const_new::<3>();
        let wf1 = sequence(vec![CapabilityId::try_from_u16(first_cap)?]).ok()?;
        let wf2 = sequence(vec![CapabilityId::try_from_u16(second_cap)?]).ok()?;
        drop(fp.scope_continuations.insert(ROOT_SCOPE_ID, vec![(rev2, wf1), (rev3, wf2)]));
        let m1 = Marking::with_token(
            PlaceId::const_new::<1>(),
            KernelToken::new(eid1, ContextId::try_from_u64(first_ctx)?, GuardTag::const_new::<1>()),
        );
        let m2 = Marking::with_token(
            PlaceId::const_new::<1>(),
            KernelToken::new(
                eid2,
                ContextId::try_from_u64(second_ctx)?,
                GuardTag::const_new::<1>(),
            ),
        );
        drop(fp.scope_continuation_markings.insert(ROOT_SCOPE_ID, vec![(rev2, m1), (rev3, m2)]));
        Some(fp)
    }

    proptest! {
        #[test]
        fn matches_equality_on_admission_and_exit_flags(
            a_adm in 0usize..=8,
            b_adm in 0usize..=8,
            a_exit in any::<bool>(),
            b_exit in any::<bool>(),
            a_late in any::<bool>(),
            b_late in any::<bool>(),
            a_cont in 0u16..=2,
            b_cont in 0u16..=2,
            a_mark in 0u64..=2,
            b_mark in 0u64..=2,
        ) {
            let lhs = build_fingerprint(a_adm, a_exit, a_late, a_cont, a_mark);
            let rhs = build_fingerprint(b_adm, b_exit, b_late, b_cont, b_mark);
            prop_assert!(lhs.is_some());
            prop_assert!(rhs.is_some());
            if let (Some(lhs), Some(rhs)) = (lhs, rhs) {
                prop_assert_eq!(check_fingerprint_match(&lhs, &rhs).is_ok(), lhs == rhs);
            }
        }

        #[test]
        fn detects_scope_continuation_and_marking_mismatches(
            first_cap in 1u16..=4,
            lhs_second_cap in 11u16..=13,
            rhs_second_cap in 11u16..=13,
            first_ctx in 1u64..=4,
            lhs_second_ctx in 11u64..=13,
            rhs_second_ctx in 11u64..=13,
        ) {
            let lhs = build_two_revision_continuation_fingerprint(
                first_cap,
                lhs_second_cap,
                first_ctx,
                lhs_second_ctx,
            );
            let rhs = build_two_revision_continuation_fingerprint(
                first_cap,
                rhs_second_cap,
                first_ctx,
                rhs_second_ctx,
            );
            prop_assert!(lhs.is_some());
            prop_assert!(rhs.is_some());
            if let (Some(lhs), Some(rhs)) = (lhs, rhs) {
                let lhs_conts = lhs.scope_continuations.get(&ROOT_SCOPE_ID);
                let rhs_conts = rhs.scope_continuations.get(&ROOT_SCOPE_ID);
                let lhs_marks = lhs.scope_continuation_markings.get(&ROOT_SCOPE_ID);
                let rhs_marks = rhs.scope_continuation_markings.get(&ROOT_SCOPE_ID);
                prop_assert_eq!(lhs_conts.map(Vec::len), Some(2));
                prop_assert_eq!(rhs_conts.map(Vec::len), Some(2));
                prop_assert_eq!(
                    lhs_conts.and_then(|v| v.first()),
                    rhs_conts.and_then(|v| v.first())
                );
                prop_assert_eq!(lhs_marks.map(Vec::len), Some(2));
                prop_assert_eq!(rhs_marks.map(Vec::len), Some(2));
                prop_assert_eq!(
                    lhs_marks.and_then(|v| v.first()),
                    rhs_marks.and_then(|v| v.first())
                );
                let expected = if lhs_second_cap != rhs_second_cap {
                    Err(OracleError::StateMismatch { field: "scope_continuations" })
                } else if lhs_second_ctx != rhs_second_ctx {
                    Err(OracleError::StateMismatch { field: "scope_continuation_markings" })
                } else {
                    Ok(())
                };
                prop_assert_eq!(check_fingerprint_match(&lhs, &rhs), expected);
            }
        }

        #[test]
        fn detects_isolated_late_notifications_mismatch(
            admission_count in 0usize..=8,
            is_root_exited in any::<bool>(),
            lhs_late_seq in 0u64..=4,
            rhs_late_seq in 0u64..=4,
        ) {
            let lhs_base = build_fingerprint(admission_count, is_root_exited, false, 1, 1);
            let rhs_base = build_fingerprint(admission_count, is_root_exited, false, 1, 1);
            let lhs_eid =
                (lhs_late_seq > 0).then(|| EventId::try_new(1, lhs_late_seq).ok()).flatten();
            let rhs_eid =
                (rhs_late_seq > 0).then(|| EventId::try_new(1, rhs_late_seq).ok()).flatten();
            prop_assert!(lhs_base.is_some());
            prop_assert!(rhs_base.is_some());
            prop_assert_eq!(lhs_eid.is_some(), lhs_late_seq > 0);
            prop_assert_eq!(rhs_eid.is_some(), rhs_late_seq > 0);
            if let (Some(mut lhs), Some(mut rhs)) = (lhs_base, rhs_base) {
                if let Some(eid) = lhs_eid {
                    drop(lhs.late_notifications.insert(JobId::const_new::<1>(), vec![eid]));
                }
                if let Some(eid) = rhs_eid {
                    drop(rhs.late_notifications.insert(JobId::const_new::<1>(), vec![eid]));
                }
                let expected = if lhs_late_seq == rhs_late_seq {
                    Ok(())
                } else {
                    Err(OracleError::StateMismatch { field: "late_notifications" })
                };
                prop_assert_eq!(check_fingerprint_match(&lhs, &rhs), expected);
            }
        }

        #[test]
        fn detects_run_salt_highest_revision_and_session_late_count_mismatches(
            lhs_salt in proptest::option::of(1u64..=100),
            rhs_salt in proptest::option::of(1u64..=100),
            lhs_rev in 1u64..=8,
            rhs_rev in 1u64..=8,
            lhs_late_count in 0u16..=8,
            rhs_late_count in 0u16..=8,
        ) {
            let lhs_base = build_fingerprint(0, false, false, 0, 0);
            let rhs_base = build_fingerprint(0, false, false, 0, 0);
            prop_assert!(lhs_base.is_some());
            prop_assert!(rhs_base.is_some());
            if let (Some(mut lhs), Some(mut rhs)) = (lhs_base, rhs_base) {
                lhs.run_salt = lhs_salt
                    .and_then(core::num::NonZeroU64::new)
                    .and_then(|s| SessionRunSalt::try_new(s).ok());
                rhs.run_salt = rhs_salt
                    .and_then(core::num::NonZeroU64::new)
                    .and_then(|s| SessionRunSalt::try_new(s).ok());
                if let (Some(lr), Some(rr), Ok(lc), Ok(rc)) = (
                    RevisionId::try_from_u64(lhs_rev),
                    RevisionId::try_from_u64(rhs_rev),
                    SessionLateNotificationCount::try_new(lhs_late_count),
                    SessionLateNotificationCount::try_new(rhs_late_count),
                ) {
                    lhs.highest_revision = lr;
                    rhs.highest_revision = rr;
                    lhs.session_late_notification_count = lc;
                    rhs.session_late_notification_count = rc;
                    let expected = if lhs.run_salt != rhs.run_salt {
                        Err(OracleError::StateMismatch { field: "run_salt" })
                    } else if lhs.highest_revision != rhs.highest_revision {
                        Err(OracleError::StateMismatch { field: "highest_revision" })
                    } else if lhs.session_late_notification_count
                        != rhs.session_late_notification_count
                    {
                        Err(OracleError::StateMismatch {
                            field: "session_late_notification_count",
                        })
                    } else {
                        Ok(())
                    };
                    prop_assert_eq!(check_fingerprint_match(&lhs, &rhs), expected);
                }
            }
        }
    }
}

mod verify_replay_confluence {
    use super::*;

    proptest! {
        #[test]
        fn any_seed_preserves_fork_join_confluence(seed in any::<u64>()) {
            let wf = fan_out_join(
                CapabilityId::const_new::<1>(),
                vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
                CapabilityId::const_new::<4>(),
            );
            if let Ok(workflow) = wf {
                let ctx = ContextId::const_new::<1>();
                let tag = GuardTag::const_new::<1>();
                let mut st = ExecutionState::new();
                let steps = [
                    (1, 1, Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow,
                        initial_context_id: ctx,
                        entry_outcome: tag, run_salt: None,
                    }),
                    (1, 2, Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<1>(),
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    }),
                    (1, 3, Command::SubmitJob { job: JobId::const_new::<1>() , deadline_epoch_ms: None, producer_descriptor_id: None }),
                    (2, 1, Command::MarkRunning { job: JobId::const_new::<1>() }),
                    (2, 2, Command::ReportSuccess {
                        job: JobId::const_new::<1>(),
                        outcome: tag,
                        output_context_id: ctx,
                        proposed_expansion: None,
                    }),
                    (1, 4, Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<2>(),
                        transition: TransitionId::const_new::<2>(),
                        selected_indices: vec![0],
                    }),
                    (1, 5, Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<3>(),
                        transition: TransitionId::const_new::<3>(),
                        selected_indices: vec![0],
                    }),
                ];
                for (p, s, cmd) in steps {
                    if let Ok(eid) = EventId::try_new(p, s) {
                        drop(st.apply(Proposal::new(eid, cmd)));
                    }
                }
                prop_assert_eq!(check_step_invariants(&st.view(), Capacity::const_new::<2>()), Ok(()));
                let snapshot = EventLogSnapshot {
                    accepted: st.view().event_log().accepted().to_vec(),
                    rejected: Vec::new(),
                };
                let report = verify_replay_confluence(&snapshot, seed, 6);
                prop_assert!(report.is_ok());
                if let Ok(rep) = report {
                    prop_assert_eq!(rep.trials_passed, 6);
                }
            }
        }
    }
}

mod invariant_oracle {
    use super::*;

    mod verify_replay_confluence_with_contexts {
        use symbiote_context::ContextStore;
        use symbiote_kernel::KernelError;

        use crate::{InvariantOracle, OracleError, SimSeed};

        use super::*;

        proptest! {
            #[test]
            fn preserves_seed_and_nonzero_trial_count_across_seeds(
                seed in any::<u64>(),
                trials in 1usize..=8,
                include_context in any::<bool>(),
                inject_overlap in any::<bool>(),
                overlap_idx in 0usize..7,
            ) {
                let Ok(workflow) = fan_out_join(
                    CapabilityId::const_new::<1>(),
                    vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
                    CapabilityId::const_new::<4>(),
                ) else {
                    return Err(TestCaseError::fail("failed to build fork_join workflow"));
                };
                let mut store = ContextStore::<String>::new();
                let Ok(ctx) = store.intern(symbiote_context::Context::empty()) else {
                    return Err(TestCaseError::fail("failed to intern empty context"));
                };
                let tag = GuardTag::const_new::<1>();
                let mut st = ExecutionState::new();
                let steps = [
                    (1, 1, Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow,
                        initial_context_id: ctx,
                        entry_outcome: tag,
                        run_salt: None,
                    }),
                    (1, 2, Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<1>(),
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    }),
                    (1, 3, Command::SubmitJob {
                        job: JobId::const_new::<1>(),
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    }),
                    (2, 1, Command::MarkRunning { job: JobId::const_new::<1>() }),
                    (2, 2, Command::ReportSuccess {
                        job: JobId::const_new::<1>(),
                        outcome: tag,
                        output_context_id: ctx,
                        proposed_expansion: None,
                    }),
                    (1, 4, Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<2>(),
                        transition: TransitionId::const_new::<2>(),
                        selected_indices: vec![0],
                    }),
                    (1, 5, Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: JobId::const_new::<3>(),
                        transition: TransitionId::const_new::<3>(),
                        selected_indices: vec![0],
                    }),
                ];
                for (p, s, cmd) in steps {
                    let Ok(eid) = EventId::try_new(p, s) else {
                        return Err(TestCaseError::fail("invalid EventId"));
                    };
                    prop_assert!(st.apply_with_contexts(Proposal::new(eid, cmd), &store).is_ok());
                }
                let accepted = st.view().event_log().accepted().to_vec();
                let expected_overlap = accepted[overlap_idx].id();
                let snapshot = EventLogSnapshot {
                    accepted,
                    rejected: if inject_overlap { vec![expected_overlap] } else { Vec::new() },
                };
                let probe_store = if include_context { store } else { ContextStore::new() };
                let report = InvariantOracle::verify_replay_confluence_with_contexts(
                    &snapshot,
                    &probe_store,
                    seed,
                    trials,
                );
                if inject_overlap {
                    prop_assert_eq!(report, Err(OracleError::AcceptedRejectedOverlap(expected_overlap)));
                } else if include_context {
                    let Ok(rep) = report else {
                        return Err(TestCaseError::fail(format!(
                            "expected Ok confluence report, got {report:?}"
                        )));
                    };
                    prop_assert_eq!(rep.seed, SimSeed(seed));
                    prop_assert_eq!(rep.trials_passed, trials);
                    prop_assert_eq!(rep.accepted_events, snapshot.accepted.len());
                    prop_assert!(rep.distinct_linearizations >= 1);
                } else {
                    prop_assert_eq!(
                        report,
                        Err(OracleError::ReplayFailed(KernelError::MissingContext(ctx)))
                    );
                }
            }
        }
    }
}

mod verify_replay_confluence_with_contexts {
    use symbiote_context::ContextStore;
    use symbiote_kernel::KernelError;

    use crate::{OracleError, SimSeed, verify_replay_confluence_with_contexts};

    use super::*;

    proptest! {
        #[test]
        fn executes_requested_trials_with_contexts_and_rejects_missing_store(
            seed in any::<u64>(),
            trials in 1usize..=8,
            include_context in any::<bool>(),
            inject_overlap in any::<bool>(),
            overlap_idx in 0usize..7,
        ) {
            let Ok(workflow) = fan_out_join(
                CapabilityId::const_new::<1>(),
                vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
                CapabilityId::const_new::<4>(),
            ) else {
                return Err(TestCaseError::fail("failed to build fork_join workflow"));
            };
            let mut store = ContextStore::<String>::new();
            let Ok(ctx) = store.intern(symbiote_context::Context::empty()) else {
                return Err(TestCaseError::fail("failed to intern empty context"));
            };
            let tag = GuardTag::const_new::<1>();
            let mut st = ExecutionState::new();
            let steps = [
                (1, 1, Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow,
                    initial_context_id: ctx,
                    entry_outcome: tag,
                    run_salt: None,
                }),
                (1, 2, Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: JobId::const_new::<1>(),
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                }),
                (1, 3, Command::SubmitJob {
                    job: JobId::const_new::<1>(),
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                }),
                (2, 1, Command::MarkRunning { job: JobId::const_new::<1>() }),
                (2, 2, Command::ReportSuccess {
                    job: JobId::const_new::<1>(),
                    outcome: tag,
                    output_context_id: ctx,
                    proposed_expansion: None,
                }),
                (1, 4, Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: JobId::const_new::<2>(),
                    transition: TransitionId::const_new::<2>(),
                    selected_indices: vec![0],
                }),
                (1, 5, Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: JobId::const_new::<3>(),
                    transition: TransitionId::const_new::<3>(),
                    selected_indices: vec![0],
                }),
            ];
            for (p, s, cmd) in steps {
                let Ok(eid) = EventId::try_new(p, s) else {
                    return Err(TestCaseError::fail("invalid EventId"));
                };
                prop_assert!(st.apply_with_contexts(Proposal::new(eid, cmd), &store).is_ok());
            }
            let accepted = st.view().event_log().accepted().to_vec();
            let expected_overlap = accepted[overlap_idx].id();
            let snapshot = EventLogSnapshot {
                accepted,
                rejected: if inject_overlap { vec![expected_overlap] } else { Vec::new() },
            };
            let probe_store = if include_context { store } else { ContextStore::new() };
            let report =
                verify_replay_confluence_with_contexts(&snapshot, &probe_store, seed, trials);
            if inject_overlap {
                prop_assert_eq!(report, Err(OracleError::AcceptedRejectedOverlap(expected_overlap)));
            } else if include_context {
                let Ok(rep) = report else {
                    return Err(TestCaseError::fail(format!(
                        "expected Ok confluence report, got {report:?}"
                    )));
                };
                prop_assert_eq!(rep.seed, SimSeed(seed));
                prop_assert_eq!(rep.trials_passed, trials);
                prop_assert_eq!(rep.accepted_events, snapshot.accepted.len());
                prop_assert!(rep.distinct_linearizations >= 1);
            } else {
                prop_assert_eq!(
                    report,
                    Err(OracleError::ReplayFailed(KernelError::MissingContext(ctx)))
                );
            }
        }
    }
}

mod check_store_parity {
    use std::collections::{BTreeMap, BTreeSet};

    use symbiote_atlas::sequence;
    use symbiote_event_log::{Accepted, EventId};
    use symbiote_kernel::{ExecutionState, Fact};
    use symbiote_runtime::{
        AcceptedReportMetadata, EventLogSnapshot, EventLogStore, JobReportCursor, JobReportSeq,
        StoreError, WorkerReportDigest,
    };

    use super::super::check_store_parity;
    use super::*;

    struct SnapshotStub {
        snapshot: EventLogSnapshot,
        metadata: BTreeMap<EventId, AcceptedReportMetadata>,
        cursors: BTreeMap<JobId, JobReportCursor>,
    }

    impl EventLogStore for SnapshotStub {
        fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
            Ok(self.snapshot.clone())
        }

        fn persist_accepted(&mut self, _event: &Accepted<Fact>) -> Result<(), StoreError> {
            Ok(())
        }

        fn accepted_report_metadata(&self, event_id: EventId) -> Option<AcceptedReportMetadata> {
            self.metadata.get(&event_id).cloned()
        }

        fn persist_rejected(&mut self, _id: EventId, _reason: &str) -> Result<(), StoreError> {
            Ok(())
        }

        fn job_report_cursors(&self) -> BTreeMap<JobId, JobReportCursor> {
            self.cursors.clone()
        }
    }

    proptest! {
        #[test]
        fn passes_iff_rejected_ids_are_unique_and_equal_live_set(
            live_seqs in prop::collection::vec(1u64..=16, 0..=8),
            snap_seqs in prop::collection::vec(1u64..=16, 0..=8),
        ) {
            let mut state = ExecutionState::new();
            let mut live_set = BTreeSet::new();
            for seq in live_seqs {
                if let Ok(id) = EventId::try_new(2, seq) {
                    let _ = live_set.insert(id);
                    let _ = state.restore_rejected(id);
                }
            }
            let snap_rejected: Vec<EventId> = snap_seqs
                .into_iter()
                .filter_map(|seq| EventId::try_new(2, seq).ok())
                .collect();
            let snap_set: BTreeSet<EventId> = snap_rejected.iter().copied().collect();
            let no_dups = snap_set.len() == snap_rejected.len();
            let store = SnapshotStub {
                snapshot: EventLogSnapshot {
                    accepted: Vec::new(),
                    rejected: snap_rejected,
                },
                metadata: BTreeMap::new(),
                cursors: BTreeMap::new(),
            };
            prop_assert_eq!(
                check_store_parity(&state.view(), &store).is_ok(),
                no_dups && snap_set == live_set
            );
        }

        #[test]
        fn enforces_worker_report_metadata_and_monotonic_cursor_bounds(
            include_metadata in any::<bool>(),
            meta_cursor_raw in 2u64..=6,
            persisted_cursor_raw in 1u64..=7,
        ) {
            let Ok(wf) = sequence(vec![CapabilityId::const_new::<1>()]) else {
                return Err(TestCaseError::fail("failed to build workflow"));
            };
            let j1 = JobId::const_new::<1>();
            let mut state = ExecutionState::new();
            let steps = [
                (1u16, 1u64, Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: ContextId::const_new::<1>(),
                    entry_outcome: GuardTag::const_new::<1>(),
                    run_salt: None,
                }),
                (1, 2, Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: j1,
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                }),
                (1, 3, Command::SubmitJob {
                    job: j1,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                }),
                (2, 1, Command::MarkRunning { job: j1 }),
            ];
            for (p, s, cmd) in steps {
                let Ok(eid) = EventId::try_new(p, s) else {
                    return Err(TestCaseError::fail("invalid EventId"));
                };
                prop_assert!(state.apply(Proposal::new(eid, cmd)).is_ok());
            }
            let Ok(worker_ev) = EventId::try_new(2, 1) else {
                return Err(TestCaseError::fail("invalid worker EventId"));
            };
            let Some(meta_seq) = JobReportSeq::try_from_u64(meta_cursor_raw) else {
                return Err(TestCaseError::fail("invalid meta seq"));
            };
            let Some(persisted_seq) = JobReportSeq::try_from_u64(persisted_cursor_raw) else {
                return Err(TestCaseError::fail("invalid persisted seq"));
            };
            let mut metadata = BTreeMap::new();
            if include_metadata {
                drop(metadata.insert(
                    worker_ev,
                    AcceptedReportMetadata {
                        report_digest: Some(WorkerReportDigest::from_u128(1)),
                        expansion_identity: None,
                        resolved_pattern: None,
                        succeeded_outcome: None,
                        job_report_cursor: Some((j1, JobReportCursor::Next(meta_seq))),
                    },
                ));
            }
            let mut cursors = BTreeMap::new();
            let _ = cursors.insert(j1, JobReportCursor::Next(persisted_seq));
            let store = SnapshotStub {
                snapshot: EventLogSnapshot {
                    accepted: state.view().event_log().accepted().to_vec(),
                    rejected: Vec::new(),
                },
                metadata,
                cursors,
            };
            let expected_ok =
                include_metadata && persisted_cursor_raw >= meta_cursor_raw && persisted_cursor_raw >= 2;
            prop_assert_eq!(check_store_parity(&state.view(), &store).is_ok(), expected_ok);
        }
    }
}

mod check_ranked_prefix {
    use symbiote_scheduler::{
        CapabilityPriorityRanker, CausalFifoRanker, SchedulerPolicy, SessionDisposition,
        plan_submissions,
    };

    use super::*;
    use crate::oracle::check_ranked_prefix;

    proptest! {
        #[test]
        fn planned_selection_always_passes_check_ranked_prefix_for_any_capacity(
            cap_raw in 1usize..=8,
            use_cap_ranker in any::<bool>(),
        ) {
            let Some(cap) = Capacity::try_from_usize(cap_raw) else {
                return Err(TestCaseError::fail(format!("invalid test Capacity({cap_raw})")));
            };
            if let Ok(wf) = fan_out_join(
                CapabilityId::const_new::<1>(),
                vec![
                    CapabilityId::const_new::<40>(),
                    CapabilityId::const_new::<10>(),
                    CapabilityId::const_new::<25>(),
                ],
                CapabilityId::const_new::<50>(),
            ) {
                let mut state = ExecutionState::new();
                if let Ok(e1) = EventId::try_new(1, 1) {
                    drop(state.apply(Proposal::new(
                        e1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: ContextId::const_new::<1>(),
                            entry_outcome: GuardTag::const_new::<1>(), run_salt: None,
                        },
                    )));
                }
                if let Some(split) = state.view().ready_atomic_transitions().first().cloned()
                    && let (Ok(e2), Ok(e3), Ok(e4), Ok(e5)) = (
                        EventId::try_new(1, 2),
                        EventId::try_new(1, 3),
                        EventId::try_new(1, 4),
                        EventId::try_new(1, 5),
                    )
                {
                    drop(state.apply(Proposal::new(
                        e2,
                        Command::CreateJob {
                            job: JobId::const_new::<1>(),
                            scope: split.scope,
                            transition: split.transition,
                            selected_indices: split.selected_indices,
                        },
                    )));
                    drop(state.apply(Proposal::new(
                        e3,
                        Command::SubmitJob { job: JobId::const_new::<1>() , deadline_epoch_ms: None, producer_descriptor_id: None },
                    )));
                    drop(state.apply(Proposal::new(
                        e4,
                        Command::MarkRunning { job: JobId::const_new::<1>() },
                    )));
                    drop(state.apply(Proposal::new(
                        e5,
                        Command::ReportSuccess {
                            job: JobId::const_new::<1>(),
                            outcome: GuardTag::const_new::<1>(),
                            output_context_id: ContextId::const_new::<2>(),
                            proposed_expansion: None,
                        },
                    )));
                }
                let ready = state.view().ready_atomic_transitions();
                for (idx, item) in ready.into_iter().enumerate() {
                    if let (Ok(eid), Some(jid)) = (
                        EventId::try_new(1, 10 + idx as u64),
                        JobId::try_from_u64(2 + idx as u64),
                    ) {
                        drop(state.apply(Proposal::new(
                            eid,
                            Command::CreateJob {
                                job: jid,
                                scope: item.scope,
                                transition: item.transition,
                                selected_indices: item.selected_indices,
                            },
                        )));
                    }
                }
                if use_cap_ranker {
                    let policy = SchedulerPolicy::new(cap, CapabilityPriorityRanker);
                    if let SessionDisposition::Selected(batch) =
                        plan_submissions(&state.view(), &policy)
                    {
                        prop_assert_eq!(
                            check_ranked_prefix(&state.view(), &policy, &batch),
                            Ok(())
                        );
                        if batch.len() >= 2 {
                            let mut reversed = batch.to_vec();
                            reversed.reverse();
                            prop_assert!(
                                check_ranked_prefix(&state.view(), &policy, &reversed).is_err()
                            );
                        }
                        if cap_raw < 3 {
                            let over_cap = vec![
                                JobId::const_new::<3>(),
                                JobId::const_new::<4>(),
                                JobId::const_new::<2>(),
                            ];
                            prop_assert!(
                                check_ranked_prefix(&state.view(), &policy, &over_cap).is_err()
                            );
                        }
                    }
                } else {
                    let policy = SchedulerPolicy::new(cap, CausalFifoRanker);
                    if let SessionDisposition::Selected(batch) =
                        plan_submissions(&state.view(), &policy)
                    {
                        prop_assert_eq!(
                            check_ranked_prefix(&state.view(), &policy, &batch),
                            Ok(())
                        );
                        if batch.len() >= 2 {
                            let mut reversed = batch.to_vec();
                            reversed.reverse();
                            prop_assert!(
                                check_ranked_prefix(&state.view(), &policy, &reversed).is_err()
                            );
                        }
                        if cap_raw < 3 {
                            let over_cap = vec![
                                JobId::const_new::<2>(),
                                JobId::const_new::<3>(),
                                JobId::const_new::<4>(),
                            ];
                            prop_assert!(
                                check_ranked_prefix(&state.view(), &policy, &over_cap).is_err()
                            );
                        }
                    }
                }
            }
        }
    }
}

mod check_session_context_invariants {
    use symbiote_atlas::sequence;
    use symbiote_context::ContextId;
    use symbiote_event_log::{EventId, Proposal};
    use symbiote_kernel::{CapabilityId, Command, ExecutionState, SessionId};
    use symbiote_petri::GuardTag;

    use super::*;
    use crate::check_session_context_invariants;

    proptest! {
        #[test]
        fn holds_for_any_number_of_started_sessions(session_count in 0usize..=6) {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let g = GuardTag::const_new::<1>();
                let mut state = ExecutionState::new();
                for idx in 1..=session_count {
                    let raw = u64::try_from(idx).ok()?;
                    drop(
                        state
                            .apply(Proposal::new(
                                EventId::try_new(1, raw).ok()?,
                                Command::StartSession {
                                    session: SessionId::try_from_u64(raw)?,
                                    workflow: wf.clone(),
                                    initial_context_id: ContextId::try_from_u64(raw)?,
                                    entry_outcome: g,
                                    run_salt: None,
                                },
                            ))
                            .ok()?,
                    );
                }
                assert_eq!(check_session_context_invariants(state.view()), Ok(()));
                if session_count >= 2 {
                    let j1 = JobId::const_new::<1>();
                    let j2 = JobId::const_new::<2>();
                    let exp_wf = sequence(vec![CapabilityId::const_new::<9>()]).ok()?;
                    let base = u64::try_from(session_count).ok()?;
                    let steps = [
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j1,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j2,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                        Command::MarkRunning { job: j1 },
                        Command::ReportSuccess {
                            job: j1,
                            outcome: g,
                            output_context_id: ContextId::const_new::<1>(),
                            proposed_expansion: Some(exp_wf.clone()),
                        },
                        Command::SubmitJob {
                            job: j2,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                        Command::MarkRunning { job: j2 },
                        Command::ReportSuccess {
                            job: j2,
                            outcome: g,
                            output_context_id: ContextId::const_new::<2>(),
                            proposed_expansion: Some(exp_wf),
                        },
                        Command::AdmitSplice {
                            scope: ROOT_SCOPE_ID,
                            source_result_event: EventId::try_new(1, base + 5).ok()?,
                            new_revision: symbiote_kernel::RevisionId::const_new::<2>(),
                        },
                        Command::AdmitSplice {
                            scope: ROOT_SCOPE_ID,
                            source_result_event: EventId::try_new(1, base + 8).ok()?,
                            new_revision: symbiote_kernel::RevisionId::const_new::<3>(),
                        },
                    ];
                    for (idx, cmd) in steps.into_iter().enumerate() {
                        let seq = base + u64::try_from(idx + 1).ok()?;
                        drop(state.apply(Proposal::new(EventId::try_new(1, seq).ok()?, cmd)).ok()?);
                        assert_eq!(check_session_context_invariants(state.view()), Ok(()));
                    }
                }
                Some(())
            })();
            prop_assert_eq!(checked, Some(()));
        }
    }
}
