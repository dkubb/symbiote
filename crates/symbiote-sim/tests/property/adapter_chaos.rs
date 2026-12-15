use proptest::prelude::*;
use symbiote_adapter_cli::CliProviderKind;

use super::{
    EXPECTED_ADAPTER_CONTEXT, run_artifact_store_chaos, run_cli_adapter_chaos,
    run_llm_adapter_chaos,
};
use crate::fault::FaultProfile;

mod run_artifact_store_chaos {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn deterministic_across_identical_seeds(seed in any::<u64>()) {
            let a = run_artifact_store_chaos(seed);
            let b = run_artifact_store_chaos(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());
        }
    }
}

mod run_cli_adapter_chaos {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn completes_canonically_for_any_seed_and_provider(
            seed in any::<u64>(),
            use_codex in any::<bool>(),
        ) {
            let provider = if use_codex {
                CliProviderKind::Codex
            } else {
                CliProviderKind::Agy
            };
            let first = run_cli_adapter_chaos(seed, provider, FaultProfile::chaos());
            let second = run_cli_adapter_chaos(seed, provider, FaultProfile::chaos());
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok());
            if let Ok(rep) = first {
                let expected: Vec<String> =
                    EXPECTED_ADAPTER_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                prop_assert_eq!(rep.final_context_items, expected);
                prop_assert_eq!(rep.splices_admitted, 1);
            }
        }
    }
}

mod run_llm_adapter_chaos {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn completes_canonically_for_any_seed(seed in any::<u64>()) {
            let first = run_llm_adapter_chaos(seed, FaultProfile::chaos());
            let second = run_llm_adapter_chaos(seed, FaultProfile::chaos());
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok());
            if let Ok(rep) = first {
                let expected: Vec<String> =
                    EXPECTED_ADAPTER_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                prop_assert_eq!(rep.final_context_items, expected);
                prop_assert_eq!(rep.splices_admitted, 1);
            }
        }
    }
}
