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

mod comprehensive_oracle_invariants {
    use std::collections::BTreeMap;

    use symbiote_atlas::{InMemoryPatternCatalog, PatternId, PatternVersion, sequence};
    use symbiote_context::{Context, ContextId, ContextStore};
    use symbiote_event_log::{Accepted, CausalDepth, EventId, EventLog, Proposal};
    use symbiote_kernel::{
        ArtifactDigest, CapabilityId, Command, CoordinatorSteeringState, CreatedJobSummary,
        ExecutionState, Fact, FailureKind, INITIAL_REVISION_ID, JobId, JobLifecycle, JobPhase,
        JobRecord, KernelError, KernelToken, ROOT_SCOPE_ID, ReadyTransition, RetrySafetyEvidence,
        RetryWitnessId, RevisionId, ScopeDrainState, ScopeInstanceId, ScopeOutputState,
        ScopeRollup, SessionId, SessionLateNotificationCount, SessionRecord, SessionRunSalt,
        SessionStatus, SpliceAdmissibility, SteeringGuidance, UnmatchedDataToken,
    };
    use symbiote_petri::{GuardTag, Marking, PlaceId, PortKind, TransitionId};
    use symbiote_runtime::{
        AcceptedReportMetadata, ArtifactLookup, ArtifactStatus, ArtifactStore, ArtifactStoreError,
        Coordinator, DeterministicEnv, DispatchedJob, EventLogSnapshot, EventLogStore,
        ExpansionProposalIdentity, InMemoryEventLogStore, JobReportCursor, JobReportSeq,
        ProducerDescriptor, ProducerProvenance, ProviderName, StoreError, StoreIoErrorKind,
        StoreIoOp, TickOutcome, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport,
        WorkerReportDigest, WorkerRetentionState,
    };
    use symbiote_scheduler::{
        CapabilityPriorityRanker, Capacity, CausalFifoRanker, SchedulerPolicy,
    };

    use super::super::{
        EnospcProbeOutcome, FactDerivedProjection, FaultFiredCounts, FaultFiredFloor,
        InvariantOracle, OracleError, SessionContextAudit, SimulatedCrash, StateFingerprint,
        check_cancel_lineage_facts, check_exact_redacted_format, check_fingerprint_match,
        check_last_submission_ranked_prefix, check_min_faults_fired, check_no_partial_secret_echo,
        check_no_stranded_jobs, check_scoped_paths_not_created, check_splice_isolation,
        check_splice_isolation_facts, check_step_invariants, check_store_parity,
        check_view_projection_parity, check_worker_clean_on_completion,
        check_worker_ownership_on_completion, classify_process_group_probe_exit,
        collect_absent_relative_paths, is_enospc_store_error, panic_payload_text,
        run_until_simulated_crash, simulate_crash, verify_context_entries_bijection,
        verify_enospc_probe_outcome, verify_producer_artifact, verify_producer_provenance,
        verify_replay_confluence, verify_session_context_audit, verify_submitted_record,
        verify_view_projection_against_facts,
    };
    use super::*;
    use crate::fault::{FaultProfile, Percent};
    use crate::ports::SimArtifactStore;
    use crate::rng::SimSeed;
    use crate::worker::{CapabilityBehavior, SimWorker};

    struct OwnershipStub {
        owned_job: Option<JobId>,
        retaining: bool,
    }

