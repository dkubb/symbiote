use symbiote_context::MAX_CONTEXT_ITEMS;
use symbiote_kernel::SpliceRejectionReason;
use symbiote_petri::{MAX_PLACES, MAX_TRANSITIONS};

use super::{
    BoundaryCompositeOverflowScenario, BoundaryContextJoinScenario,
    BoundaryLoopAndRetryChaosScenario, BoundarySpliceRaceScenario,
    EXPECTED_COMPOSITE_OVERFLOW_CONTEXT, SpliceCeilingKind,
    run_boundary_composite_overflow_scenario, run_boundary_context_join_scenario,
    run_boundary_loop_retry_scenario, run_boundary_splice_race_scenario,
};
use crate::fault::FaultProfile;
use crate::rng::SimSeed;

mod boundary_splice_race_scenario {
    use super::*;

    #[test]
    fn max_places_race_rejects_overflow_and_admits_smaller_followup_splice() {
        let mut total_crashes = 0usize;
        let mut total_store_faults = 0usize;
        for seed in 1u64..=12 {
            let res = run_boundary_splice_race_scenario(
                SpliceCeilingKind::MaxPlaces,
                seed,
                FaultProfile::chaos(),
            );
            assert_eq!(
                res.map(|rep| {
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.splices_rejected, 1);
                    assert_eq!(
                        rep.rejection_reasons,
                        vec![SpliceRejectionReason::PlaceLimitExceeded]
                    );
                    assert!(rep.final_place_count <= MAX_PLACES);
                    assert!(rep.final_place_count >= MAX_PLACES - 8);
                    assert_eq!(
                        rep.final_context_items,
                        vec![
                            "goal", "start", "wait-1", "wait-2", "small-c", "small", "small",
                            "small", "small", "small", "small", "small", "small"
                        ]
                    );
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                }),
                Ok(())
            );
        }
        assert!(total_crashes > 0);
        assert!(total_store_faults > 0);
    }

    #[test]
    fn max_transitions_race_rejects_overflow_and_hits_exact_transition_ceiling() {
        let mut total_crashes = 0usize;
        let mut total_store_faults = 0usize;
        for seed in 1u64..=12 {
            let res = run_boundary_splice_race_scenario(
                SpliceCeilingKind::MaxTransitions,
                seed,
                FaultProfile::chaos(),
            );
            assert_eq!(
                res.map(|rep| {
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.splices_rejected, 1);
                    assert_eq!(
                        rep.rejection_reasons,
                        vec![SpliceRejectionReason::TransitionLimitExceeded]
                    );
                    assert_eq!(rep.final_transition_count, MAX_TRANSITIONS);
                    assert_eq!(
                        rep.final_context_items,
                        vec!["goal", "start", "wait-1", "wait-2", "small-c", "small", "small"]
                    );
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                }),
                Ok(())
            );
        }
        assert!(total_crashes > 0);
        assert!(total_store_faults > 0);
    }
}

mod boundary_loop_and_retry_chaos_scenario {
    use super::*;

    #[test]
    fn cyclic_workflow_runs_four_iterations_length_4_retry_chain_and_all_phase_cancels() {
        let mut total_crashes = 0usize;
        let mut total_store_faults = 0usize;
        for seed in 1u64..=12 {
            let res = run_boundary_loop_retry_scenario(seed, FaultProfile::chaos());
            assert_eq!(
                res.map(|rep| {
                    assert_eq!(rep.loop_iterations, 4);
                    assert_eq!(rep.splices_admitted, 4);
                    assert!(rep.max_retry_chain_len >= 4);
                    assert!(rep.invalid_cancels_refused >= 4);
                    assert!(rep.cancel_observed_timeout_verified);
                    assert!(rep.max_causal_depth >= 40);
                    assert_eq!(rep.scope_rollup.len(), 5);
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                }),
                Ok(())
            );
        }
        assert!(total_crashes > 0);
        assert!(total_store_faults > 0);
    }
}

mod boundary_context_join_scenario {
    use super::*;

    #[test]
    fn exact_256_composite_and_atomic_joins_complete_and_reject_257_side_overflow() {
        let mut total_crashes = 0usize;
        let mut total_store_faults = 0usize;
        let mut total_overflow_rejections = 0usize;
        for seed in 1u64..=12 {
            let res = run_boundary_context_join_scenario(seed, FaultProfile::chaos());
            assert_eq!(
                res.map(|rep| {
                    assert_eq!(rep.final_context_len, MAX_CONTEXT_ITEMS);
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                    total_overflow_rejections += rep.overflow_validation_rejections;
                }),
                Ok(())
            );
        }
        assert!(total_crashes > 0);
        assert!(total_store_faults > 0);
        assert!(total_overflow_rejections > 0);
    }

