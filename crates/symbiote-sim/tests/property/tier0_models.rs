use proptest::prelude::*;

use super::{
    run_kernel_targeted_fuzz, run_tier0_context_model, run_tier0_event_log_model,
    run_tier0_petri_model, run_tier0_scheduler_model,
};

mod run_tier0_petri_model {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn deterministic_and_valid_for_any_seed(seed in any::<u64>()) {
            let a = run_tier0_petri_model(seed);
            let b = run_tier0_petri_model(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());
        }
    }
}

mod run_tier0_event_log_model {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn deterministic_and_valid_for_any_seed(seed in any::<u64>()) {
            let a = run_tier0_event_log_model(seed);
            let b = run_tier0_event_log_model(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());
        }
    }
}

mod run_tier0_context_model {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn deterministic_and_valid_for_any_seed(seed in any::<u64>()) {
            let a = run_tier0_context_model(seed);
            let b = run_tier0_context_model(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());
        }
    }
}

mod run_tier0_scheduler_model {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn deterministic_and_valid_for_any_seed(seed in any::<u64>()) {
            let a = run_tier0_scheduler_model(seed);
            let b = run_tier0_scheduler_model(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());
        }
    }
}

mod run_kernel_targeted_fuzz {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn deterministic_and_valid_for_any_seed(seed in any::<u64>()) {
            let a = run_kernel_targeted_fuzz(seed);
            let b = run_kernel_targeted_fuzz(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());
        }
    }
}