    impl WorkerPort<String> for OwnershipStub {
        fn producer_provenance(&self, _job: &DispatchedJob<String>) -> ProducerProvenance {
            ProducerProvenance::Synthetic
        }
        fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
            Ok(())
        }
        fn send_cancel(&mut self, _job: JobId, _signal: symbiote_runtime::CancelSignal) {}
        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            None
        }
        fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
            None
        }
        fn poll_sequenced_report(
            &mut self,
        ) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
            None
        }
        fn acknowledge_report(&mut self, _job: JobId) {}
        fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
            None
        }
        fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
            None
        }
        fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
            if self.owned_job == Some(job) {
                WorkerJobOwnership::Owned
            } else {
                WorkerJobOwnership::Unknown
            }
        }
        fn next_job_deadline(
            &self,
            _target: symbiote_runtime::JobDeadlineTarget,
        ) -> Option<symbiote_kernel::EpochMillis> {
            None
        }
        fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
            None
        }
        fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
            None
        }
        fn retention_state(&self) -> WorkerRetentionState {
            if self.retaining {
                WorkerRetentionState::RetainingWork
            } else {
                WorkerRetentionState::Clean
            }
        }
        fn verify_session_binding(
            &self,
            expected: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            symbiote_runtime::verify_worker_session_binding(
                self.session_binding(),
                self.retention_state(),
                expected,
            )
        }
        fn bind_session(
            &mut self,
            _binding: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }
        fn session_initial_context(&self) -> Option<&Context<String>> {
            None
        }
        fn verify_session_binding_with_context(
            &self,
            expected: symbiote_runtime::SessionBinding,
            _expected_initial_context: &Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.verify_session_binding(expected)
        }
        fn bind_session_with_context(
            &mut self,
            binding: symbiote_runtime::SessionBinding,
            _initial_context: &Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.bind_session(binding)
        }
        fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: JobReportCursor) {}
        fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[SteeringGuidance]) {}
    }

    struct ConfigurableStore {
        snapshot: Result<EventLogSnapshot, StoreError>,
        metadata: BTreeMap<EventId, AcceptedReportMetadata>,
        cursors: BTreeMap<JobId, JobReportCursor>,
    }

    impl EventLogStore for ConfigurableStore {
        fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
            self.snapshot.clone()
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

    struct MapArtifacts(BTreeMap<ArtifactDigest, Vec<u8>>);

    impl ArtifactStore for MapArtifacts {
        fn put(&mut self, bytes: &[u8]) -> Result<ArtifactDigest, ArtifactStoreError> {
            let d = ArtifactDigest::from_bytes(bytes)
                .map_err(|_| ArtifactStoreError::Backend("oversized".to_owned()))?;
            drop(self.0.insert(d.clone(), bytes.to_vec()));
            Ok(d)
        }
        fn get(&self, digest: &ArtifactDigest) -> ArtifactLookup {
            self.0.get(digest).cloned().map_or(
                ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing),
                ArtifactLookup::Available,
            )
        }
    }

    fn apply_cmds(cmds: Vec<(u16, u64, Command)>) -> Option<ExecutionState> {
        cmds.into_iter().try_fold(ExecutionState::new(), |mut st, (p, s, cmd)| {
            EventId::try_new(p, s)
                .ok()
                .and_then(|eid| st.apply(Proposal::new(eid, cmd)).ok())
                .map(|_| st)
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn oracle_error_display_and_fingerprint_all_fields_fail_closed(seed in any::<u64>()) {
            // 1. All OracleError variants format non-emptily.
            if let Ok(eid) = EventId::try_new(1, 2) {
                let errs = [
                    OracleError::CapacityExceeded { admitted: 3, capacity: Capacity::const_new::<2>() },
                    OracleError::AcceptedRejectedOverlap(eid),
                    OracleError::ReplayFailed(KernelError::SessionNotStarted),
                    OracleError::StateMismatch { field: "admission_count" },
                    OracleError::StoreLoadFailed(StoreError::Io {
                        op: StoreIoOp::ReadFile,
                        kind: StoreIoErrorKind::Other,
                    }),
                    OracleError::StoreSnapshotMismatch { detail: "accepted" },
                    OracleError::RankedPrefixViolation { submitted: vec![JobId::const_new::<2>()] },
                    OracleError::ProducerProvenanceMismatch {
                        job: JobId::const_new::<3>(),
                        detail: "missing".to_owned(),
                    },
                    OracleError::SecretEchoDetected { output_index: 1 },
                    OracleError::WorkingDirMismatch {
                        expected: Some("/a".to_owned()),
                        observed: Some("/b".to_owned()),
                    },
                    OracleError::WorkerOwnershipViolation {
                        job: JobId::const_new::<3>(),
                        detail: "terminal_job_still_owned",
                    },
                    OracleError::StrandedJobDetected {
                        job: JobId::const_new::<4>(),
                        phase: JobPhase::InDoubt,
                    },
                    OracleError::InsufficientFaultsFired {
                        fault_class: "crashes",
                        observed: 0,
                        minimum: 1,
                    },
                ];
                for err in errs {
                    prop_assert_ne!(err.to_string(), "");
                }
            }

            // 2. Every field of StateFingerprint triggers its exact field name on mismatch.
            if let (Ok(eid), Ok(wf), Ok(g)) = (
                EventId::try_new(1, 1),
                sequence(vec![CapabilityId::const_new::<1>()]),
                SteeringGuidance::try_new("g".to_owned()),
            ) {
                let tok = KernelToken::new(eid, ContextId::const_new::<1>(), GuardTag::const_new::<1>());
                let base = StateFingerprint {
                    session_id: Some(SessionId::const_new::<1>()),
                    sessions: BTreeMap::new(),
                    context_owners: BTreeMap::new(),
                    run_salt: None,
                    highest_revision: INITIAL_REVISION_ID,
                    session_late_notification_count: SessionLateNotificationCount::ZERO,
                    admission_count: 0,
                    is_root_exited: false,
                    root_exit_tokens: Vec::new(),
                    scope_rollup: vec![ScopeRollup {
                        scope_id: ROOT_SCOPE_ID,
                        parent: None,
                        session_id: Some(SessionId::const_new::<1>()),
                        revision: INITIAL_REVISION_ID,
                        open_jobs: 0,
                        completed_jobs: 0,
                        output_state: ScopeOutputState::Pending,
                        drain_state: ScopeDrainState::Active,
                    }],
                    created_jobs: Vec::new(),
                    ready_atomic_transitions: Vec::new(),
                    ready_composite_entries: Vec::new(),
                    ready_composite_exits: Vec::new(),
                    pending_expansions: Vec::new(),
                    unmatched_guarded_tokens: Vec::new(),
                    scope_markings: BTreeMap::new(),
                    scope_workflows: BTreeMap::new(),
                    scope_continuations: BTreeMap::new(),
                    scope_continuation_markings: BTreeMap::new(),
                    jobs: BTreeMap::new(),
                    late_notifications: BTreeMap::new(),
                    retry_evidence_events: BTreeMap::new(),
                    current_retry_evidence: BTreeMap::new(),
                    steering_state: CoordinatorSteeringState::Running,
                    pending_guidance: Vec::new(),
                    session_pending_guidance: BTreeMap::new(),
                    job_consumed_guidance: BTreeMap::new(),
                };
                let ready = ReadyTransition {
                    session_id: SessionId::const_new::<1>(),
                    scope: ROOT_SCOPE_ID,
                    revision: INITIAL_REVISION_ID,
                    transition: TransitionId::const_new::<1>(),
                    selected_indices: vec![0],
                };
                let job_rec = JobRecord {
                    job_id: JobId::const_new::<1>(),
                    session_id: SessionId::const_new::<1>(),
                    scope: ROOT_SCOPE_ID,
                    revision: INITIAL_REVISION_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1>(),
                    lifecycle: JobLifecycle::Created,
                    input_tokens: Vec::new(),
                    causal_depth: CausalDepth::ZERO,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                };
                let rec1 = SessionRecord {
                    session_id: SessionId::const_new::<1>(),
                    status: SessionStatus::Active,
                    initial_context_id: ContextId::const_new::<1>(),
                    head: ContextId::const_new::<1>(),
                    start_event: eid,
                    run_salt: None,
                    steering_state: CoordinatorSteeringState::Running,
                    late_notification_count: SessionLateNotificationCount::ZERO,
                };
                let check = |field: &'static str, mut_fn: &dyn Fn(&mut StateFingerprint)| {
                    let mut m = base.clone();
                    mut_fn(&mut m);
                    check_fingerprint_match(&base, &m) == Err(OracleError::StateMismatch { field })
                };
                prop_assert!(check("session_id", &|fp| fp.session_id = None), "session_id");
                prop_assert!(
                    check("sessions", &|fp| {
                        let _ = fp.sessions.insert(SessionId::const_new::<1>(), rec1.clone());
                    }),
                    "sessions"
                );
                prop_assert!(
                    check("context_owners", &|fp| {
                        let _ = fp.context_owners.insert(ContextId::const_new::<1>(), SessionId::const_new::<1>());
                    }),
                    "context_owners"
                );
                prop_assert!(check("root_exit_tokens", &|fp| fp.root_exit_tokens.push(tok)), "root_exit_tokens");
                prop_assert!(check("scope_rollup", &|fp| fp.scope_rollup.clear()), "scope_rollup");
                prop_assert!(
                    check("created_jobs", &|fp| fp.created_jobs.push(CreatedJobSummary {
                        job_id: JobId::const_new::<1>(),
                        session_id: SessionId::const_new::<1>(),
                        scope: ROOT_SCOPE_ID,
                        revision: INITIAL_REVISION_ID,
                        transition: TransitionId::const_new::<1>(),
                        capability: CapabilityId::const_new::<1>(),
                        causal_depth: CausalDepth::ZERO,
                    })),
                    "created_jobs"
                );
                prop_assert!(check("ready_atomic_transitions", &|fp| fp.ready_atomic_transitions.push(ready.clone())), "ready_atomic");
                prop_assert!(check("ready_composite_entries", &|fp| fp.ready_composite_entries.push(ready.clone())), "ready_comp_entry");
                prop_assert!(check("ready_composite_exits", &|fp| fp.ready_composite_exits.push((ScopeInstanceId::const_new::<2>(), 0))), "ready_comp_exit");
                prop_assert!(check("pending_expansions", &|fp| fp.pending_expansions.push((ROOT_SCOPE_ID, eid, Some(SpliceAdmissibility::Admissible)))), "pending_exp");
                prop_assert!(
                    check("unmatched_guarded_tokens", &|fp| fp.unmatched_guarded_tokens.push(UnmatchedDataToken {
                        session_id: SessionId::const_new::<1>(),
                        scope: ROOT_SCOPE_ID,
                        place: PlaceId::const_new::<1>(),
                        token_index: 0,
                        token: tok,
                    })),
                    "unmatched_guarded"
                );
                prop_assert!(
                    check("scope_markings", &|fp| {
                        drop(fp.scope_markings.insert(ROOT_SCOPE_ID, Marking::with_token(PlaceId::const_new::<1>(), tok)));
                    }),
                    "scope_markings"
                );
                prop_assert!(
                    check("scope_workflows", &|fp| {
                        drop(fp.scope_workflows.insert(ROOT_SCOPE_ID, wf.clone()));
                    }),
                    "scope_workflows"
                );
                prop_assert!(
                    check("jobs", &|fp| {
                        drop(fp.jobs.insert(JobId::const_new::<1>(), job_rec.clone()));
                    }),
                    "jobs"
                );
                prop_assert!(
                    check("retry_evidence_events", &|fp| {
                        let mut inner = BTreeMap::new();
                        let _ = inner.insert(eid, RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()));
                        drop(fp.retry_evidence_events.insert(JobId::const_new::<1>(), inner));
                    }),
                    "retry_evidence_events"
                );
                prop_assert!(
                    check("current_retry_evidence", &|fp| {
                        let mut inner = BTreeMap::new();
                        let _ = inner.insert(eid, RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()));
                        drop(fp.current_retry_evidence.insert(JobId::const_new::<1>(), inner));
                    }),
                    "current_retry_evidence"
                );
                prop_assert!(check("steering_state", &|fp| fp.steering_state = CoordinatorSteeringState::Paused), "steering_state");
                prop_assert!(check("pending_guidance", &|fp| fp.pending_guidance.push(g.clone())), "pending_guidance");
                prop_assert!(
                    check("session_pending_guidance", &|fp| {
                        drop(fp.session_pending_guidance.insert(SessionId::const_new::<1>(), vec![g.clone()]));
                    }),
                    "session_pending_guidance"
                );
                prop_assert!(
                    check("job_consumed_guidance", &|fp| {
                        drop(fp.job_consumed_guidance.insert(JobId::const_new::<1>(), vec![g.clone()]));
                    }),
                    "job_consumed_guidance"
                );
            }

            // 3. Crash sentinel, panic payload rendering, redaction, partial secret echo, ENOSPC, PGID probe, scoped paths, and FaultFiredFloor.
            prop_assert_eq!(run_until_simulated_crash(|| seed), Ok(seed));
            let crashed = run_until_simulated_crash(|| -> u64 { simulate_crash() });
            prop_assert!(crashed.is_err());
            if let Err(tok) = crashed {
                let copy: SimulatedCrash = tok;
                prop_assert_eq!(tok, copy);
                prop_assert_ne!(format!("{tok:?}"), "");
            }
            let p_str = std::panic::catch_unwind(|| {
                run_until_simulated_crash(|| -> u8 { std::panic::resume_unwind(Box::new("str-bug")) })
            });
            prop_assert_eq!(p_str.map_err(|p| panic_payload_text(&*p)), Err("str-bug".to_owned()));
            let p_string = std::panic::catch_unwind(|| {
                run_until_simulated_crash(|| -> u8 { std::panic::resume_unwind(Box::new(format!("s-{seed}"))) })
            });
            prop_assert_eq!(p_string.map_err(|p| panic_payload_text(&*p)), Err(format!("s-{seed}")));
            let p_other = std::panic::catch_unwind(|| {
                run_until_simulated_crash(|| -> u8 { std::panic::resume_unwind(Box::new(7u32)) })
            });
            prop_assert_eq!(
                p_other.map_err(|p| panic_payload_text(&*p)),
                Err("non-string panic payload".to_owned())
            );

            prop_assert_eq!(check_no_partial_secret_echo(&["clean"], &["sk-live-secret", "ab"], 6), Ok(()));
            prop_assert_eq!(check_no_partial_secret_echo(&["sk-liv"], &["sk-live-secret"], 0), Ok(()));
            prop_assert_eq!(
                check_no_partial_secret_echo(&["full: sk-live-secret"], &["sk-live-secret"], 6),
                Err(OracleError::SecretEchoDetected { output_index: 0 })
            );
            prop_assert_eq!(
                check_exact_redacted_format("<r>", "D(<r>)", "<r>", "D(<r>)"),
                Ok(())
            );
            prop_assert_eq!(
                check_exact_redacted_format("bad", "D(<r>)", "<r>", "D(<r>)"),
                Err(OracleError::SecretEchoDetected { output_index: 0 })
            );
            prop_assert_eq!(
                check_exact_redacted_format("<r>", "bad", "<r>", "D(<r>)"),
                Err(OracleError::SecretEchoDetected { output_index: 1 })
            );

            let storage_full =
                StoreError::Io { op: StoreIoOp::WriteFile, kind: StoreIoErrorKind::StorageFull };
            let perm_err =
                StoreError::Io { op: StoreIoOp::WriteFile, kind: StoreIoErrorKind::PermissionDenied };
            prop_assert!(is_enospc_store_error(&storage_full));
            prop_assert!(!is_enospc_store_error(&perm_err));
            prop_assert!(!is_enospc_store_error(&StoreError::LockHeld));
            let ok_enospc = EnospcProbeOutcome {
                full_disk_write: Err(storage_full),
                no_leftover_files: true,
                retry_after_free_ok: true,
                reopen_parity_ok: true,
            };
            prop_assert_eq!(verify_enospc_probe_outcome(ok_enospc), Ok(()));
            let e_ok = verify_enospc_probe_outcome(EnospcProbeOutcome { full_disk_write: Ok(()), ..ok_enospc });
            prop_assert!(e_ok.is_err());
            let e_perm = verify_enospc_probe_outcome(EnospcProbeOutcome { full_disk_write: Err(perm_err), ..ok_enospc });
            prop_assert!(e_perm.is_err());
            let e_left = verify_enospc_probe_outcome(EnospcProbeOutcome { no_leftover_files: false, ..ok_enospc });
            prop_assert!(e_left.is_err());
            let e_retry = verify_enospc_probe_outcome(EnospcProbeOutcome { retry_after_free_ok: false, ..ok_enospc });
            prop_assert!(e_retry.is_err());
            let e_reopen = verify_enospc_probe_outcome(EnospcProbeOutcome { reopen_parity_ok: false, ..ok_enospc });
            prop_assert!(e_reopen.is_err());

            prop_assert_eq!(
                classify_process_group_probe_exit(None),
                Err(OracleError::StateMismatch { field: "process_group_probe_error" })
            );
            #[cfg(all(feature = "adapters", unix))]
            {
                use core::time::Duration;
                use super::super::{
                    ProcessGroupProbeStatus, probe_process_group_alive,
                    probe_process_group_alive_with_timeout,
                };
                prop_assert_eq!(
                    probe_process_group_alive("/nonexistent-symbiote-probe-shell", 0),
                    Err(OracleError::StateMismatch { field: "process_group_probe_spawn" })
                );
                prop_assert_eq!(probe_process_group_alive("/bin/sh", 0), Ok(ProcessGroupProbeStatus::Alive));
                let false_bin = if std::path::Path::new("/usr/bin/false").exists() {
                    "/usr/bin/false"
                } else {
                    "/bin/false"
                };
                prop_assert_eq!(probe_process_group_alive(false_bin, 0), Ok(ProcessGroupProbeStatus::Dead));
                prop_assert_eq!(
                    probe_process_group_alive_with_timeout("/bin/sh", 0, Duration::ZERO),
                    Err(OracleError::StateMismatch { field: "process_group_probe_timeout" })
                );
            }

            let pid = std::process::id();
            let rel = format!("symbiote-prop-absent-{pid}-{seed}.tmp");
            let absent = collect_absent_relative_paths(&[
                "   ".to_owned(),
                format!("--flag={rel}"),
                "/abs/ignored".to_owned(),
            ]);
            prop_assert!(absent.contains(&std::path::PathBuf::from(&rel)));
            prop_assert_eq!(check_scoped_paths_not_created(&absent), Ok(()));
            let leak = std::env::temp_dir().join(format!("symbiote-prop-leak-{pid}-{seed}.tmp"));
            drop(std::fs::remove_file(&leak));
            prop_assert_eq!(check_scoped_paths_not_created(std::slice::from_ref(&leak)), Ok(()));
            if std::fs::write(&leak, b"x").is_ok() {
                prop_assert_eq!(
                    check_scoped_paths_not_created(std::slice::from_ref(&leak)),
                    Err(OracleError::StateMismatch { field: "scoped_path_leaked_outside_scratch" })
                );
                drop(std::fs::remove_file(&leak));
            }

            prop_assert_eq!(FaultFiredFloor::for_chaos_sweep(FaultProfile::chaos(), 5), FaultFiredFloor::default());
            prop_assert_eq!(FaultFiredFloor::for_chaos_sweep(FaultProfile::clean(), 12), FaultFiredFloor::default());
            let chaos_floor = FaultFiredFloor::for_chaos_sweep(FaultProfile::chaos(), 10);
            let partial_floor = FaultFiredFloor::for_chaos_sweep(
                FaultProfile { reorder_pct: Percent::HUNDRED, ..FaultProfile::clean() },
                10,
            );
            prop_assert_eq!(partial_floor.min_crashes, 0);
            prop_assert_eq!(partial_floor.min_reports_refused, 1);
            let full_ok = FaultFiredCounts {
                crashes: 1,
                store_faults: 1,
                retries: 1,
                cancel_races: 1,
                splices_rejected: 1,
                reports_refused: 1,
            };
            prop_assert_eq!(check_min_faults_fired(full_ok, chaos_floor), Ok(()));
        }

        #[test]
        fn invariants_delegators_projections_store_parity_and_provenance_fail_closed(
            seed in any::<u64>(),
        ) {
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let s1 = SessionId::const_new::<1>();
            let s2 = SessionId::const_new::<2>();
            let c1 = ContextId::const_new::<1>();
            let c2 = ContextId::const_new::<2>();
            let c9 = ContextId::const_new::<9>();
            let tag = GuardTag::const_new::<1>();

            // 1. Cancel lineage, splice isolation, context bijection, and submitted record negative controls.
            if let (Ok(e1), Ok(e2), Ok(e3)) =
                (EventId::try_new(1, 1), EventId::try_new(1, 2), EventId::try_new(1, 3))
            {
                let retry_after_cancel = vec![
                    Fact::JobRetried {
                        superseded: JobId::const_new::<9>(),
                        replacement: JobId::const_new::<10>(),
                        evidence_event: e3,
                        causes: vec![e1, e3],
                    },
                    Fact::CancelRequested { job: j1, causes: vec![e1] },
                    Fact::JobRetried {
                        superseded: j1,
                        replacement: j2,
                        evidence_event: e3,
                        causes: vec![e1, e3],
                    },
                ];
                prop_assert_eq!(
                    check_cancel_lineage_facts(&retry_after_cancel),
                    Err(OracleError::StateMismatch { field: "cancel_lineage_retry" })
                );
                let ack_then_success = [
                    Fact::CancelAcknowledged { job: j1, causes: vec![e1] },
                    Fact::JobSucceeded {
                        job: j1,
                        outcome: tag,
                        output_context_id: c1,
                        proposed_expansion: None,
                        causes: vec![e1],
                    },
                ];
                prop_assert_eq!(
                    check_cancel_lineage_facts(&ack_then_success),
                    Err(OracleError::StateMismatch { field: "cancel_lineage_observed_success" })
                );
                let dup_rev = [
                    Fact::SpliceAdmitted {
                        scope: ROOT_SCOPE_ID,
                        source_result_event: e2,
                        new_revision: RevisionId::const_new::<2>(),
                        causes: vec![e2],
                    },
                    Fact::SpliceAdmitted {
                        scope: ROOT_SCOPE_ID,
                        source_result_event: e3,
                        new_revision: RevisionId::const_new::<2>(),
                        causes: vec![e3],
                    },
                ];
                prop_assert_eq!(
                    check_splice_isolation_facts(&dup_rev),
                    Err(OracleError::StateMismatch { field: "splice_revision_collision" })
                );
            }
            prop_assert_eq!(
                verify_context_entries_bijection(vec![
                    (c1, Context::<String>::empty()),
                    (c2, Context::<String>::empty()),
                ]),
                Err(OracleError::StateMismatch { field: "context_store_bijection" })
            );

            // 2. Stranded jobs, worker ownership/cleanliness, capacity exceeded, and InvariantOracle delegators.
            if let Ok(wf) = fan_out_join(
                CapabilityId::const_new::<1>(),
                vec![CapabilityId::const_new::<20>(), CapabilityId::const_new::<10>()],
                CapabilityId::const_new::<30>(),
            ) && let Some(mut st) = apply_cmds(vec![
                (
                    1,
                    1,
                    Command::StartSession {
                        session: s1,
                        workflow: wf,
                        initial_context_id: c1,
                        entry_outcome: tag,
                        run_salt: Some(SessionRunSalt::const_new::<42>()),
                    },
                ),
                (
                    1,
                    2,
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: j1,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                ),
            ]) {
                prop_assert_eq!(check_splice_isolation(st.view()), Ok(()));
                prop_assert_eq!(
                    check_no_stranded_jobs(st.view()),
                    Err(OracleError::StrandedJobDetected { job: j1, phase: JobPhase::Created })
                );
                let fifo = SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker);
                let cap_prio =
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CapabilityPriorityRanker);
                let sim_rank = SchedulerPolicy::new(
                    Capacity::const_new::<2>(),
                    crate::ports::SimRanker::new(SimSeed(seed)),
                );
                let sim_rank_one = SchedulerPolicy::new(
                    Capacity::const_new::<1>(),
                    crate::ports::SimRanker::new(SimSeed(seed)),
                );
                prop_assert_eq!(
                    InvariantOracle::check_last_submission_ranked_prefix(
                        &ExecutionState::new().view(),
                        &fifo,
                    ),
                    Ok(())
                );
                prop_assert_eq!(
                    InvariantOracle::check_last_submission_ranked_prefix(&st.view(), &fifo),
                    Ok(())
                );
                prop_assert_eq!(
                    InvariantOracle::check_last_submission_ranked_prefix(
                        &ExecutionState::new().view(),
                        &cap_prio,
                    ),
                    Ok(())
                );
                prop_assert_eq!(
                    InvariantOracle::check_last_submission_ranked_prefix(&st.view(), &cap_prio),
                    Ok(())
                );
                prop_assert_eq!(
                    InvariantOracle::check_last_submission_ranked_prefix(
                        &ExecutionState::new().view(),
                        &sim_rank,
                    ),
                    Ok(())
                );
                prop_assert_eq!(
                    InvariantOracle::check_last_submission_ranked_prefix(&st.view(), &sim_rank),
                    Ok(())
                );

                for (p, s, cmd) in [
                    (
                        1,
                        3,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (2, 1, Command::MarkRunning { job: j1 }),
                    (
                        2,
                        2,
                        Command::ReportSuccess {
                            job: j1,
                            outcome: tag,
                            output_context_id: c1,
                            proposed_expansion: None,
                        },
                    ),
                    (
                        1,
                        4,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j2,
                            transition: TransitionId::const_new::<2>(),
                            selected_indices: vec![0],
                        },
                    ),
                    (
                        1,
                        5,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j3,
                            transition: TransitionId::const_new::<3>(),
                            selected_indices: vec![0],
                        },
                    ),
                ] {
                    if let Ok(eid) = EventId::try_new(p, s) {
                        drop(st.apply(Proposal::new(eid, cmd)));
                    }
                }
                prop_assert_eq!(
                    InvariantOracle::check_ranked_prefix(&st.view(), &fifo, &[j2]),
                    Ok(())
                );
                prop_assert!(
                    InvariantOracle::check_ranked_prefix(&st.view(), &cap_prio, &[j2]).is_err()
                );
                prop_assert_eq!(
                    InvariantOracle::check_ranked_prefix(&st.view(), &cap_prio, &[j3]),
                    Ok(())
                );
                prop_assert!(
                    InvariantOracle::check_ranked_prefix(&st.view(), &sim_rank_one, &[j2, j3]).is_err()
                );
                prop_assert!(
                    InvariantOracle::check_ranked_prefix(&st.view(), &sim_rank, &[j2, j2]).is_err()
                );
                if let (Ok(e6), Ok(e7)) = (EventId::try_new(1, 6), EventId::try_new(1, 7)) {
                    drop(st.apply(Proposal::new(
                        e6,
                        Command::SubmitJob {
                            job: j2,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    )));
                    prop_assert_eq!(check_last_submission_ranked_prefix(&st.view(), &fifo), Ok(()));
                    prop_assert!(
                        check_last_submission_ranked_prefix(&st.view(), &cap_prio).is_err()
                    );
                    drop(check_last_submission_ranked_prefix(&st.view(), &sim_rank));
                    drop(st.apply(Proposal::new(
                        e7,
                        Command::SubmitJob {
                            job: j3,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    )));
                }
                prop_assert_eq!(
                    InvariantOracle::check_step_invariants(&st.view(), Capacity::const_new::<2>()),
                    Ok(())
                );
                prop_assert_eq!(
                    check_step_invariants(&st.view(), Capacity::const_new::<1>()),
                    Err(OracleError::CapacityExceeded {
                        admitted: 2,
                        capacity: Capacity::const_new::<1>(),
                    })
                );
                let mut valid_ctx = ContextStore::<String>::new();
                let _ = valid_ctx.intern(Context::empty());
                prop_assert_eq!(
                    InvariantOracle::check_step_invariants_with_contexts(
                        &st.view(),
                        &valid_ctx,
                        Capacity::const_new::<2>(),
                    ),
                    Ok(())
                );
                prop_assert_eq!(
                    InvariantOracle::check_step_invariants_with_contexts(
                        &st.view(),
                        &valid_ctx,
                        Capacity::const_new::<1>(),
                    ),
                    Err(OracleError::CapacityExceeded {
                        admitted: 2,
                        capacity: Capacity::const_new::<1>(),
                    })
                );
                prop_assert!(matches!(
                    InvariantOracle::check_step_invariants_with_contexts(
                        &st.view(),
                        &ContextStore::<String>::new(),
                        Capacity::const_new::<2>(),
                    ),
                    Err(OracleError::ReplayFailed(KernelError::MissingContext(_)))
                ));
                let snap = EventLogSnapshot {
                    accepted: st.view().event_log().accepted().to_vec(),
                    rejected: Vec::new(),
                };
                prop_assert!(InvariantOracle::verify_replay_confluence(&snap, seed, 4).is_ok());
                let overlap = EventLogSnapshot {
                    accepted: snap.accepted.clone(),
                    rejected: vec![snap.accepted[0].id()],
                };
                prop_assert_eq!(
                    verify_replay_confluence(&overlap, seed, 2),
                    Err(OracleError::AcceptedRejectedOverlap(snap.accepted[0].id()))
                );
                let broken = EventLogSnapshot {
                    accepted: snap.accepted[1..].to_vec(),
                    rejected: Vec::new(),
                };
                prop_assert!(matches!(
                    verify_replay_confluence(&broken, seed, 2),
                    Err(OracleError::ReplayFailed(_))
                ));

                // Worker ownership and cleanliness checks on a completed job.
                let clean_w = OwnershipStub { owned_job: None, retaining: false };
                let leak_w = OwnershipStub { owned_job: Some(j1), retaining: false };
                let retain_w = OwnershipStub { owned_job: None, retaining: true };
                prop_assert_eq!(check_worker_ownership_on_completion(&clean_w, st.view()), Ok(()));
                prop_assert_eq!(check_worker_clean_on_completion(&clean_w, st.view()), Ok(()));
                prop_assert_eq!(
                    check_worker_ownership_on_completion(&leak_w, st.view()),
                    Err(OracleError::WorkerOwnershipViolation {
                        job: j1,
                        detail: "terminal_job_still_owned",
                    })
                );
                prop_assert_eq!(
                    check_worker_clean_on_completion(&retain_w, st.view()),
                    Err(OracleError::WorkerOwnershipViolation {
                        job: j1,
                        detail: "worker_still_retaining_work",
                    })
                );
            }

            // 3. Projection parity, SessionContextAudit, and orphan FactDerivedProjection.
            if let (Ok(wf), Ok(exp), Ok(ev_evid), Ok(ev_succ), Ok(g1)) = (
                sequence(vec![CapabilityId::const_new::<1>()]),
                sequence(vec![CapabilityId::const_new::<2>()]),
                EventId::try_new(2, 2),
                EventId::try_new(2, 5),
                SteeringGuidance::try_new("g1".to_owned()),
            ) && let Some(st) = apply_cmds(vec![
                (
                    1,
                    1,
                    Command::StartSession {
                        session: s1,
                        workflow: wf,
                        initial_context_id: c1,
                        entry_outcome: tag,
                        run_salt: Some(SessionRunSalt::const_new::<42>()),
                    },
                ),
                (
                    1,
                    2,
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: j1,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                ),
                (
                    1,
                    3,
                    Command::SubmitJob {
                        job: j1,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                ),
                (2, 1, Command::MarkInDoubt { job: j1 }),
                (
                    2,
                    2,
                    Command::RecordRetryEvidence {
                        job: j1,
                        evidence: RetrySafetyEvidence::typed_semantics(
                            RetryWitnessId::const_new::<7>(),
                        ),
                    },
                ),
                (1, 4, Command::RetryJob { superseded: j1, replacement: j2, evidence_event: ev_evid }),
                (2, 3, Command::RecordLateNotification { job: j1, detail: "late".to_owned() }),
                (1, 5, Command::PauseAdmissions),
                (1, 6, Command::QueueSteeringGuidance { guidance: g1.clone() }),
                (1, 7, Command::ResumeAdmissions),
                (
                    1,
                    8,
                    Command::SubmitJob {
                        job: j2,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                ),
                (2, 4, Command::MarkRunning { job: j2 }),
                (
                    2,
                    5,
                    Command::ReportSuccess {
                        job: j2,
                        outcome: tag,
                        output_context_id: c1,
                        proposed_expansion: Some(exp),
                    },
                ),
                (
                    1,
                    9,
                    Command::AdmitSplice {
                        scope: ROOT_SCOPE_ID,
                        source_result_event: ev_succ,
                        new_revision: RevisionId::const_new::<2>(),
                    },
                ),
                (1, 10, Command::PauseAdmissions),
                (1, 11, Command::QueueSteeringGuidance { guidance: g1.clone() }),
            ]) {
                let view = st.view();
                let fp = StateFingerprint::from_view(&view);
                let accepted = view.event_log().accepted();
                let late_counts: BTreeMap<JobId, usize> = fp
                    .jobs
                    .keys()
                    .filter_map(|&j| view.late_notification_count(j).map(|c| (j, usize::from(*c.as_inner()))))
                    .collect();
                let retry_counts: BTreeMap<JobId, usize> = fp
                    .jobs
                    .keys()
                    .filter_map(|&j| view.retry_evidence_count(j).map(|c| (j, usize::from(*c.as_inner()))))
                    .collect();
                prop_assert_eq!(check_view_projection_parity(view, &fp), Ok(()));
                let defect = |field: &'static str, f: &dyn Fn(&mut StateFingerprint)| {
                    let mut m = fp.clone();
                    f(&mut m);
                    verify_view_projection_against_facts(accepted, &m, &late_counts, &retry_counts)
                        == Err(OracleError::StateMismatch { field })
                };
                prop_assert!(defect("run_salt", &|m| m.run_salt = None), "run_salt");
                prop_assert!(defect("highest_revision", &|m| m.highest_revision = INITIAL_REVISION_ID), "highest_revision");
                prop_assert!(
                    defect("session_late_notification_count", &|m| {
                        m.session_late_notification_count = SessionLateNotificationCount::ZERO;
                    }),
                    "session_late_notification_count"
                );
                prop_assert!(
                    defect("late_notifications", &|m| {
                        drop(m.late_notifications.remove(&j1));
                    }),
                    "late_notifications"
                );
                prop_assert!(
                    defect("retry_evidence_events", &|m| {
                        drop(m.retry_evidence_events.remove(&j1));
                    }),
                    "retry_evidence_events"
                );
                prop_assert!(
                    defect("current_retry_evidence", &|m| {
                        let mut inner = BTreeMap::new();
                        let _ = inner.insert(
                            ev_evid,
                            RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<7>()),
                        );
                        drop(m.current_retry_evidence.insert(j1, inner));
                    }),
                    "current_retry_evidence"
                );
                prop_assert!(defect("steering_state", &|m| m.steering_state = CoordinatorSteeringState::Running), "steering_state");
                prop_assert!(defect("pending_guidance", &|m| m.pending_guidance.clear()), "pending_guidance");
                prop_assert!(
                    defect("session_pending_guidance", &|m| {
                        drop(m.session_pending_guidance.insert(s2, vec![g1.clone()]));
                    }),
                    "session_pending_guidance"
                );
                prop_assert!(defect("job_consumed_guidance", &|m| m.job_consumed_guidance.clear()), "job_consumed_guidance");
                prop_assert!(
                    defect("context_owners", &|m| {
                        let _ = m.context_owners.insert(c9, s1);
                    }),
                    "context_owners"
                );
                prop_assert!(defect("sessions", &|m| m.sessions.clear()), "sessions");

                let mut bad_retry = retry_counts.clone();
                let _ = bad_retry.insert(j1, 9);
                prop_assert_eq!(
                    verify_view_projection_against_facts(accepted, &fp, &late_counts, &bad_retry),
                    Err(OracleError::StateMismatch { field: "retry_evidence_count" })
                );
                let mut bad_late = late_counts.clone();
                let _ = bad_late.insert(j1, 0);
                prop_assert_eq!(
                    verify_view_projection_against_facts(accepted, &fp, &bad_late, &retry_counts),
                    Err(OracleError::StateMismatch { field: "late_notification_count" })
                );
            }

            if let Ok(e1) = EventId::try_new(1, 1) {
                let rec1 = SessionRecord {
                    session_id: s1,
                    status: SessionStatus::Active,
                    initial_context_id: c1,
                    head: c2,
                    start_event: e1,
                    run_salt: None,
                    steering_state: CoordinatorSteeringState::Running,
                    late_notification_count: SessionLateNotificationCount::ZERO,
                };
                let mut owners = BTreeMap::new();
                let _ = owners.insert(c1, s1);
                let _ = owners.insert(c2, s1);
                let base_audit = SessionContextAudit {
                    sessions: vec![rec1],
                    context_owners: owners,
                    head_lookups: vec![(s1, c2, Some((s1, c2)))],
                    marking_tokens: vec![(Some(s1), c2)],
                    job_tokens: vec![(s1, c1)],
                };
                prop_assert_eq!(verify_session_context_audit(&base_audit), Ok(()));
                let mut b1 = base_audit.clone();
                let _ = b1.context_owners.insert(c1, s2);
                prop_assert_eq!(
                    verify_session_context_audit(&b1),
                    Err(OracleError::StateMismatch { field: "session_initial_context_owner" })
                );
                let mut b2 = base_audit.clone();
                let _ = b2.context_owners.insert(c2, s2);
                prop_assert_eq!(
                    verify_session_context_audit(&b2),
                    Err(OracleError::StateMismatch { field: "session_head_context_owner" })
                );
                let mut b3 = base_audit.clone();
                b3.head_lookups = vec![(s1, c2, None)];
                prop_assert_eq!(
                    verify_session_context_audit(&b3),
                    Err(OracleError::StateMismatch { field: "session_head_reverse_lookup" })
                );
                let mut b4 = base_audit.clone();
                let _ = b4.context_owners.insert(c9, s2);
                prop_assert_eq!(
                    verify_session_context_audit(&b4),
                    Err(OracleError::StateMismatch { field: "dangling_context_owner" })
                );
                let mut b5 = base_audit.clone();
                b5.marking_tokens = vec![(Some(s1), c9)];
                prop_assert_eq!(
                    verify_session_context_audit(&b5),
                    Err(OracleError::StateMismatch { field: "unowned_marking_token" })
                );
                let mut b6 = base_audit.clone();
                b6.marking_tokens = vec![(Some(s2), c2)];
                prop_assert_eq!(
                    verify_session_context_audit(&b6),
                    Err(OracleError::StateMismatch { field: "scope_session_mismatch" })
                );
                let mut b7 = base_audit;
                b7.job_tokens = vec![(s2, c1)];
                prop_assert_eq!(
                    verify_session_context_audit(&b7),
                    Err(OracleError::StateMismatch { field: "job_token_session_mismatch" })
                );

                // FactDerivedProjection orphan facts tolerance.
                let mut log = EventLog::new();
                let orphan_tok = KernelToken::new(e1, c9, tag);
                let orphans = [
                    Fact::SessionCompleted { session: s1, head_context_id: c1, causes: Vec::new() },
                    Fact::ContextUpdated {
                        session: s1,
                        previous_head: c1,
                        context_id: c2,
                        causes: Vec::new(),
                    },
                    Fact::JobCreated {
                        scope: ROOT_SCOPE_ID,
                        revision: INITIAL_REVISION_ID,
                        job: j1,
                        transition: TransitionId::const_new::<1>(),
                        input_tokens: Vec::new(),
                        causes: Vec::new(),
                    },
                    Fact::JobCreated {
                        scope: ROOT_SCOPE_ID,
                        revision: INITIAL_REVISION_ID,
                        job: j3,
                        transition: TransitionId::const_new::<1>(),
                        input_tokens: vec![(PortKind::Dependency, orphan_tok)],
                        causes: Vec::new(),
                    },
                    Fact::CompositeEntered {
                        parent_scope: ROOT_SCOPE_ID,
                        parent_revision: INITIAL_REVISION_ID,
                        child_scope: ScopeInstanceId::const_new::<2>(),
                        transition: TransitionId::const_new::<1>(),
                        consumed_tokens: Vec::new(),
                        entry_context_id: c1,
                        entry_outcome: tag,
                        causes: Vec::new(),
                    },
                    Fact::CompositeEntered {
                        parent_scope: ROOT_SCOPE_ID,
                        parent_revision: INITIAL_REVISION_ID,
                        child_scope: ScopeInstanceId::const_new::<3>(),
                        transition: TransitionId::const_new::<1>(),
                        consumed_tokens: vec![orphan_tok],
                        entry_context_id: c1,
                        entry_outcome: tag,
                        causes: Vec::new(),
                    },
                    Fact::LateNotificationRecorded {
                        job: j1,
                        detail: "late".to_owned(),
                        causes: Vec::new(),
                    },
                    Fact::RetryEvidenceRecorded {
                        job: j1,
                        evidence: RetrySafetyEvidence::typed_semantics(
                            RetryWitnessId::const_new::<1>(),
                        ),
                        causes: Vec::new(),
                    },
                    Fact::JobSucceeded {
                        job: j1,
                        outcome: tag,
                        output_context_id: c2,
                        proposed_expansion: None,
                        causes: Vec::new(),
                    },
                    Fact::JobRetried {
                        superseded: j1,
                        replacement: j2,
                        evidence_event: e1,
                        causes: Vec::new(),
                    },
                    Fact::JobFailed {
                        job: j2,
                        reason: FailureKind::ValidationRejected,
                        causes: Vec::new(),
                    },
                ];
                for (i, f) in orphans.into_iter().enumerate() {
                    if let Ok(eid) = EventId::try_new(1, (i + 1) as u64) {
                        drop(log.restore_accepted(eid, f));
                    }
                }
                prop_assert!(FactDerivedProjection::from_accepted(log.accepted()).sessions.is_empty());
            }

            // 4. Store parity metadata / resolved_pattern / load error / unexpected metadata / cursor bounds.
            if let (Ok(wf), Ok(exp), Ok(pat_a), Ok(pat_b)) = (
                sequence(vec![CapabilityId::const_new::<1>()]),
                sequence(vec![CapabilityId::const_new::<2>()]),
                PatternId::try_new("pat/a".to_owned()),
                PatternId::try_new("pat/b".to_owned()),
            ) && let Some(st) = apply_cmds(vec![
                (
                    1,
                    1,
                    Command::StartSession {
                        session: s1,
                        workflow: wf,
                        initial_context_id: c1,
                        entry_outcome: tag,
                        run_salt: None,
                    },
                ),
                (
                    1,
                    2,
                    Command::CreateJob {
                        scope: ROOT_SCOPE_ID,
                        job: j1,
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                    },
                ),
                (
                    1,
                    3,
                    Command::SubmitJob {
                        job: j1,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                    },
                ),
                (2, 1, Command::MarkRunning { job: j1 }),
                (
                    2,
                    2,
                    Command::ReportSuccess {
                        job: j1,
                        outcome: tag,
                        output_context_id: c1,
                        proposed_expansion: Some(exp),
                    },
                ),
            ]) {
                let err_store = ConfigurableStore {
                    snapshot: Err(StoreError::LockHeld),
                    metadata: BTreeMap::new(),
                    cursors: BTreeMap::new(),
                };
                prop_assert!(matches!(
                    InvariantOracle::check_store_parity(&st.view(), &err_store),
                    Err(OracleError::StoreLoadFailed(StoreError::LockHeld))
                ));
                let bad_acc = ConfigurableStore {
                    snapshot: Ok(EventLogSnapshot { accepted: Vec::new(), rejected: Vec::new() }),
                    metadata: BTreeMap::new(),
                    cursors: BTreeMap::new(),
                };
                prop_assert_eq!(
                    check_store_parity(&st.view(), &bad_acc),
                    Err(OracleError::StoreSnapshotMismatch { detail: "accepted" })
                );

                if let (Ok(e_coord), Ok(e_run), Ok(e_succ)) =
                    (EventId::try_new(1, 1), EventId::try_new(2, 1), EventId::try_new(2, 2))
                {
                    let accepted = st.view().event_log().accepted().to_vec();
                    let run_ok = AcceptedReportMetadata {
                        report_digest: Some(WorkerReportDigest::from_u128(1)),
                        expansion_identity: None,
                        resolved_pattern: None,
                        succeeded_outcome: None,
                        job_report_cursor: Some((
                            j1,
                            JobReportCursor::Next(JobReportSeq::const_new::<2>()),
                        )),
                    };
                    let succ_pat_ok = AcceptedReportMetadata {
                        report_digest: Some(WorkerReportDigest::from_u128(2)),
                        expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
                            id: pat_a.clone(),
                            version: Some(PatternVersion::const_new::<1>()),
                        }),
                        resolved_pattern: Some((pat_a.clone(), PatternVersion::const_new::<1>())),
                        succeeded_outcome: Some(tag),
                        job_report_cursor: Some((
                            j1,
                            JobReportCursor::Next(JobReportSeq::const_new::<3>()),
                        )),
                    };
                    let mut cursors = BTreeMap::new();
                    let _ = cursors.insert(j1, JobReportCursor::Next(JobReportSeq::const_new::<3>()));

                    // Valid pattern match passes.
                    let mut meta_ok = BTreeMap::new();
                    drop(meta_ok.insert(e_run, run_ok.clone()));
                    drop(meta_ok.insert(e_succ, succ_pat_ok.clone()));
                    let store_ok = ConfigurableStore {
                        snapshot: Ok(EventLogSnapshot { accepted: accepted.clone(), rejected: Vec::new() }),
                        metadata: meta_ok.clone(),
                        cursors: cursors.clone(),
                    };
                    prop_assert_eq!(check_store_parity(&st.view(), &store_ok), Ok(()));

                    // Metadata attached to coordinator event fails.
                    let mut meta_extra = meta_ok.clone();
                    drop(meta_extra.insert(e_coord, run_ok.clone()));
                    prop_assert_eq!(
                        check_store_parity(
                            &st.view(),
                            &ConfigurableStore {
                                snapshot: Ok(EventLogSnapshot { accepted: accepted.clone(), rejected: Vec::new() }),
                                metadata: meta_extra,
                                cursors: cursors.clone(),
                            }
                        ),
                        Err(OracleError::StoreSnapshotMismatch { detail: "accepted_report_metadata" })
                    );

                    // Bad metadata cases: missing digest, wrong cursor job, wrong outcome, mismatched pattern version/id,
                    // non-pattern expansion with resolved_pattern, OtherWorkerReport with extra fields,
                    // cursor below accepted report count (both with and without meta.job_report_cursor).
                    let bad_succ_variants = [
                        AcceptedReportMetadata { report_digest: None, ..succ_pat_ok.clone() },
                        AcceptedReportMetadata { succeeded_outcome: None, ..succ_pat_ok.clone() },
                        AcceptedReportMetadata {
                            job_report_cursor: Some((
                                j2,
                                JobReportCursor::Next(JobReportSeq::const_new::<3>()),
                            )),
                            ..succ_pat_ok.clone()
                        },
                        AcceptedReportMetadata {
                            resolved_pattern: Some((pat_a.clone(), PatternVersion::const_new::<2>())),
                            ..succ_pat_ok.clone()
                        },
                        AcceptedReportMetadata {
                            resolved_pattern: Some((pat_b, PatternVersion::const_new::<1>())),
                            ..succ_pat_ok.clone()
                        },
                        AcceptedReportMetadata {
                            expansion_identity: Some(ExpansionProposalIdentity::Inline),
                            resolved_pattern: Some((pat_a.clone(), PatternVersion::const_new::<1>())),
                            ..succ_pat_ok.clone()
                        },
                        AcceptedReportMetadata {
                            expansion_identity: Some(ExpansionProposalIdentity::None),
                            resolved_pattern: None,
                            ..succ_pat_ok.clone()
                        },
                    ];
                    for bad_m in bad_succ_variants {
                        let mut m = BTreeMap::new();
                        drop(m.insert(e_run, run_ok.clone()));
                        drop(m.insert(e_succ, bad_m));
                        prop_assert_eq!(
                            check_store_parity(
                                &st.view(),
                                &ConfigurableStore {
                                    snapshot: Ok(EventLogSnapshot { accepted: accepted.clone(), rejected: Vec::new() }),
                                    metadata: m,
                                    cursors: cursors.clone(),
                                }
                            ),
                            Err(OracleError::StoreSnapshotMismatch { detail: "accepted_report_metadata" })
                        );
                    }
                    for bad_run_meta in [
                        AcceptedReportMetadata {
                            succeeded_outcome: Some(tag),
                            ..run_ok.clone()
                        },
                        AcceptedReportMetadata {
                            expansion_identity: Some(ExpansionProposalIdentity::None),
                            ..run_ok.clone()
                        },
                        AcceptedReportMetadata {
                            resolved_pattern: Some((pat_a.clone(), PatternVersion::const_new::<1>())),
                            ..run_ok.clone()
                        },
                    ] {
                        let mut bad_run_m = BTreeMap::new();
                        drop(bad_run_m.insert(e_run, bad_run_meta));
                        drop(bad_run_m.insert(e_succ, meta_ok[&e_succ].clone()));
                        prop_assert_eq!(
                            check_store_parity(
                                &st.view(),
                                &ConfigurableStore {
                                    snapshot: Ok(EventLogSnapshot { accepted: accepted.clone(), rejected: Vec::new() }),
                                    metadata: bad_run_m,
                                    cursors: cursors.clone(),
                                }
                            ),
                            Err(OracleError::StoreSnapshotMismatch { detail: "accepted_report_metadata" })
                        );
                    }
                    let mut low_cursors = BTreeMap::new();
                    let _ = low_cursors.insert(j1, JobReportCursor::Next(JobReportSeq::const_new::<1>()));
                    prop_assert_eq!(
                        check_store_parity(
                            &st.view(),
                            &ConfigurableStore {
                                snapshot: Ok(EventLogSnapshot { accepted: accepted.clone(), rejected: Vec::new() }),
                                metadata: meta_ok,
                                cursors: low_cursors.clone(),
                            }
                        ),
                        Err(OracleError::StoreSnapshotMismatch { detail: "job_report_cursors" })
                    );
                    // Also trigger the post-loop cursor floor check when per-event job_report_cursor is None.
                    let mut meta_no_cursor = BTreeMap::new();
                    drop(meta_no_cursor.insert(
                        e_run,
                        AcceptedReportMetadata { job_report_cursor: None, ..run_ok },
                    ));
                    drop(meta_no_cursor.insert(
                        e_succ,
                        AcceptedReportMetadata { job_report_cursor: None, ..succ_pat_ok },
                    ));
                    prop_assert_eq!(
                        check_store_parity(
                            &st.view(),
                            &ConfigurableStore {
                                snapshot: Ok(EventLogSnapshot { accepted, rejected: Vec::new() }),
                                metadata: meta_no_cursor,
                                cursors: low_cursors,
                            }
                        ),
                        Err(OracleError::StoreSnapshotMismatch { detail: "job_report_cursors" })
                    );
                }
            }

            // ValidationRejected metadata consistency branches (matching Some/Some vs mismatched Some/None).
            if let Ok(wf) = sequence(vec![CapabilityId::const_new::<1>()])
                && let Some(st_val) = apply_cmds(vec![
                    (
                        1,
                        1,
                        Command::StartSession {
                            session: s1,
                            workflow: wf,
                            initial_context_id: c1,
                            entry_outcome: tag,
                            run_salt: None,
                        },
                    ),
                    (
                        1,
                        2,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j1,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ),
                    (
                        1,
                        3,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                    (
                        2,
                        1,
                        Command::ReportFailure { job: j1, reason: FailureKind::ValidationRejected },
                    ),
                ])
                && let Ok(e_val) = EventId::try_new(2, 1)
            {
                let mut cursors = BTreeMap::new();
                let _ = cursors.insert(j1, JobReportCursor::Next(JobReportSeq::const_new::<2>()));
                let mut m_ok = BTreeMap::new();
                drop(m_ok.insert(
                    e_val,
                    AcceptedReportMetadata {
                        report_digest: Some(WorkerReportDigest::from_u128(1)),
                        expansion_identity: Some(ExpansionProposalIdentity::None),
                        resolved_pattern: None,
                        succeeded_outcome: Some(tag),
                        job_report_cursor: Some((
                            j1,
                            JobReportCursor::Next(JobReportSeq::const_new::<2>()),
                        )),
                    },
                ));
                let accepted = st_val.view().event_log().accepted().to_vec();
                prop_assert_eq!(
                    check_store_parity(
                        &st_val.view(),
                        &ConfigurableStore {
                            snapshot: Ok(EventLogSnapshot { accepted: accepted.clone(), rejected: Vec::new() }),
                            metadata: m_ok,
                            cursors: cursors.clone(),
                        }
                    ),
                    Ok(())
                );
                let mut m_bad = BTreeMap::new();
                drop(m_bad.insert(
                    e_val,
                    AcceptedReportMetadata {
                        report_digest: Some(WorkerReportDigest::from_u128(1)),
                        expansion_identity: Some(ExpansionProposalIdentity::None),
                        resolved_pattern: None,
                        succeeded_outcome: None,
                        job_report_cursor: None,
                    },
                ));
                prop_assert_eq!(
                    check_store_parity(
                        &st_val.view(),
                        &ConfigurableStore {
                            snapshot: Ok(EventLogSnapshot { accepted, rejected: Vec::new() }),
                            metadata: m_bad,
                            cursors,
                        }
                    ),
                    Err(OracleError::StoreSnapshotMismatch { detail: "accepted_report_metadata" })
                );
            }

            // 5. Producer provenance positive & negative controls (missing record, diverged record,
            //    invalid JSON, unsupported version, non-canonical digest, bare descriptor, full descriptor,
            //    tampered referenced artifact, unavailable instruction/prompt, and live coordinator run).
            if let Ok(d_a) = ArtifactDigest::from_bytes(b"payload-a") {
                prop_assert!(verify_submitted_record(j1, Some(&d_a), None).is_err());
                let mismatched = JobRecord {
                    job_id: j1,
                    session_id: s1,
                    scope: ROOT_SCOPE_ID,
                    revision: INITIAL_REVISION_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1>(),
                    lifecycle: JobLifecycle::Submitted { cancel_request: None },
                    input_tokens: Vec::new(),
                    causal_depth: CausalDepth::ZERO,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                };
                prop_assert!(verify_submitted_record(j1, Some(&d_a), Some(&mismatched)).is_err());
            }
            if let Ok(bad_json_d) = ArtifactDigest::from_bytes(b"{not-json") {
                let mut s = MapArtifacts(BTreeMap::new());
                drop(s.0.insert(bad_json_d.clone(), b"{not-json".to_vec()));
                prop_assert!(verify_producer_artifact(j1, &bad_json_d, &s).is_err());
            }
            if let Ok(bad_ver_d) = ArtifactDigest::from_bytes(br#"{"format_version":999}"#) {
                let mut s = MapArtifacts(BTreeMap::new());
                drop(s.0.insert(bad_ver_d.clone(), br#"{"format_version":999}"#.to_vec()));
                prop_assert!(verify_producer_artifact(j1, &bad_ver_d, &s).is_err());
            }
            if let (Ok(prov), Ok(instr_d), Ok(prompt_d)) = (
                ProviderName::try_new("sim".to_owned()),
                ArtifactDigest::from_bytes(b"instr"),
                ArtifactDigest::from_bytes(b"prompt"),
            ) {
                let bare = ProducerDescriptor::new(prov.clone(), None, None, None);
                let bare_bytes = bare.encode_canonical_json();
                let mut non_canon = b" ".to_vec();
                non_canon.extend_from_slice(&bare_bytes);
                if let Ok(nc_d) = ArtifactDigest::from_bytes(&non_canon) {
                    let mut s = MapArtifacts(BTreeMap::new());
                    drop(s.0.insert(nc_d.clone(), non_canon));
                    prop_assert!(verify_producer_artifact(j1, &nc_d, &s).is_err());
                }
                if let Ok(bare_d) = bare.content_digest() {
                    let mut s = MapArtifacts(BTreeMap::new());
                    drop(s.0.insert(bare_d.clone(), bare_bytes));
                    prop_assert_eq!(verify_producer_artifact(j1, &bare_d, &s), Ok(()));
                }
                let full = ProducerDescriptor::new(
                    prov,
                    None,
                    Some(instr_d.clone()),
                    Some(prompt_d.clone()),
                );
                let full_bytes = full.encode_canonical_json();
                if let Ok(full_d) = full.content_digest() {
                    let mut s = MapArtifacts(BTreeMap::new());
                    drop(s.0.insert(full_d.clone(), full_bytes.clone()));
                    drop(s.0.insert(instr_d.clone(), b"instr".to_vec()));
                    drop(s.0.insert(prompt_d.clone(), b"prompt".to_vec()));
                    prop_assert_eq!(verify_producer_artifact(j1, &full_d, &s), Ok(()));
                    // Tampered instruction bytes fail digest verification.
                    let mut tampered = MapArtifacts(BTreeMap::new());
                    drop(tampered.0.insert(full_d.clone(), full_bytes.clone()));
                    drop(tampered.0.insert(instr_d.clone(), b"tampered".to_vec()));
                    drop(tampered.0.insert(prompt_d, b"prompt".to_vec()));
                    prop_assert!(verify_producer_artifact(j1, &full_d, &tampered).is_err());
                    // Missing prompt fails unavailable.
                    let mut no_prompt = MapArtifacts(BTreeMap::new());
                    drop(no_prompt.0.insert(full_d.clone(), full_bytes));
                    drop(no_prompt.0.insert(instr_d, b"instr".to_vec()));
                    prop_assert!(verify_producer_artifact(j1, &full_d, &no_prompt).is_err());
                }
            }
            if let Ok(wf) = sequence(vec![CapabilityId::const_new::<1>()]) {
                let mut worker = SimWorker::new(SimSeed(seed), FaultProfile::clean());
                let _ = worker
                    .register_capability(CapabilityId::const_new::<1>(), CapabilityBehavior::ok("ok"));
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::new(),
                )
                .with_artifact_store(SimArtifactStore::new(SimSeed(seed), Percent::ZERO));
                drop(coord.start_session(s1, wf, sim_context!("goal"), tag));
                drop(coord.tick());
                if let Ok(TickOutcome::Progressed(acc)) = coord.tick()
                    && let Fact::JobSubmitted { producer_descriptor_id: Some(digest), .. } =
                        acc.payload()
                {
                    prop_assert_eq!(
                        InvariantOracle::verify_producer_provenance(&coord.view(), coord.artifacts()),
                        Ok(1)
                    );
                    let mut missing_store = coord.artifacts().clone();
                    missing_store.set_status_override(digest.clone(), ArtifactStatus::DurablyMissing);
                    prop_assert!(verify_producer_provenance(&coord.view(), &missing_store).is_err());
                }
            }
        }
    }
}

