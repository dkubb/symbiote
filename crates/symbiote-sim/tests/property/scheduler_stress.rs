use proptest::prelude::*;

use super::{EXPECTED_SCHEDULER_CONTEXT, SchedulerStressScenario};
use crate::fault::FaultProfile;
use crate::rng::SimSeed;

mod scheduler_stress_scenario {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(10))]

        #[test]
        fn any_seed_under_chaos_is_context_and_confluence_invariant_across_all_policies(
            seed in any::<u64>(),
        ) {
            let first = SchedulerStressScenario::new()
                .with_confluence_trials(4)
                .run_differential(SimSeed(seed), FaultProfile::chaos());
            let second = SchedulerStressScenario::new()
                .with_confluence_trials(4)
                .run_differential(SimSeed(seed), FaultProfile::chaos());
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok());
            if let Ok(diff) = first {
                let expected: Vec<String> =
                    EXPECTED_SCHEDULER_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                prop_assert_eq!(diff.runs.len(), 6);
                for run in &diff.runs {
                    prop_assert!(run.max_admitted_observed <= run.capacity.as_usize());
                    prop_assert_eq!(&run.final_context_items, &expected);
                    prop_assert_eq!(run.confluence_trials_passed, 4);
                }
            }
        }
    }
}
