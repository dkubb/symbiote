use super::run_continuous_sweep;
use crate::fault::FaultProfile;
use crate::rng::SimSeed;

mod run_continuous_sweep {
    use super::*;

    #[test]
    fn fast_multi_scenario_chaos_sweep_exercises_every_world_and_fault_class() {
        let result = run_continuous_sweep(1, 10, 4, FaultProfile::chaos());
        assert_eq!(
            result.map(|m| {
                assert_eq!(m.start_seed, SimSeed(1));
                assert_eq!(m.seed_count, 10);
                assert_eq!(m.confluence_trials_per_run, 4);
                // Per seed: 20 core tracks (+ 6 adapter tracks when `adapters` is enabled),
                // plus 2 file-store parity sessions on every 10th seed when `file-store` is enabled.
                let expected_sessions = 200
                    + if cfg!(feature = "adapters") { 60 } else { 0 }
                    + if cfg!(feature = "file-store") { 2 } else { 0 };
                assert_eq!(m.total_sessions, expected_sessions);
                assert!(m.total_ticks > 1000);
                assert!(m.total_crashes_recovered > 0);
                assert!(m.total_store_faults_recovered > 0);
                assert!(m.total_splices_admitted >= 160);
                assert!(m.total_splices_rejected >= 30);
                assert!(m.total_composite_entry_rejections >= 20);
                assert!(m.total_retries_executed > 0);
                assert!(m.total_cancel_races > 0);
                assert_eq!(m.total_stuck_diagnosed, 4);
                assert!(m.total_blocked_ticks > 0);
                assert!(m.total_reports_refused > 0);
                assert_eq!(m.total_generated_differential_verified, 10);
                assert_eq!(m.total_plans_verified, 10);
                if cfg!(feature = "adapters") {
                    assert!(m.total_splices_admitted >= 220);
                    assert!(m.total_adapter_validation_failures > 0);
                    assert!(m.total_adapter_capability_failures > 0);
                    assert!(m.total_adapter_timeout_failures > 0);
                    assert!(m.total_adapter_cancelled_jobs > 0);
                    assert_eq!(m.total_artifact_faults_verified, 500);
                } else {
                    assert_eq!(m.total_artifact_faults_verified, 0);
                }
                if cfg!(feature = "file-store") {
                    assert_eq!(m.total_file_store_runs_verified, 1);
                } else {
                    assert_eq!(m.total_file_store_runs_verified, 0);
                }
                if cfg!(all(feature = "adapters", feature = "file-store")) {
                    assert!(m.total_confluence_trials_passed >= 1300);
                } else {
                    assert!(m.total_confluence_trials_passed >= 700);
                }
            }),
            Ok(())
        );
    }

    use symbiote_context::{ContextId, MAX_CONTEXT_ITEMS};
    use symbiote_event_log::EventId;
    use symbiote_kernel::{
        INITIAL_REVISION_ID, KernelToken, ROOT_SCOPE_ID, ScopeDrainState, ScopeOutputState,
        ScopeRollup, UnmatchedDataToken,
    };
    use symbiote_petri::{MAX_TRANSITIONS, PlaceId};
    use symbiote_scheduler::Capacity;

    use super::super::{
        ContinuousSweepMetrics, check_and_record_composite_overflow, check_and_record_context_join,
        check_and_record_deep, check_and_record_demo, check_and_record_generated,
        check_and_record_loop_retry, check_and_record_nested_terminal, check_and_record_overflow,
        check_and_record_plan, check_and_record_scheduler, check_and_record_splice_race,
        verify_guarded_report,
    };
    use crate::boundary_chaos::SpliceCeilingKind;
    use crate::guarded_branching::{
        BranchSelection, CAP_GUARD_PATH_ALPHA, CAP_GUARD_PATH_BETA, GuardedBranchReport,
        GuardedOutcome, TAG_CONTROL_DENY, TAG_PATH_UNMATCHED,
    };
    use crate::oracle::OracleError;
    use crate::scenario::{SimError, SimReport};
    use crate::scheduler_stress::{PolicyRunReport, RankerKind};

