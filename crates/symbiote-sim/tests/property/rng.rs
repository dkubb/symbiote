use proptest::prelude::*;

use super::{SimRng, SimSeed};

mod sim_seed {
    use super::*;

    proptest! {
        #[test]
        fn round_trips_any_u64_seed(raw in any::<u64>()) {
            let seed = SimSeed::new(raw);
            prop_assert_eq!(seed.as_u64(), raw);
            prop_assert_eq!(SimSeed::from(raw), seed);
            prop_assert_eq!(seed.to_string(), raw.to_string());
        }
    }
}

mod sim_rng {
    use super::*;

    mod next_u64 {
        use super::*;

        proptest! {
            #[test]
            fn produces_identical_sequence_for_identical_seed(seed in any::<u64>()) {
                let mut a = SimRng::new(SimSeed(seed));
                let mut b = SimRng::from_u64(seed);
                for _ in 0..16 {
                    prop_assert_eq!(a.next_u64(), b.next_u64());
                }
                prop_assert_eq!(a.state(), b.state());
            }
        }
    }

    mod next_usize_below {
        use super::*;

        proptest! {
            #[test]
            fn always_stays_strictly_below_positive_bound(
                seed in any::<u64>(),
                bound in 0usize..=1024,
            ) {
                let mut rng = SimRng::from_u64(seed);
                let value = rng.next_usize_below(bound);
                if bound <= 1 {
                    prop_assert_eq!(value, 0);
                } else {
                    prop_assert!(value < bound);
                }
            }
        }
    }

    mod chance_percent {
        use super::*;

        proptest! {
            #[test]
            fn respects_exact_zero_and_saturated_bounds(
                seed in any::<u64>(),
                pct in any::<u8>(),
            ) {
                let mut a = SimRng::from_u64(seed);
                let mut b = SimRng::from_u64(seed);
                let res_a = a.chance_percent(pct);
                let res_b = b.chance_percent(pct);
                prop_assert_eq!(res_a, res_b);
                if pct == 0 {
                    prop_assert!(!res_a);
                } else if pct >= 100 {
                    prop_assert!(res_a);
                }
            }
        }
    }

    mod shuffle {
        use super::*;

        proptest! {
            #[test]
            fn preserves_multiset_and_is_deterministic(
                seed in any::<u64>(),
                items in prop::collection::vec(any::<i32>(), 0..=32),
            ) {
                let mut a = items.clone();
                let mut b = items.clone();
                SimRng::from_u64(seed).shuffle(&mut a);
                SimRng::from_u64(seed).shuffle(&mut b);
                prop_assert_eq!(&a, &b);
                let mut expected = items;
                expected.sort_unstable();
                a.sort_unstable();
                prop_assert_eq!(a, expected);
            }
        }
    }
}
