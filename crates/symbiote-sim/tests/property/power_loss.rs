use std::ffi::OsString;

use proptest::prelude::*;

use super::counting_order;

mod counting_order {
    use super::*;

    proptest! {
        #[test]
        fn orders_prefixed_unsigned_counters_monotonically(a in 0u64..=100_000, b in 0u64..=100_000) {
            let na = OsString::from(format!("tmp-{a}.jsonl"));
            let nb = OsString::from(format!("tmp-{b}.jsonl"));
            prop_assert_eq!(counting_order(&na).cmp(&counting_order(&nb)), a.cmp(&b));
        }
    }
}
