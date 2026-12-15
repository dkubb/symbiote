use proptest::prelude::*;

use super::{DeepHierarchyScenario, EXPECTED_DEEP_HIERARCHY_CONTEXT};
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
            let first = DeepHierarchyScenario::new()
                .with_confluence_trials(4)
                .run(SimSeed(seed), FaultProfile::chaos());
            let second = DeepHierarchyScenario::new()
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
        }
    }
}