    fn dummy_rollup() -> ScopeRollup {
        ScopeRollup {
            scope_id: ROOT_SCOPE_ID,
            parent: None,
            session_id: None,
            revision: INITIAL_REVISION_ID,
            open_jobs: 0,
            completed_jobs: 0,
            output_state: ScopeOutputState::Returned,
            drain_state: ScopeDrainState::Drained,
        }
    }

    fn base_sim_report(
        ctx: Vec<String>,
        splices: usize,
        rejected: usize,
        scopes: usize,
    ) -> SimReport {
        SimReport {
            seed: SimSeed(1),
            seed_triple: crate::rng::SimulationSeedTriple::from_single_seed(1),
            ticks: 1,
            accepted_events: 1,
            rejected_events: 0,
            crashes_recovered: 0,
            store_faults_recovered: 0,
            splices_admitted: splices,
            splices_rejected: rejected,
            retries_executed: 0,
            cancel_races_tested: 0,
            confluence_trials_passed: 1,
            final_context_items: ctx,
            scope_rollup: vec![dummy_rollup(); scopes],
        }
    }

    fn mismatch(field: &'static str) -> Result<(), SimError> {
        Err(SimError::Oracle(OracleError::StateMismatch { field }))
    }

    #[test]
    fn rejects_invalid_demo_deep_overflow_and_scheduler_reports() {
        let mut metrics = ContinuousSweepMetrics::empty(SimSeed(1), 1, 1);
        let ok_ctx = vec!["ok".to_owned()];

        let bad_demo_ctx = base_sim_report(vec!["bad".to_owned()], 2, 0, 2);
        let bad_demo_splices = base_sim_report(ok_ctx.clone(), 1, 0, 2);
        assert_eq!(
            check_and_record_demo(&bad_demo_ctx, &ok_ctx, &mut metrics),
            mismatch("demo_context")
        );
        assert_eq!(
            check_and_record_demo(&bad_demo_splices, &ok_ctx, &mut metrics),
            mismatch("demo_context")
        );

        let bad_deep_ctx = base_sim_report(vec!["bad".to_owned()], 2, 0, 5);
        let bad_deep_splices = base_sim_report(ok_ctx.clone(), 1, 0, 5);
        let bad_deep_scopes = base_sim_report(ok_ctx.clone(), 2, 0, 4);
        assert_eq!(
            check_and_record_deep(&bad_deep_ctx, &ok_ctx, &mut metrics),
            mismatch("deep_hierarchy")
        );
        assert_eq!(
            check_and_record_deep(&bad_deep_splices, &ok_ctx, &mut metrics),
            mismatch("deep_hierarchy")
        );
        assert_eq!(
            check_and_record_deep(&bad_deep_scopes, &ok_ctx, &mut metrics),
            mismatch("deep_hierarchy")
        );

        let bad_ovf_admit = base_sim_report(ok_ctx.clone(), 0, 1, 1);
        let bad_ovf_rej = base_sim_report(ok_ctx.clone(), 1, 0, 1);
        assert_eq!(
            check_and_record_overflow(&bad_ovf_admit, &mut metrics),
            mismatch("concurrent_splice_overflow")
        );
        assert_eq!(
            check_and_record_overflow(&bad_ovf_rej, &mut metrics),
            mismatch("concurrent_splice_overflow")
        );

        let bad_sched_ctx = PolicyRunReport {
            capacity: Capacity::const_new::<2>(),
            ranker: RankerKind::CausalFifo,
            ticks: 1,
            blocked_ticks: 0,
            saturated_blocked_ticks: 0,
            max_admitted_observed: 2,
            max_queued_observed: 0,
            crashes_recovered: 0,
            store_faults_recovered: 0,
            confluence_trials_passed: 1,
            submitted_capabilities: Vec::new(),
            final_context_items: vec!["wrong".to_owned()],
        };
        let mut bad_sched_cap = bad_sched_ctx.clone();
        bad_sched_cap.final_context_items.clone_from(&ok_ctx);
        bad_sched_cap.max_admitted_observed = 3;
        assert_eq!(
            check_and_record_scheduler(&[bad_sched_ctx], &ok_ctx, &mut metrics),
            mismatch("scheduler_stress")
        );
        assert_eq!(
            check_and_record_scheduler(&[bad_sched_cap], &ok_ctx, &mut metrics),
            mismatch("scheduler_stress")
        );
    }

