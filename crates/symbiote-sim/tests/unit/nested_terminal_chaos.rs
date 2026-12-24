use symbiote_scheduler::Capacity;

use super::{
    EXPECTED_NESTED_TERMINAL_CONTEXT, NestedTerminalChaosScenario,
    run_nested_terminal_chaos_scenario,
};
use crate::fault::FaultProfile;
use crate::rng::SimSeed;

fn expected_context() -> Vec<String> {
    EXPECTED_NESTED_TERMINAL_CONTEXT.iter().map(|s| (*s).to_owned()).collect()
}

mod nested_terminal_chaos_scenario {
    use super::*;

    #[test]
    fn clean_run_executes_post_exit_splices_nested_terminal_composites_and_rejects_bad_splice() {
        let scenario = NestedTerminalChaosScenario::default()
            .with_capacity(Capacity::const_new::<4>())
            .with_confluence_trials(8)
            .with_max_ticks(2048);
        let report = scenario.run(SimSeed(1), FaultProfile::clean());
        assert_eq!(
            report.map(|rep| {
                assert_eq!(rep.final_context_items, expected_context());
                assert_eq!(rep.splices_admitted, 4);
                assert!(rep.post_exit_splices_admitted >= 3);
                assert!(rep.post_exit_composite_entries >= 1);
                assert_eq!(rep.splices_rejected, 1);
                assert_eq!(rep.terminal_in_degree_rejections, 1);
                assert_eq!(rep.crashes_recovered, 0);
                assert_eq!(rep.store_faults_recovered, 0);
                assert_eq!(rep.rejected_events, 0);
                assert_eq!(rep.confluence_trials_passed, 8);
                assert_eq!(rep.scope_rollup.len(), 6);
            }),
            Ok(())
        );
    }

    #[test]
    fn chaos_sweep_holds_invariants_across_nested_terminals_and_post_exit_splices() {
        let mut total_post_exit_splices = 0usize;
        let mut total_post_exit_composites = 0usize;
        let mut total_terminal_rejections = 0usize;
        let mut total_crashes = 0usize;
        let mut total_store_faults = 0usize;
        let mut total_retries = 0usize;
        let mut total_submitted_cancels = 0usize;
        let mut total_running_cancels = 0usize;

        for seed in 1u64..=24 {
            let report = run_nested_terminal_chaos_scenario(seed, FaultProfile::chaos());
            assert_eq!(
                report.map(|rep| {
                    assert_eq!(rep.final_context_items, expected_context());
                    assert_eq!(rep.splices_admitted, 4);
                    assert!(rep.post_exit_splices_admitted >= 1);
                    assert!(rep.post_exit_composite_entries >= 1);
                    assert_eq!(rep.scope_rollup.len(), 6);
                    total_post_exit_splices += rep.post_exit_splices_admitted;
                    total_post_exit_composites += rep.post_exit_composite_entries;
                    total_terminal_rejections += rep.terminal_in_degree_rejections;
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                    total_retries += rep.retries_executed;
                    total_submitted_cancels += rep.submitted_cancels_tested;
                    total_running_cancels += rep.running_cancels_tested;
                }),
                Ok(())
            );
        }

        assert!(total_post_exit_splices >= 24);
        assert!(total_post_exit_composites >= 24);
        assert!(total_terminal_rejections > 0);
        assert!(total_crashes > 0);
        assert!(total_store_faults > 0);
        assert!(total_retries > 0);
        assert!(total_submitted_cancels > 0);
        assert!(total_running_cancels > 0);
    }

