use proptest::prelude::*;
use symbiote_context::{ContextId, MAX_CONTEXT_ITEMS};
use symbiote_event_log::EventId;
use symbiote_kernel::{
    INITIAL_REVISION_ID, KernelToken, ROOT_SCOPE_ID, ScopeDrainState, ScopeOutputState,
    ScopeRollup, SessionId, UnmatchedDataToken,
};
use symbiote_petri::{MAX_TRANSITIONS, PlaceId};
use symbiote_scheduler::Capacity;

use super::{
    ContinuousSweepMetrics, check_and_record_composite_overflow, check_and_record_context_join,
    check_and_record_deep, check_and_record_demo, check_and_record_generated,
    check_and_record_loop_retry, check_and_record_nested_terminal, check_and_record_overflow,
    check_and_record_plan, check_and_record_scheduler, check_and_record_splice_race,
    ensure_sweep_state, run_continuous_sweep, run_continuous_sweep_with_seeds,
    verify_guarded_report,
};
use crate::SimError;
use crate::boundary_chaos::{
    BoundaryCompositeOverflowScenario, BoundaryContextJoinScenario,
    BoundaryLoopAndRetryChaosScenario, BoundarySpliceRaceScenario, SpliceCeilingKind,
};
use crate::fault::FaultProfile;
use crate::generator::run_generated_workflow_chaos;
use crate::guarded_branching::{
    BranchSelection, CAP_GUARD_PATH_ALPHA, CAP_GUARD_PATH_BETA, GuardedBranchReport,
    GuardedOutcome, TAG_CONTROL_DENY, TAG_PATH_UNMATCHED,
};
use crate::nested_terminal_chaos::NestedTerminalChaosScenario;
use crate::oracle::OracleError;
use crate::plan_chaos::run_plan_to_petri_chaos;
use crate::rng::{SimSeed, SimulationSeedTriple};
use crate::scenario::SimReport;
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
    seed: u64,
    ctx: Vec<String>,
    splices: usize,
    rejected: usize,
    scopes: usize,
) -> SimReport {
    SimReport {
        seed: SimSeed(seed),
        seed_triple: SimulationSeedTriple::from_single_seed(seed),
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

mod run_continuous_sweep {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn reproduces_identical_metrics_for_any_start_seed(seed in any::<u64>()) {
            let first = run_continuous_sweep(seed, 2, 2, FaultProfile::chaos());
            let second = run_continuous_sweep(seed, 2, 2, FaultProfile::chaos());
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok());

            // Explicit seed-triple sweep agrees and succeeds.
            let triple_res = run_continuous_sweep_with_seeds(
                SimulationSeedTriple::from_single_seed(seed),
                1,
                1,
                FaultProfile::clean(),
            );
            prop_assert!(triple_res.is_ok());
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]

        #[test]
        fn sweep_report_checkers_reject_every_invariant_violation_fail_closed(seed in 1u64..1000) {
            let mut m = ContinuousSweepMetrics::empty(SimSeed(seed), 1, 1);
            let ok_ctx = vec!["ok".to_owned()];
            prop_assert_eq!(
                ensure_sweep_state(false, "bad"),
                Err(SimError::Oracle(OracleError::StateMismatch { field: "bad" })),
            );

            // Demo, deep-hierarchy, overflow, and scheduler report rejections.
            prop_assert!(check_and_record_demo(&base_sim_report(seed, vec!["bad".to_owned()], 2, 0, 2), &ok_ctx, &mut m).is_err());
            prop_assert!(check_and_record_demo(&base_sim_report(seed, ok_ctx.clone(), 1, 0, 2), &ok_ctx, &mut m).is_err());
            prop_assert!(check_and_record_deep(&base_sim_report(seed, vec!["bad".to_owned()], 2, 0, 5), &ok_ctx, &mut m).is_err());
            prop_assert!(check_and_record_deep(&base_sim_report(seed, ok_ctx.clone(), 1, 0, 5), &ok_ctx, &mut m).is_err());
            prop_assert!(check_and_record_deep(&base_sim_report(seed, ok_ctx.clone(), 2, 0, 4), &ok_ctx, &mut m).is_err());
            prop_assert!(check_and_record_overflow(&base_sim_report(seed, ok_ctx.clone(), 0, 1, 1), &mut m).is_err());
            prop_assert!(check_and_record_overflow(&base_sim_report(seed, ok_ctx.clone(), 1, 0, 1), &mut m).is_err());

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
            prop_assert!(check_and_record_scheduler(&[bad_sched_ctx], &ok_ctx, &mut m).is_err());
            prop_assert!(check_and_record_scheduler(&[bad_sched_cap], &ok_ctx, &mut m).is_err());

            // Guarded report mismatches across Completed, Stuck, and cross-paired outcomes.
            let make_guarded = |selection, outcome| GuardedBranchReport {
                seed: SimSeed(seed),
                selection,
                ticks: 1,
                crashes_recovered: 0,
                store_faults_recovered: 0,
                confluence_trials_passed: 1,
                outcome,
            };
            let r1 = verify_guarded_report(
                &make_guarded(
                    BranchSelection::Alpha,
                    GuardedOutcome::Completed {
                        executed_branches: vec![CAP_GUARD_PATH_ALPHA],
                        final_context_items: vec!["bad".to_owned()],
                    },
                ),
                &ok_ctx,
            );
            prop_assert!(r1.is_err());
            let r2 = verify_guarded_report(
                &make_guarded(
                    BranchSelection::Alpha,
                    GuardedOutcome::Completed {
                        executed_branches: vec![CAP_GUARD_PATH_BETA],
                        final_context_items: ok_ctx.clone(),
                    },
                ),
                &ok_ctx,
            );
            prop_assert!(r2.is_err());
            let r3 = verify_guarded_report(
                &make_guarded(
                    BranchSelection::UnmatchedRouter,
                    GuardedOutcome::Stuck { unmatched: Vec::new() },
                ),
                &ok_ctx,
            );
            prop_assert!(r3.is_err());
            let r4 = verify_guarded_report(
                &make_guarded(
                    BranchSelection::UnmatchedControl,
                    GuardedOutcome::Stuck { unmatched: Vec::new() },
                ),
                &ok_ctx,
            );
            prop_assert!(r4.is_err());
            if let Ok(eid) = EventId::try_new(1, 1) {
                let wrong_router = UnmatchedDataToken {
                    session_id: SessionId::const_new::<1>(),
                    scope: ROOT_SCOPE_ID,
                    place: PlaceId::const_new::<1>(),
                    token_index: 0,
                    token: KernelToken::new(eid, ContextId::const_new::<1>(), TAG_CONTROL_DENY),
                };
                let wrong_ctrl = UnmatchedDataToken {
                    token: KernelToken::new(eid, ContextId::const_new::<1>(), TAG_PATH_UNMATCHED),
                    ..wrong_router
                };
                let r5 = verify_guarded_report(
                    &make_guarded(
                        BranchSelection::UnmatchedRouter,
                        GuardedOutcome::Stuck { unmatched: vec![wrong_router] },
                    ),
                    &ok_ctx,
                );
                prop_assert!(r5.is_err());
                let r6 = verify_guarded_report(
                    &make_guarded(
                        BranchSelection::UnmatchedControl,
                        GuardedOutcome::Stuck { unmatched: vec![wrong_ctrl] },
                    ),
                    &ok_ctx,
                );
                prop_assert!(r6.is_err());
            }
            let r7 = verify_guarded_report(
                &make_guarded(
                    BranchSelection::Alpha,
                    GuardedOutcome::Stuck { unmatched: Vec::new() },
                ),
                &ok_ctx,
            );
            prop_assert!(r7.is_err());

            // Mutated nested-terminal, boundary, generated, plan, file-store, and adapter reports.
            if let Ok(mut nt) = NestedTerminalChaosScenario::new()
                .with_confluence_trials(1)
                .run(SimSeed(seed), FaultProfile::clean())
            {
                nt.final_context_items = vec!["bad".to_owned()];
                prop_assert!(check_and_record_nested_terminal(&nt, &ok_ctx, &mut m).is_err());
                nt.final_context_items.clone_from(&ok_ctx);
                nt.splices_admitted = 3;
                prop_assert!(check_and_record_nested_terminal(&nt, &ok_ctx, &mut m).is_err());
                nt.splices_admitted = 4;
                let _ = nt.scope_rollup.pop();
                prop_assert!(check_and_record_nested_terminal(&nt, &ok_ctx, &mut m).is_err());
            }
            if let Ok(mut sp) = BoundarySpliceRaceScenario::new().with_confluence_trials(1).run(
                SpliceCeilingKind::MaxTransitions,
                SimSeed(seed),
                FaultProfile::clean(),
            ) {
                sp.splices_admitted = 1;
                prop_assert!(check_and_record_splice_race(SpliceCeilingKind::MaxTransitions, &sp, &mut m).is_err());
                sp.splices_admitted = 2;
                sp.splices_rejected = 0;
                prop_assert!(check_and_record_splice_race(SpliceCeilingKind::MaxTransitions, &sp, &mut m).is_err());
                sp.splices_rejected = 1;
                sp.final_transition_count = MAX_TRANSITIONS - 1;
                prop_assert!(check_and_record_splice_race(SpliceCeilingKind::MaxTransitions, &sp, &mut m).is_err());
            }
            if let Ok(mut lr) = BoundaryLoopAndRetryChaosScenario::new()
                .with_confluence_trials(1)
                .run(SimSeed(seed), FaultProfile::clean())
            {
                lr.loop_iterations = 3;
                prop_assert!(check_and_record_loop_retry(&lr, &mut m).is_err());
                lr.loop_iterations = 4;
                lr.splices_admitted = 3;
                prop_assert!(check_and_record_loop_retry(&lr, &mut m).is_err());
                lr.splices_admitted = 4;
                lr.cancel_observed_timeout_verified = false;
                prop_assert!(check_and_record_loop_retry(&lr, &mut m).is_err());
            }
            if let Ok(mut cj) = BoundaryContextJoinScenario::new()
                .with_confluence_trials(1)
                .run(SimSeed(seed), FaultProfile::clean())
            {
                cj.final_context_len = MAX_CONTEXT_ITEMS - 1;
                prop_assert!(check_and_record_context_join(&cj, &mut m).is_err());
            }
            if let Ok(mut ovf) = BoundaryCompositeOverflowScenario::new()
                .with_confluence_trials(1)
                .run(SimSeed(seed), FaultProfile::clean())
            {
                ovf.composite_entry_rejections = 1;
                prop_assert!(check_and_record_composite_overflow(&ovf, &ok_ctx, &mut m).is_err());
                ovf.composite_entry_rejections = 2;
                ovf.atomic_join_overflow_rejections = 0;
                prop_assert!(check_and_record_composite_overflow(&ovf, &ok_ctx, &mut m).is_err());
                ovf.atomic_join_overflow_rejections = 1;
                ovf.splices_admitted = 1;
                prop_assert!(check_and_record_composite_overflow(&ovf, &ok_ctx, &mut m).is_err());
                ovf.splices_admitted = 2;
                ovf.final_context_items = vec!["bad".to_owned()];
                prop_assert!(check_and_record_composite_overflow(&ovf, &ok_ctx, &mut m).is_err());
            }
            if let Ok(mut gen_rep) = run_generated_workflow_chaos(seed) {
                gen_rep.differential_policy_verified = false;
                prop_assert!(check_and_record_generated(&gen_rep, &mut m).is_err());
            }
            if let Ok(mut plan) = run_plan_to_petri_chaos(seed) {
                plan.differential_capacity_verified = false;
                prop_assert!(check_and_record_plan(&plan, &mut m).is_err());
            }
            #[cfg(feature = "file-store")]
            {
                let mut fs = crate::file_store_chaos::FileStoreChaosReport {
                    seed: SimSeed(seed),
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
                prop_assert!(super::super::check_and_record_file_store(&fs, &mut m).is_err());
                fs.in_memory_parity_verified = true;
                fs.contexts_snapshot_round_trip_verified = false;
                prop_assert!(super::super::check_and_record_file_store(&fs, &mut m).is_err());
            }
            #[cfg(feature = "adapters")]
            {
                if let Ok(mut ad) = crate::adapter_chaos::run_llm_adapter_chaos(seed, FaultProfile::clean()) {
                    ad.final_context_items = vec!["bad".to_owned()];
                    prop_assert!(super::super::check_and_record_adapter(&ad, &ok_ctx, "cli_adapter", &mut m).is_err());
                    ad.final_context_items.clone_from(&ok_ctx);
                    ad.splices_admitted = 0;
                    prop_assert!(super::super::check_and_record_adapter(&ad, &ok_ctx, "llm_adapter", &mut m).is_err());
                }
                if let Ok(mut conc) = crate::concurrent_adapter_chaos::run_concurrent_llm_adapter_chaos(seed, FaultProfile::clean()) {
                    conc.final_context_items = vec!["bad".to_owned()];
                    prop_assert!(super::super::check_and_record_concurrent(&conc, &ok_ctx, "concurrent_cli_adapter", &mut m).is_err());
                }
            }
        }
    }
}