    #[test]
    fn rejects_invalid_guarded_branch_reports() {
        let ok_ctx = vec!["ok".to_owned()];
        let make_rep = |selection, outcome| GuardedBranchReport {
            seed: SimSeed(1),
            selection,
            ticks: 1,
            crashes_recovered: 0,
            store_faults_recovered: 0,
            confluence_trials_passed: 1,
            outcome,
        };
        assert_eq!(
            verify_guarded_report(
                &make_rep(
                    BranchSelection::Alpha,
                    GuardedOutcome::Completed {
                        executed_branches: vec![CAP_GUARD_PATH_ALPHA],
                        final_context_items: vec!["bad".to_owned()],
                    },
                ),
                &ok_ctx,
            ),
            mismatch("guarded_branching")
        );
        assert_eq!(
            verify_guarded_report(
                &make_rep(
                    BranchSelection::Alpha,
                    GuardedOutcome::Completed {
                        executed_branches: vec![CAP_GUARD_PATH_BETA],
                        final_context_items: ok_ctx.clone(),
                    },
                ),
                &ok_ctx,
            ),
            mismatch("guarded_branching")
        );
        assert_eq!(
            verify_guarded_report(
                &make_rep(
                    BranchSelection::UnmatchedRouter,
                    GuardedOutcome::Stuck { unmatched: Vec::new() }
                ),
                &ok_ctx,
            ),
            mismatch("guarded_branching")
        );
        assert_eq!(
            verify_guarded_report(
                &make_rep(
                    BranchSelection::UnmatchedControl,
                    GuardedOutcome::Stuck { unmatched: Vec::new() }
                ),
                &ok_ctx,
            ),
            mismatch("guarded_branching")
        );
        if let Ok(eid) = EventId::try_new(1, 1) {
            let wrong_router_tok = UnmatchedDataToken {
                session_id: symbiote_kernel::SessionId::const_new::<1>(),
                scope: ROOT_SCOPE_ID,
                place: PlaceId::const_new::<1>(),
                token_index: 0,
                token: KernelToken::new(eid, ContextId::const_new::<1>(), TAG_CONTROL_DENY),
            };
            let wrong_ctrl_tok = UnmatchedDataToken {
                session_id: symbiote_kernel::SessionId::const_new::<1>(),
                scope: ROOT_SCOPE_ID,
                place: PlaceId::const_new::<1>(),
                token_index: 0,
                token: KernelToken::new(eid, ContextId::const_new::<1>(), TAG_PATH_UNMATCHED),
            };
            assert_eq!(
                verify_guarded_report(
                    &make_rep(
                        BranchSelection::UnmatchedRouter,
                        GuardedOutcome::Stuck { unmatched: vec![wrong_router_tok] },
                    ),
                    &ok_ctx,
                ),
                mismatch("guarded_branching")
            );
            assert_eq!(
                verify_guarded_report(
                    &make_rep(
                        BranchSelection::UnmatchedControl,
                        GuardedOutcome::Stuck { unmatched: vec![wrong_ctrl_tok] },
                    ),
                    &ok_ctx,
                ),
                mismatch("guarded_branching")
            );
        }
        assert_eq!(
            verify_guarded_report(
                &make_rep(BranchSelection::Alpha, GuardedOutcome::Stuck { unmatched: Vec::new() }),
                &ok_ctx,
            ),
            mismatch("guarded_branching")
        );
    }