    #[test]
    fn enforces_tick_budget_zero_confluence_crash_recovery_and_rollup_invariants() {
        use symbiote_kernel::{
            INITIAL_REVISION_ID, ROOT_SCOPE_ID, ScopeDrainState, ScopeInstanceId, ScopeOutputState,
            ScopeRollup,
        };

        use super::super::{check_drain_consistency_rollups, validate_nested_terminal_rollup};
        use crate::fault::Percent;
        use crate::oracle::OracleError;
        use crate::scenario::SimError;

        // Tick budget limit halts deterministically.
        assert_eq!(
            NestedTerminalChaosScenario::new()
                .with_max_ticks(2)
                .run(SimSeed(1), FaultProfile::clean()),
            Err(SimError::TickBudgetExceeded { limit: 2 })
        );

        // Crash recovery with confluence_trials == 0 skips mid-flight confluence cleanly.
        let crash_only =
            FaultProfile { crash_recover_pct: Percent::HUNDRED, ..FaultProfile::clean() };
        let res = NestedTerminalChaosScenario::new()
            .with_confluence_trials(0)
            .run(SimSeed(1), crash_only);
        assert!(matches!(res, Ok(ref rep) if rep.crashes_recovered > 0));

        // Rollup negative controls.
        let make_scope = |id, parent, output_state, drain_state, open_jobs| ScopeRollup {
            scope_id: id,
            parent,
            session_id: None,
            revision: INITIAL_REVISION_ID,
            open_jobs,
            completed_jobs: 0,
            output_state,
            drain_state,
        };
        let valid_root = make_scope(
            ROOT_SCOPE_ID,
            None,
            ScopeOutputState::Returned,
            ScopeDrainState::Drained,
            0,
        );
        assert_eq!(
            validate_nested_terminal_rollup(&[valid_root]),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "nested_terminal_rollup" }))
        );
        let mut wrong_root = vec![valid_root; 6];
        wrong_root[0].scope_id = ScopeInstanceId::const_new::<2>();
        assert_eq!(
            validate_nested_terminal_rollup(&wrong_root),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "nested_terminal_rollup" }))
        );
        let mut pending_out = vec![valid_root; 6];
        pending_out[1].output_state = ScopeOutputState::Pending;
        assert_eq!(
            validate_nested_terminal_rollup(&pending_out),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "nested_terminal_rollup" }))
        );
        let mut active_drain = vec![valid_root; 6];
        active_drain[1].drain_state = ScopeDrainState::Active;
        assert_eq!(
            validate_nested_terminal_rollup(&active_drain),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "nested_terminal_rollup" }))
        );
        let mut open_job = vec![valid_root; 6];
        open_job[1].open_jobs = 1;
        assert_eq!(
            validate_nested_terminal_rollup(&open_job),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "nested_terminal_rollup" }))
        );

        // Drain consistency negative controls.
        let drained_with_open = make_scope(
            ROOT_SCOPE_ID,
            None,
            ScopeOutputState::Returned,
            ScopeDrainState::Drained,
            1,
        );
        assert_eq!(
            check_drain_consistency_rollups(&[drained_with_open]),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "scope_drain_open_jobs" }))
        );
        let active_child_drained_parent = vec![
            valid_root,
            make_scope(
                ScopeInstanceId::const_new::<2>(),
                Some(ROOT_SCOPE_ID),
                ScopeOutputState::Pending,
                ScopeDrainState::Active,
                0,
            ),
        ];
        assert_eq!(
            check_drain_consistency_rollups(&active_child_drained_parent),
            Err(SimError::Oracle(OracleError::StateMismatch {
                field: "scope_drain_parent_propagation",
            }))
        );
    }

    #[test]
    #[ignore = "500-seed Wave 2 release chaos sweep; invoke with --ignored"]
    fn stress_500_seeds_nested_terminal_chaos() {
        let scenario = NestedTerminalChaosScenario::new().with_confluence_trials(6);
        let mut total_ticks = 0usize;
        let mut total_crashes = 0usize;
        let mut total_store_faults = 0usize;
        let mut total_post_exit = 0usize;
        let mut total_post_exit_comps = 0usize;
        let mut total_rejections = 0usize;
        let mut total_retries = 0usize;
        let mut total_cancels = 0usize;
        let mut total_submitted_cancels = 0usize;
        let mut total_running_cancels = 0usize;
        let mut total_confluence = 0usize;

        for seed in 1u64..=500 {
            let report = scenario.run(SimSeed(seed), FaultProfile::chaos());
            assert_eq!(
                report.map(|rep| {
                    assert_eq!(rep.final_context_items, expected_context());
                    assert_eq!(rep.splices_admitted, 4);
                    total_ticks += rep.ticks;
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                    total_post_exit += rep.post_exit_splices_admitted;
                    total_post_exit_comps += rep.post_exit_composite_entries;
                    total_rejections += rep.terminal_in_degree_rejections;
                    total_retries += rep.retries_executed;
                    total_cancels += rep.cancel_races_tested;
                    total_submitted_cancels += rep.submitted_cancels_tested;
                    total_running_cancels += rep.running_cancels_tested;
                    total_confluence += rep.confluence_trials_passed;
                }),
                Ok(()),
                "seed {seed} failed"
            );
        }
        println!(
            "WAVE4-NT 500 seeds: ticks={total_ticks} crashes={total_crashes} store_faults={total_store_faults} post_exit_splices={total_post_exit} post_exit_composites={total_post_exit_comps} term_rejections={total_rejections} retries={total_retries} cancels={total_cancels} submitted_cancels={total_submitted_cancels} running_cancels={total_running_cancels} confluence={total_confluence}"
        );
    }
}
