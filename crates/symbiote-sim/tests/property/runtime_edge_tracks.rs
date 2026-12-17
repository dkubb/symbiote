use proptest::prelude::*;

#[cfg(feature = "adapters")]
use super::run_provider_json_edge_track;
use super::{
    run_coordinator_misuse_and_runtime_faults_track, run_ordered_reports_and_cancel_token_track,
};

mod run_ordered_reports_and_cancel_token_track {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn deterministic_and_valid_for_any_seed(seed in any::<u64>()) {
            let a = run_ordered_reports_and_cancel_token_track(seed);
            let b = run_ordered_reports_and_cancel_token_track(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());
        }
    }
}

mod run_coordinator_misuse_and_runtime_faults_track {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn deterministic_and_valid_for_any_seed(seed in any::<u64>()) {
            let a = run_coordinator_misuse_and_runtime_faults_track(seed);
            let b = run_coordinator_misuse_and_runtime_faults_track(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());
        }
    }
}

#[cfg(feature = "adapters")]
mod run_provider_json_edge_track {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn deterministic_and_valid_for_any_seed(seed in any::<u64>()) {
            let a = run_provider_json_edge_track(seed);
            let b = run_provider_json_edge_track(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());
        }
    }
}