    #[test]
    fn rejects_invalid_nested_terminal_and_splice_race_reports() {
        use crate::boundary_chaos::BoundarySpliceRaceScenario;
        use crate::fault::FaultProfile;
        use crate::nested_terminal_chaos::NestedTerminalChaosScenario;

        let mut metrics = ContinuousSweepMetrics::empty(SimSeed(1), 1, 1);
        let ok_ctx = vec!["ok".to_owned()];

        if let Ok(mut nt) = NestedTerminalChaosScenario::new()
            .with_confluence_trials(1)
            .run(SimSeed(1), FaultProfile::clean())
        {
            nt.final_context_items = vec!["bad".to_owned()];
            assert_eq!(
                check_and_record_nested_terminal(&nt, &ok_ctx, &mut metrics),
                mismatch("nested_terminal_chaos")
            );
            nt.final_context_items.clone_from(&ok_ctx);
            nt.splices_admitted = 3;
            assert_eq!(
                check_and_record_nested_terminal(&nt, &ok_ctx, &mut metrics),
                mismatch("nested_terminal_chaos")
            );
            nt.splices_admitted = 4;
            let _ = nt.scope_rollup.pop();
            assert_eq!(
                check_and_record_nested_terminal(&nt, &ok_ctx, &mut metrics),
                mismatch("nested_terminal_chaos")
            );
        }

        if let Ok(mut sp) = BoundarySpliceRaceScenario::new().with_confluence_trials(1).run(
            SpliceCeilingKind::MaxTransitions,
            SimSeed(1),
            FaultProfile::clean(),
        ) {
            sp.splices_admitted = 1;
            assert_eq!(
                check_and_record_splice_race(SpliceCeilingKind::MaxTransitions, &sp, &mut metrics),
                mismatch("boundary_splice_race")
            );
            sp.splices_admitted = 2;
            sp.splices_rejected = 0;
            assert_eq!(
                check_and_record_splice_race(SpliceCeilingKind::MaxTransitions, &sp, &mut metrics),
                mismatch("boundary_splice_race")
            );
            sp.splices_rejected = 1;
            sp.final_transition_count = MAX_TRANSITIONS - 1;
            assert_eq!(
                check_and_record_splice_race(SpliceCeilingKind::MaxTransitions, &sp, &mut metrics),
                mismatch("boundary_splice_race")
            );
        }
    }

    #[test]
    fn rejects_invalid_loop_context_and_composite_overflow_reports() {
        use crate::boundary_chaos::{
            BoundaryCompositeOverflowScenario, BoundaryContextJoinScenario,
            BoundaryLoopAndRetryChaosScenario,
        };
        use crate::fault::FaultProfile;

        let mut metrics = ContinuousSweepMetrics::empty(SimSeed(1), 1, 1);
        let ok_ctx = vec!["ok".to_owned()];

        if let Ok(mut lr) = BoundaryLoopAndRetryChaosScenario::new()
            .with_confluence_trials(1)
            .run(SimSeed(1), FaultProfile::clean())
        {
            lr.loop_iterations = 3;
            assert_eq!(
                check_and_record_loop_retry(&lr, &mut metrics),
                mismatch("boundary_loop_retry")
            );
            lr.loop_iterations = 4;
            lr.splices_admitted = 3;
            assert_eq!(
                check_and_record_loop_retry(&lr, &mut metrics),
                mismatch("boundary_loop_retry")
            );
            lr.splices_admitted = 4;
            lr.cancel_observed_timeout_verified = false;
            assert_eq!(
                check_and_record_loop_retry(&lr, &mut metrics),
                mismatch("boundary_loop_retry")
            );
        }

        if let Ok(mut cj) = BoundaryContextJoinScenario::new()
            .with_confluence_trials(1)
            .run(SimSeed(1), FaultProfile::clean())
        {
            cj.final_context_len = MAX_CONTEXT_ITEMS - 1;
            assert_eq!(
                check_and_record_context_join(&cj, &mut metrics),
                mismatch("boundary_context_join")
            );
        }

        if let Ok(mut ovf) = BoundaryCompositeOverflowScenario::new()
            .with_confluence_trials(1)
            .run(SimSeed(1), FaultProfile::clean())
        {
            ovf.composite_entry_rejections = 1;
            assert_eq!(
                check_and_record_composite_overflow(&ovf, &ok_ctx, &mut metrics),
                mismatch("boundary_composite_overflow")
            );
            ovf.composite_entry_rejections = 2;
            ovf.atomic_join_overflow_rejections = 0;
            assert_eq!(
                check_and_record_composite_overflow(&ovf, &ok_ctx, &mut metrics),
                mismatch("boundary_composite_overflow")
            );
            ovf.atomic_join_overflow_rejections = 1;
            ovf.splices_admitted = 1;
            assert_eq!(
                check_and_record_composite_overflow(&ovf, &ok_ctx, &mut metrics),
                mismatch("boundary_composite_overflow")
            );
            ovf.splices_admitted = 2;
            ovf.final_context_items = vec!["bad".to_owned()];
            assert_eq!(
                check_and_record_composite_overflow(&ovf, &ok_ctx, &mut metrics),
                mismatch("boundary_composite_overflow")
            );
        }
    }

