use proptest::prelude::*;

use super::{
    run_atlas_combinator_and_routing_track, run_plan_dag_context_oracle_track,
    run_plan_grammar_and_hostile_yaml_track,
};

mod run_plan_grammar_and_hostile_yaml_track {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn deterministic_and_valid_for_any_seed(seed in any::<u64>()) {
            let a = run_plan_grammar_and_hostile_yaml_track(seed);
            let b = run_plan_grammar_and_hostile_yaml_track(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());
        }
    }
}

mod run_plan_dag_context_oracle_track {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(6))]

        #[test]
        fn deterministic_and_valid_for_any_seed(seed in any::<u64>()) {
            let a = run_plan_dag_context_oracle_track(seed);
            let b = run_plan_dag_context_oracle_track(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());
        }
    }
}

mod run_atlas_combinator_and_routing_track {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn deterministic_and_valid_for_any_seed(seed in any::<u64>()) {
            let a = run_atlas_combinator_and_routing_track(seed);
            let b = run_atlas_combinator_and_routing_track(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());
            // Empty-branch context join is always the identity empty vector.
            prop_assert!(super::super::ref_context_join_strings(&[]).is_empty());
        }
    }
}
