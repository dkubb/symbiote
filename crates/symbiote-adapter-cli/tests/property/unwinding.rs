use proptest::prelude::*;

use super::without_unwinding;

struct PanicOnDrop;

impl Drop for PanicOnDrop {
    fn drop(&mut self) {
        std::panic::resume_unwind(Box::new("second-panic"));
    }
}

mod unwinding_contracts {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn without_unwinding_catches_values_panics_and_double_panicking_payloads(val in any::<u64>()) {
            prop_assert_eq!(without_unwinding(|| val), Some(val));
            prop_assert_eq!(
                without_unwinding(|| -> u64 { std::panic::resume_unwind(Box::new("first-panic")) }),
                None
            );
            prop_assert_eq!(
                without_unwinding(|| -> u64 { std::panic::resume_unwind(Box::new(PanicOnDrop)) }),
                None
            );
        }
    }
}