    #[test]
    fn rejects_invalid_generated_plan_file_store_and_adapter_reports() {
        use crate::generator::run_generated_workflow_chaos;
        use crate::plan_chaos::run_plan_to_petri_chaos;

        let mut metrics = ContinuousSweepMetrics::empty(SimSeed(1), 1, 1);

        if let Ok(mut gen_rep) = run_generated_workflow_chaos(1) {
            gen_rep.differential_policy_verified = false;
            assert_eq!(
                check_and_record_generated(&gen_rep, &mut metrics),
                mismatch("generated_workflow_chaos")
            );
        }

        if let Ok(mut plan) = run_plan_to_petri_chaos(1) {
            plan.differential_capacity_verified = false;
            assert_eq!(check_and_record_plan(&plan, &mut metrics), mismatch("plan_to_petri_chaos"));
        }

        #[cfg(feature = "file-store")]
        {
            use super::super::check_and_record_file_store;
            use crate::file_store_chaos::FileStoreChaosReport;

            let mut fs = FileStoreChaosReport {
                seed: SimSeed(1),
                ticks: 1,
                disk_reopens: 0,
                splices_admitted: 2,
                reports_refused: 0,
                corruption_probes_rejected: 0,
                in_memory_parity_verified: false,
                contexts_snapshot_round_trip_verified: true,
                confluence_trials_passed: 1,
                final_context_items: Vec::new(),
            };
            assert_eq!(
                check_and_record_file_store(&fs, &mut metrics),
                mismatch("file_store_chaos")
            );
            fs.in_memory_parity_verified = true;
            fs.contexts_snapshot_round_trip_verified = false;
            assert_eq!(
                check_and_record_file_store(&fs, &mut metrics),
                mismatch("file_store_chaos")
            );
        }

        #[cfg(feature = "adapters")]
        {
            use super::super::{check_and_record_adapter, check_and_record_concurrent};
            use crate::adapter_chaos::run_llm_adapter_chaos;
            use crate::concurrent_adapter_chaos::run_concurrent_llm_adapter_chaos;
            use crate::fault::FaultProfile;

            let ok_ctx = vec!["ok".to_owned()];
            if let Ok(mut ad) = run_llm_adapter_chaos(1, FaultProfile::clean()) {
                ad.final_context_items = vec!["bad".to_owned()];
                assert_eq!(
                    check_and_record_adapter(&ad, &ok_ctx, "cli_adapter", &mut metrics),
                    mismatch("cli_adapter")
                );
                ad.final_context_items.clone_from(&ok_ctx);
                ad.splices_admitted = 0;
                assert_eq!(
                    check_and_record_adapter(&ad, &ok_ctx, "llm_adapter", &mut metrics),
                    mismatch("llm_adapter")
                );
            }

            if let Ok(mut conc) = run_concurrent_llm_adapter_chaos(1, FaultProfile::clean()) {
                conc.final_context_items = vec!["bad".to_owned()];
                assert_eq!(
                    check_and_record_concurrent(
                        &conc,
                        &ok_ctx,
                        "concurrent_cli_adapter",
                        &mut metrics,
                    ),
                    mismatch("concurrent_cli_adapter")
                );
            }
        }
    }
}
