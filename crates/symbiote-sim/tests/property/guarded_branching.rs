use proptest::prelude::*;

use super::{
    BranchSelection, EXPECTED_GUARDED_CONTEXT, GuardedBranchingScenario, GuardedOutcome,
    TAG_CONTROL_DENY, TAG_PATH_UNMATCHED,
};
use crate::fault::FaultProfile;
use crate::rng::SimSeed;

mod guarded_branching_scenario {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(15))]

        #[test]
        fn any_seed_under_chaos_completes_isolated_or_diagnoses_stuck_deterministically(
            seed in any::<u64>(),
        ) {
            let first = GuardedBranchingScenario::new()
                .with_confluence_trials(4)
                .run(SimSeed(seed), FaultProfile::chaos());
            let second = GuardedBranchingScenario::new()
                .with_confluence_trials(4)
                .run(SimSeed(seed), FaultProfile::chaos());
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok());
            if let Ok(rep) = first {
                match rep.selection {
                    BranchSelection::Alpha
                    | BranchSelection::Beta
                    | BranchSelection::Gamma => {
                        let expected: Vec<String> = EXPECTED_GUARDED_CONTEXT
                            .iter()
                            .map(|s| (*s).to_owned())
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
    }
}
