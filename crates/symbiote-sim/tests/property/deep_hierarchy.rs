use proptest::prelude::*;
use symbiote_scheduler::Capacity;

use super::{DeepHierarchyScenario, EXPECTED_DEEP_HIERARCHY_CONTEXT, run_deep_hierarchy_scenario};
use crate::SimError;
use crate::fault::FaultProfile;
use crate::rng::SimSeed;

mod deep_hierarchy_scenario {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn any_seed_under_chaos_completes_with_identical_five_scope_context(
            seed in any::<u64>(),
        ) {
            prop_assert_eq!(DeepHierarchyScenario::default(), DeepHierarchyScenario::new());
            let first = DeepHierarchyScenario::new()
                .with_capacity(Capacity::const_new::<4>())
                .with_confluence_trials(4)
                .run(SimSeed(seed), FaultProfile::chaos());
            let second = DeepHierarchyScenario::new()
                .with_capacity(Capacity::const_new::<4>())
                .with_confluence_trials(4)
                .run(SimSeed(seed), FaultProfile::chaos());
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok());
            if let Ok(rep) = first {
                let expected: Vec<String> =
                    EXPECTED_DEEP_HIERARCHY_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                prop_assert_eq!(rep.final_context_items, expected);
                prop_assert_eq!(rep.splices_admitted, 2);
                prop_assert_eq!(rep.scope_rollup.len(), 5);
                prop_assert!(rep.scope_rollup.iter().all(|s| s.output_state.is_returned()
                    && s.drain_state.is_drained()
                    && s.open_jobs == 0));
            }
            let zero_budget = DeepHierarchyScenario::new()
                .with_max_ticks(0)
                .run(SimSeed(seed), FaultProfile::clean());
            prop_assert_eq!(zero_budget, Err(SimError::TickBudgetExceeded { limit: 0 }));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]

        #[test]
        fn top_level_entrypoint_matches_default_scenario(seed in any::<u64>()) {
            let res = run_deep_hierarchy_scenario(seed, FaultProfile::clean());
            prop_assert!(res.is_ok());
            if let Ok(rep) = res {
                prop_assert_eq!(rep.scope_rollup.len(), 5);
            }
        }
    }
}
