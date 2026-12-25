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
            use symbiote_event_log::{EventId, Refusal};

            let a = run_tier0_event_log_model(seed);
            let b = run_tier0_event_log_model(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());

            // Graduated Tier-0 cap parity witnesses always hold.
            prop_assert!(super::super::verify_graduated_tier0_cap_parity_witnesses());

            // RefEventLog capacity-exceeded path with both rejected-slot space and full rejected set,
            // plus verdict_matches rejecting mismatched pairs.
            let mut model = super::super::RefEventLog::new(1, 1);
            if let (Ok(e1), Ok(e2), Ok(e3)) = (
                EventId::try_new(1, 1),
                EventId::try_new(1, 2),
                EventId::try_new(1, 3),
            ) {
                let ok_ev = super::super::ModelEvent { causes: Vec::new(), domain_ok: true };
                prop_assert_eq!(model.admit(e1, ok_ev.clone()), super::super::RefVerdict::Accepted(0));
                // Accepted full, rejected has 1 slot -> inserts e2 into rejected.
                prop_assert_eq!(model.admit(e2, ok_ev.clone()), super::super::RefVerdict::CapacityExceeded);
                // Accepted full AND rejected full -> skips rejected insert and returns CapacityExceeded.
                prop_assert_eq!(model.admit(e3, ok_ev), super::super::RefVerdict::CapacityExceeded);
                prop_assert!(!super::super::verdict_matches(
                    &Err(Refusal::CapacityExceeded),
                    &super::super::RefVerdict::Accepted(0),
                ));
                // Same-producer causal monotonicity violation (older seq citing newer seq of same producer).
                let mut mono_model = super::super::RefEventLog::new(4, 4);
                prop_assert_eq!(
                    mono_model.admit(e2, super::super::ModelEvent { causes: Vec::new(), domain_ok: true }),
                    super::super::RefVerdict::Accepted(0),
                );
                prop_assert_eq!(
                    mono_model.admit(e1, super::super::ModelEvent { causes: vec![e2], domain_ok: true }),
                    super::super::RefVerdict::SameProducerViolation,
                );
            }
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