    #[test]
    fn composite_join_overflow_isolates_root_and_nested_terminal_branches_under_chaos() {
        let expected: Vec<String> =
            EXPECTED_COMPOSITE_OVERFLOW_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
        let mut total_crashes = 0usize;
        let mut total_store_faults = 0usize;
        let mut total_post_exit_rejections = 0usize;

        let clean = run_boundary_composite_overflow_scenario(1, FaultProfile::clean());
        assert_eq!(
            clean.map(|rep| {
                assert_eq!(rep.store_faults_recovered, 0);
                assert_eq!(rep.composite_entry_rejections, 2);
                assert_eq!(rep.post_exit_composite_entry_rejections, 1);
                assert_eq!(rep.atomic_join_overflow_rejections, 1);
                assert_eq!(rep.splices_admitted, 2);
                assert_eq!(rep.scope_rollup.len(), 2);
                assert_eq!(rep.final_context_items, expected);
            }),
            Ok(())
        );

        for seed in 1u64..=16 {
            let res = run_boundary_composite_overflow_scenario(seed, FaultProfile::chaos());
            assert_eq!(
                res.map(|rep| {
                    assert_eq!(rep.composite_entry_rejections, 2);
                    assert_eq!(rep.atomic_join_overflow_rejections, 1);
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.scope_rollup.len(), 2);
                    assert_eq!(rep.final_context_items, expected);
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                    total_post_exit_rejections += rep.post_exit_composite_entry_rejections;
                }),
                Ok(())
            );
        }
        assert!(total_crashes > 0);
        assert!(total_store_faults > 0);
        assert!(total_post_exit_rejections > 0);
    }
}

mod wave3_stress {
    use super::*;

    #[test]
    #[ignore = "500-seed Wave 3 release boundary chaos sweep; invoke with --ignored"]
    fn stress_500_seeds_boundary_chaos() {
        let splice = BoundarySpliceRaceScenario::new().with_confluence_trials(4);
        let loop_sc = BoundaryLoopAndRetryChaosScenario::new().with_confluence_trials(4);
        let ctx_sc = BoundaryContextJoinScenario::new().with_confluence_trials(4);
        let ovf_sc = BoundaryCompositeOverflowScenario::new().with_confluence_trials(4);
        let expected_ovf: Vec<String> =
            EXPECTED_COMPOSITE_OVERFLOW_CONTEXT.iter().map(|s| (*s).to_owned()).collect();

        let mut total_ticks = 0usize;
        let mut total_crashes = 0usize;
        let mut total_store_faults = 0usize;
        let mut total_confluence = 0usize;
        let mut total_retries = 0usize;
        let mut total_composite_rejections = 0usize;
        let mut total_post_exit_composite_rejections = 0usize;

        for seed in 1u64..=500 {
            let s = SimSeed(seed);
            let p = FaultProfile::chaos();

            let r1 = splice.run(SpliceCeilingKind::MaxPlaces, s, p);
            assert_eq!(
                r1.map(|rep| {
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.splices_rejected, 1);
                    total_ticks += rep.ticks;
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                    total_confluence += rep.confluence_trials_passed;
                }),
                Ok(()),
                "MaxPlaces seed {seed} failed"
            );

            let r2 = splice.run(SpliceCeilingKind::MaxTransitions, s, p);
            assert_eq!(
                r2.map(|rep| {
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.splices_rejected, 1);
                    assert_eq!(rep.final_transition_count, MAX_TRANSITIONS);
                    total_ticks += rep.ticks;
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                    total_confluence += rep.confluence_trials_passed;
                }),
                Ok(()),
                "MaxTransitions seed {seed} failed"
            );

            let r3 = loop_sc.run(s, p);
            assert_eq!(
                r3.map(|rep| {
                    assert_eq!(rep.loop_iterations, 4);
                    assert_eq!(rep.splices_admitted, 4);
                    assert!(rep.max_retry_chain_len >= 4);
                    assert!(rep.cancel_observed_timeout_verified);
                    total_ticks += rep.ticks;
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                    total_retries += rep.retries_executed;
                    total_confluence += rep.confluence_trials_passed;
                }),
                Ok(()),
                "LoopRetry seed {seed} failed"
            );

            let r4 = ctx_sc.run(s, p);
            assert_eq!(
                r4.map(|rep| {
                    assert_eq!(rep.final_context_len, MAX_CONTEXT_ITEMS);
                    total_ticks += rep.ticks;
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                    total_confluence += rep.confluence_trials_passed;
                }),
                Ok(()),
                "ContextJoin seed {seed} failed"
            );

            let r5 = ovf_sc.run(s, p);
            assert_eq!(
                r5.map(|rep| {
                    assert_eq!(rep.composite_entry_rejections, 2);
                    assert_eq!(rep.atomic_join_overflow_rejections, 1);
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.final_context_items, expected_ovf);
                    total_ticks += rep.ticks;
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                    total_composite_rejections += rep.composite_entry_rejections;
                    total_post_exit_composite_rejections +=
                        rep.post_exit_composite_entry_rejections;
                    total_confluence += rep.confluence_trials_passed;
                }),
                Ok(()),
                "CompositeOverflow seed {seed} failed"
            );
        }
        println!(
            "WAVE4-BND 500x5=2500 sessions: ticks={total_ticks} crashes={total_crashes} store_faults={total_store_faults} retries={total_retries} comp_rejections={total_composite_rejections} post_exit_comp_rejections={total_post_exit_composite_rejections} confluence={total_confluence}"
        );
    }
}
