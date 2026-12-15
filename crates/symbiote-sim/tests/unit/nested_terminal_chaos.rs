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
