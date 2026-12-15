use proptest::prelude::*;

use super::run_continuous_sweep;
use crate::fault::FaultProfile;

mod run_continuous_sweep {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn reproduces_identical_metrics_for_any_start_seed(seed in any::<u64>()) {
            let first = run_continuous_sweep(seed, 2, 2, FaultProfile::chaos());
            let second = run_continuous_sweep(seed, 2, 2, FaultProfile::chaos());
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok());
        }
    }
}