mod check_step_invariants {
    use symbiote_atlas::sequence;
    use symbiote_context::ContextId;
    use symbiote_event_log::{EventId, EventLog, Proposal};
    use symbiote_kernel::{
        CapabilityId, Command, ExecutionState, Fact, FailureKind, JobId,
        MAX_LATE_NOTIFICATIONS_PER_JOB, MAX_LATE_NOTIFICATIONS_PER_SESSION,
        MAX_RETRY_EVIDENCE_PER_JOB, ROOT_SCOPE_ID, RetryEvidenceCount, RetrySafetyEvidence,
        RetryWitnessId, SessionId, SessionLateNotificationCount,
    };
    use symbiote_petri::{GuardTag, TransitionId};
    use symbiote_scheduler::Capacity;

    use super::super::{OracleError, check_step_invariants};
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn enforces_capacity_bounds_across_exact_and_exceeded_admissions(
            extra_cap in 0u16..=4,
        ) {
            if let Ok(wf) = sequence(vec![CapabilityId::const_new::<1>()]) {
                let mut state = ExecutionState::new();
                let s1 = SessionId::const_new::<1>();
                let s2 = SessionId::const_new::<2>();
                let c1 = ContextId::const_new::<1>();
                let c2 = ContextId::const_new::<2>();
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let cmds = [
                    (
                        1u64,
                        Command::StartSession {
                            session: s1,
                            workflow: wf.clone(),
                            initial_context_id: c1,
                            entry_outcome: tag,
                            run_salt: None,
                        },
                    ),
                    (
                        2,
                        Command::StartSession {
                            session: s2,
                            workflow: wf,
                            initial_context_id: c2,
                            entry_outcome: tag,
                            run_salt: None,
                        },
                    ),
                    (
                        3,
                        Command::CreateJob {
                            scope: ROOT_SCOPE_ID,
                            job: j1,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ),
                    (
                        4,
                        Command::SubmitJob {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                        },
                    ),
                ];
                let mut ok = true;
                for (seq, cmd) in cmds {
                    if let Ok(id) = EventId::try_new(1, seq) {
                        ok &= state.apply(Proposal::new(id, cmd)).is_ok();
                    }
                }
                prop_assert!(ok);
                prop_assert_eq!(
                    check_step_invariants(&state.view(), Capacity::const_new::<1>()),
                    Ok(())
                );
                if let (Ok(e5), Ok(e6)) = (EventId::try_new(1, 5), EventId::try_new(1, 6)) {
                    let create_ok = state
                        .apply(Proposal::new(
                            e5,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j2,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok();
                    let submit_ok = state
                        .apply(Proposal::new(
                            e6,
                            Command::SubmitJob {
                                job: j2,
                                deadline_epoch_ms: None,
                                producer_descriptor_id: None,
                            },
                        ))
                        .is_ok();
                    prop_assert!(create_ok && submit_ok);
                    let cap1 = Capacity::const_new::<1>();
                    prop_assert_eq!(
                        check_step_invariants(&state.view(), cap1),
                        Err(OracleError::CapacityExceeded { admitted: 2, capacity: cap1 })
                    );
                    if let Some(cap) = core::num::NonZeroU16::new(2u16 + extra_cap)
                        .and_then(|n| Capacity::try_new(n).ok())
                    {
                        prop_assert_eq!(check_step_invariants(&state.view(), cap), Ok(()));
                    }
                }
            }
        }

        #[test]
        fn replayed_retry_evidence_and_session_late_counts_saturate_in_oracle(
            extra_evidence in 1usize..=4,
            extra_session_late in 1usize..=3,
        ) {
            let j1 = JobId::const_new::<1>();
            let s1 = SessionId::const_new::<1>();
            let c1 = ContextId::const_new::<1>();
            let tag = GuardTag::const_new::<1>();
            let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<7>());

            // 1. Retry evidence count: 0, below limit, at limit (16), and above limit (>16) on replay.
            if let Ok(wf) = sequence(vec![CapabilityId::const_new::<1>()]) {
                for evidence_count in [
                    0usize,
                    extra_evidence,
                    MAX_RETRY_EVIDENCE_PER_JOB,
                    MAX_RETRY_EVIDENCE_PER_JOB + extra_evidence,
                ] {
                    let mut state = ExecutionState::new();
                    let mut seq = 1u64;
                    let mut ok = true;
                    let mut next_id = || -> Option<EventId> {
                        let id = EventId::try_new(1, seq).ok()?;
                        seq += 1;
                        Some(id)
                    };
                    if let (Some(e1), Some(e2), Some(e3), Some(e4)) =
                        (next_id(), next_id(), next_id(), next_id())
                    {
                        ok &= state
                            .apply(Proposal::new(
                                e1,
                                Command::StartSession {
                                    session: s1,
                                    workflow: wf.clone(),
                                    initial_context_id: c1,
                                    entry_outcome: tag,
                                    run_salt: None,
                                },
                            ))
                            .is_ok();
                        ok &= state
                            .apply(Proposal::new(
                                e2,
                                Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    job: j1,
                                    transition: TransitionId::const_new::<1>(),
                                    selected_indices: vec![0],
                                },
                            ))
                            .is_ok();
                        ok &= state
                            .apply(Proposal::new(
                                e3,
                                Command::SubmitJob {
                                    job: j1,
                                    deadline_epoch_ms: None,
                                    producer_descriptor_id: None,
                                },
                            ))
                            .is_ok();
                        ok &= state
                            .apply(Proposal::new(e4, Command::MarkInDoubt { job: j1 }))
                            .is_ok();
                        let live_count = evidence_count.min(MAX_RETRY_EVIDENCE_PER_JOB);
                        for _ in 0..live_count {
                            if let Some(id) = next_id() {
                                ok &= state
                                    .apply(Proposal::new(
                                        id,
                                        Command::RecordRetryEvidence { job: j1, evidence },
                                    ))
                                    .is_ok();
                            }
                        }
                        let mut log = EventLog::<Fact>::new();
                        for ev in state.view().event_log().accepted() {
                            ok &= log
                                .admit(Proposal::new(ev.id(), ev.payload().clone()), |_, _| {
                                    Ok::<(), ()>(())
                                })
                                .is_ok();
                        }
                        if let Some(mut prev) =
                            log.accepted().last().map(symbiote_event_log::Accepted::id)
                        {
                            for _ in live_count..evidence_count {
                                if let Some(id) = next_id() {
                                    ok &= log
                                        .admit(
                                            Proposal::new(
                                                id,
                                                Fact::RetryEvidenceRecorded {
                                                    job: j1,
                                                    evidence,
                                                    causes: vec![e4, prev],
                                                },
                                            ),
                                            |_, _| Ok::<(), ()>(()),
                                        )
                                        .is_ok();
                                    prev = id;
                                }
                            }
                        }
                        prop_assert!(ok);
                        if let Ok(replayed) = ExecutionState::replay(log.accepted()) {
                            let view = replayed.view();
                            let expected_count =
                                u8::try_from(evidence_count.min(MAX_RETRY_EVIDENCE_PER_JOB))
                                    .ok()
                                    .and_then(|n| RetryEvidenceCount::try_new(n).ok());
                            prop_assert_eq!(view.current_retry_evidence(j1).len(), evidence_count);
                            prop_assert_eq!(view.retry_evidence_count(j1), expected_count);
                            prop_assert_eq!(
                                check_step_invariants(&view, Capacity::const_new::<2>()),
                                Ok(())
                            );
                        }
                    }
                }

                // 2. Session late notification count: above-limit (512 + extra) on replay.
                let mut late_state = ExecutionState::new();
                let mut lseq = 1u64;
                let mut late_ok = true;
                let mut next_lid = || -> Option<EventId> {
                    let id = EventId::try_new(1, lseq).ok()?;
                    lseq += 1;
                    Some(id)
                };
                if let (Some(e1), Some(e2)) = (next_lid(), next_lid()) {
                    late_ok &= late_state
                        .apply(Proposal::new(
                            e1,
                            Command::StartSession {
                                session: s1,
                                workflow: wf,
                                initial_context_id: c1,
                                entry_outcome: tag,
                                run_salt: None,
                            },
                        ))
                        .is_ok();
                    late_ok &= late_state
                        .apply(Proposal::new(
                            e2,
                            Command::CreateJob {
                                scope: ROOT_SCOPE_ID,
                                job: j1,
                                transition: TransitionId::const_new::<1>(),
                                selected_indices: vec![0],
                            },
                        ))
                        .is_ok();
                    let full_jobs =
                        MAX_LATE_NOTIFICATIONS_PER_SESSION / MAX_LATE_NOTIFICATIONS_PER_JOB;
                    let mut retired = Vec::with_capacity(full_jobs);
                    for idx in 1..=full_jobs {
                        if let (
                            Some(sup),
                            Some(rep),
                            Some(s_id),
                            Some(d_id),
                            Some(ev_id),
                            Some(r_id),
                        ) = (
                            u64::try_from(idx).ok().and_then(JobId::try_from_u64),
                            u64::try_from(idx + 1).ok().and_then(JobId::try_from_u64),
                            next_lid(),
                            next_lid(),
                            next_lid(),
                            next_lid(),
                        ) {
                            late_ok &= late_state
                                .apply(Proposal::new(
                                    s_id,
                                    Command::SubmitJob {
                                        job: sup,
                                        deadline_epoch_ms: None,
                                        producer_descriptor_id: None,
                                    },
                                ))
                                .is_ok();
                            late_ok &= late_state
                                .apply(Proposal::new(d_id, Command::MarkInDoubt { job: sup }))
                                .is_ok();
                            late_ok &= late_state
                                .apply(Proposal::new(
                                    ev_id,
                                    Command::RecordRetryEvidence { job: sup, evidence },
                                ))
                                .is_ok();
                            late_ok &= late_state
                                .apply(Proposal::new(
                                    r_id,
                                    Command::RetryJob {
                                        superseded: sup,
                                        replacement: rep,
                                        evidence_event: ev_id,
                                    },
                                ))
                                .is_ok();
                            retired.push(sup);
                        }
                    }
                    if let (Some(extra_job), Some(fail_id)) = (
                        u64::try_from(full_jobs + 1).ok().and_then(JobId::try_from_u64),
                        next_lid(),
                    ) {
                        late_ok &= late_state
                            .apply(Proposal::new(
                                fail_id,
                                Command::ReportFailure {
                                    job: extra_job,
                                    reason: FailureKind::CapabilityError,
                                },
                            ))
                            .is_ok();
                        for job in retired {
                            for n in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                                if let Some(id) = next_lid() {
                                    late_ok &= late_state
                                        .apply(Proposal::new(
                                            id,
                                            Command::RecordLateNotification {
                                                job,
                                                detail: format!("p-{job}-{n}"),
                                            },
                                        ))
                                        .is_ok();
                                }
                            }
                        }
                        let mut log = EventLog::<Fact>::new();
                        for ev in late_state.view().event_log().accepted() {
                            late_ok &= log
                                .admit(Proposal::new(ev.id(), ev.payload().clone()), |_, _| {
                                    Ok::<(), ()>(())
                                })
                                .is_ok();
                        }
                        for n in 0..extra_session_late {
                            if let Some(id) = next_lid() {
                                late_ok &= log
                                    .admit(
                                        Proposal::new(
                                            id,
                                            Fact::LateNotificationRecorded {
                                                job: extra_job,
                                                detail: format!("ov-{n}"),
                                                causes: vec![fail_id],
                                            },
                                        ),
                                        |_, _| Ok::<(), ()>(()),
                                    )
                                    .is_ok();
                            }
                        }
                        prop_assert!(late_ok);
                        if let Ok(replayed) = ExecutionState::replay(log.accepted()) {
                            let view = replayed.view();
                            prop_assert_eq!(
                                view.session_late_notification_count(),
                                SessionLateNotificationCount::MAX
                            );
                            prop_assert_eq!(
                                check_step_invariants(&view, Capacity::const_new::<2>()),
                                Ok(())
                            );
                        }
                    }
                }
            }
        }
    }
}
