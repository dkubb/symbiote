use super::{
    run_atlas_combinator_and_routing_track, run_plan_dag_context_oracle_track,
    run_plan_grammar_and_hostile_yaml_track,
};
use crate::rng::SimSeed;

mod run_plan_grammar_and_hostile_yaml_track {
    use super::*;

    #[test]
    fn round_trips_grammar_yaml_and_rejects_hostile_documents() {
        for seed in 1u64..=12 {
            let res = run_plan_grammar_and_hostile_yaml_track(seed);
            assert!(res.is_ok(), "plan grammar seed {seed} failed: {res:?}");
            if let Ok(rep) = res {
                assert_eq!(rep.seed, SimSeed(seed));
                assert_eq!(rep.valid_round_trips, 4);
                assert_eq!(rep.hostile_rejections, 12);
            }
        }
    }
}

mod run_plan_dag_context_oracle_track {
    use super::*;

    #[test]
    fn verifies_topologies_filters_budgets_and_exact_lineage_exit_context() {
        assert_eq!(super::super::ref_context_join_strings(&[]), Vec::<String>::new());
        for seed in 1u64..=8 {
            let res = run_plan_dag_context_oracle_track(seed);
            assert!(res.is_ok(), "plan dag oracle seed {seed} failed: {res:?}");
            if let Ok(rep) = res {
                assert_eq!(rep.seed, SimSeed(seed));
                assert_eq!(rep.topologies_verified, 4);
                assert_eq!(rep.exact_context_runs_verified, 8);
                assert_eq!(rep.confluence_trials_passed, 32);
            }
        }
    }
}

mod run_atlas_combinator_and_routing_track {
    use super::*;

    #[test]
    fn verifies_combinators_catalog_routing_cost_summary_and_sdlc_patterns() {
        for seed in 1u64..=12 {
            let res = run_atlas_combinator_and_routing_track(seed);
            assert!(res.is_ok(), "atlas routing seed {seed} failed: {res:?}");
            if let Ok(rep) = res {
                assert_eq!(rep.seed, SimSeed(seed));
                assert_eq!(rep.combinator_rejections, 3);
                assert_eq!(rep.catalog_checks_verified, 18);
                assert!(rep.actions_verified >= 3);
                assert_eq!(rep.sdlc_patterns_verified, 4);
            }
        }
    }
}
