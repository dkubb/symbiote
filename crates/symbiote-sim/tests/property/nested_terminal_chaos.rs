use proptest::prelude::*;

use super::{EXPECTED_NESTED_TERMINAL_CONTEXT, NestedTerminalChaosScenario};
use crate::fault::FaultProfile;
use crate::rng::SimSeed;

mod nested_terminal_chaos_scenario {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn reproduces_identical_report_and_context_for_any_seed(seed in any::<u64>()) {
            let first = NestedTerminalChaosScenario::new()
                .with_confluence_trials(4)
                .run(SimSeed(seed), FaultProfile::chaos());
            let second = NestedTerminalChaosScenario::new()
                .with_confluence_trials(4)
                .run(SimSeed(seed), FaultProfile::chaos());
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok());
            if let Ok(rep) = first {
                let expected: Vec<String> =
                    EXPECTED_NESTED_TERMINAL_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                prop_assert_eq!(rep.final_context_items, expected);
                prop_assert_eq!(rep.splices_admitted, 4);
                prop_assert_eq!(rep.scope_rollup.len(), 6);
            }
        }
    }
}
