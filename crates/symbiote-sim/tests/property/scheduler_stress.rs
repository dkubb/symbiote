use proptest::prelude::*;
use symbiote_scheduler::Capacity;

use super::{
    EXPECTED_SCHEDULER_CONTEXT, PolicyStats, SchedulerStressScenario, record_blocked_counts,
    run_scheduler_stress_scenario,
};
use crate::SimError;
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
            prop_assert_eq!(SchedulerStressScenario::default(), SchedulerStressScenario::new());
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
            // Zero-tick budget must fail closed on `run_differential`, and `None` blocked counts are a no-op.
            let zero_budget = SchedulerStressScenario::new()
                .with_max_ticks(0)
                .run_differential(SimSeed(seed), FaultProfile::clean());
            prop_assert_eq!(zero_budget, Err(SimError::TickBudgetExceeded { limit: 0 }));
            let mut stats = PolicyStats::default();
            record_blocked_counts(&mut stats, Capacity::const_new::<1>(), None);
            prop_assert_eq!(stats.blocked_ticks, 0);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]

        #[test]
        fn top_level_entrypoint_matches_default_scenario(seed in any::<u64>()) {
            let res = run_scheduler_stress_scenario(seed, FaultProfile::clean());
            prop_assert!(res.is_ok());
            if let Ok(diff) = res {
                prop_assert_eq!(diff.runs.len(), 6);
            }
        }
    }
}
