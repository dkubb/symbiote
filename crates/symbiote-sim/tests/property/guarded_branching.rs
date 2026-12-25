use proptest::prelude::*;
use symbiote_scheduler::Capacity;

use super::{
    BranchSelection, EXPECTED_GUARDED_CONTEXT, GuardedBranchingScenario, GuardedOutcome,
    TAG_CONTROL_DENY, TAG_PATH_UNMATCHED, run_guarded_branching_scenario,
};
use crate::SimError;
use crate::fault::FaultProfile;
use crate::rng::SimSeed;

mod guarded_branching_scenario {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(15))]

        #[test]
        fn any_seed_under_chaos_completes_isolated_or_diagnoses_stuck_deterministically(
            base_seed in 0u64..100_000,
        ) {
            prop_assert_eq!(GuardedBranchingScenario::default(), GuardedBranchingScenario::new());
            // Cover all 5 modular branch selections (Alpha, Beta, Gamma, UnmatchedRouter, UnmatchedControl).
            let seed = base_seed.wrapping_mul(5);
            for offset in 0u64..5 {
                let s = seed.wrapping_add(offset);
                let first = GuardedBranchingScenario::new()
                    .with_capacity(Capacity::const_new::<4>())
                    .with_confluence_trials(2)
                    .run(SimSeed(s), FaultProfile::chaos());
                let second = GuardedBranchingScenario::new()
                    .with_capacity(Capacity::const_new::<4>())
                    .with_confluence_trials(2)
                    .run(SimSeed(s), FaultProfile::chaos());
                prop_assert_eq!(&first, &second);
                prop_assert!(first.is_ok());
                if let Ok(rep) = first {
                    match rep.selection {
                        BranchSelection::Alpha
                        | BranchSelection::Beta
                        | BranchSelection::Gamma => {
                            let expected: Vec<String> = EXPECTED_GUARDED_CONTEXT
                                .iter()
                                .map(|st| (*st).to_owned())
                                .collect();
                            let expected_cap = rep.selection.expected_branch_capability();
                            let ok = matches!(
                                &rep.outcome,
                                GuardedOutcome::Completed { executed_branches, final_context_items }
                                    if *final_context_items == expected
                                        && expected_cap.is_some_and(|c| executed_branches == &[c])
                            );
                            prop_assert!(ok);
                        }
                        BranchSelection::UnmatchedRouter => {
                            prop_assert_eq!(rep.selection.expected_branch_capability(), None);
                            let ok = matches!(
                                &rep.outcome,
                                GuardedOutcome::Stuck { unmatched }
                                    if unmatched.len() == 1
                                        && *unmatched[0].token.tag() == TAG_PATH_UNMATCHED
                            );
                            prop_assert!(ok);
                        }
                        BranchSelection::UnmatchedControl => {
                            let ok = matches!(
                                &rep.outcome,
                                GuardedOutcome::Stuck { unmatched }
                                    if unmatched.len() == 1
                                        && *unmatched[0].token.tag() == TAG_CONTROL_DENY
                            );
                            prop_assert!(ok);
                        }
                    }
                }
            }
            let zero_budget = GuardedBranchingScenario::new()
                .with_max_ticks(0)
                .run(SimSeed(seed), FaultProfile::clean());
            prop_assert_eq!(zero_budget, Err(SimError::TickBudgetExceeded { limit: 0 }));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]

        #[test]
        fn top_level_entrypoint_matches_default_scenario(seed in any::<u64>()) {
            let res = run_guarded_branching_scenario(seed, FaultProfile::clean());
            prop_assert!(res.is_ok());
        }
    }
}
