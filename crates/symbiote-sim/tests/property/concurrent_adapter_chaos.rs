use proptest::prelude::*;
use symbiote_adapter_cli::CliProviderKind;

use super::{run_concurrent_cli_adapter_chaos, run_concurrent_llm_adapter_chaos};
use crate::fault::FaultProfile;

mod run_concurrent_cli_adapter_chaos {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn concurrent_cli_is_seed_deterministic(
            seed in any::<u64>(),
            use_codex in any::<bool>(),
        ) {
            let provider = if use_codex {
                CliProviderKind::Codex
            } else {
                CliProviderKind::Agy
            };
            let first = run_concurrent_cli_adapter_chaos(seed, provider, FaultProfile::chaos());
            let second = run_concurrent_cli_adapter_chaos(seed, provider, FaultProfile::chaos());
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok());
        }
    }
}

mod run_concurrent_llm_adapter_chaos {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn concurrent_llm_is_seed_deterministic(seed in any::<u64>()) {
            let first = run_concurrent_llm_adapter_chaos(seed, FaultProfile::chaos());
            let second = run_concurrent_llm_adapter_chaos(seed, FaultProfile::chaos());
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok());
        }
    }
}
