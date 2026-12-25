use proptest::prelude::*;

use super::{FaultProfile, Percent, arb_fault_profile_bimodal, arb_percent_bimodal};
use crate::rng::SimRng;

mod percent {
    use super::*;

    proptest! {
        #[test]
        fn try_new_matches_zero_through_hundred_inclusive(raw in any::<u8>()) {
            let parsed = Percent::try_new(raw);
            let from_str = raw.to_string().parse::<Percent>();
            prop_assert_eq!(parsed.is_ok(), raw <= 100);
            prop_assert_eq!(from_str.is_ok(), raw <= 100);
            if let Ok(pct) = parsed {
                prop_assert_eq!(pct.as_u8(), raw);
                prop_assert_eq!(pct.is_zero(), raw == 0);
                prop_assert_eq!(pct.is_nonzero(), raw > 0);
                prop_assert_eq!(from_str.ok(), Some(pct));
            }
            prop_assert!("not-a-number".parse::<Percent>().is_err());
        }
        #[test]
        fn arb_percent_bimodal_always_produces_valid_percent(pct in arb_percent_bimodal()) {
            prop_assert!(pct.as_u8() <= 100);
            prop_assert_eq!(pct.is_zero(), pct.as_u8() == 0);
            prop_assert_eq!(pct.is_nonzero(), pct.as_u8() > 0);
        }
    }

    mod saturating_from_u8 {
        use super::*;

        proptest! {
            #[test]
            fn clamps_every_u8_to_zero_through_hundred(raw in any::<u8>()) {
                let pct = Percent::saturating_from_u8(raw);
                prop_assert_eq!(pct.as_u8(), raw.min(100));
            }
        }
    }
}

mod fault_profile {
    use super::*;

    proptest! {
        #[test]
        fn arb_fault_profile_bimodal_preserves_clean_predicate(
            profile in arb_fault_profile_bimodal(),
            store_pct in arb_percent_bimodal(),
            oversized_pct in arb_percent_bimodal(),
        ) {
            prop_assert_eq!(FaultProfile::default(), FaultProfile::clean());
            prop_assert_eq!(profile.has_any_fault(), !profile.is_clean());
            let with_store = FaultProfile::clean().with_store_fault_pct(store_pct);
            prop_assert_eq!(with_store.is_clean(), store_pct.is_zero());
            prop_assert_eq!(with_store.has_any_fault(), store_pct.is_nonzero());
            let with_oversized = FaultProfile::clean().with_oversized_splice_pct(oversized_pct);
            prop_assert_eq!(with_oversized.is_clean(), oversized_pct.is_zero());
            prop_assert_eq!(with_oversized.has_any_fault(), oversized_pct.is_nonzero());
            // Setting any single fault axis alone determines is_clean() == axis.is_zero().
            for single in [
                FaultProfile { reorder_pct: store_pct, ..FaultProfile::clean() },
                FaultProfile { in_doubt_pct: store_pct, ..FaultProfile::clean() },
                FaultProfile { cancel_race_pct: store_pct, ..FaultProfile::clean() },
                FaultProfile { malformed_splice_pct: store_pct, ..FaultProfile::clean() },
                FaultProfile { crash_recover_pct: store_pct, ..FaultProfile::clean() },
            ] {
                prop_assert_eq!(single.is_clean(), store_pct.is_zero());
                prop_assert_eq!(single.has_any_fault(), store_pct.is_nonzero());
            }
        }

        #[test]
        fn sample_bimodal_is_seed_deterministic(seed in any::<u64>()) {
            let mut a = SimRng::from_u64(seed);
            let mut b = SimRng::from_u64(seed);
            prop_assert_eq!(
                FaultProfile::sample_bimodal(&mut a),
                FaultProfile::sample_bimodal(&mut b),
            );
        }

        #[test]
        fn try_from_raw_matches_all_five_bounds_and_clean_flag(
            r in any::<u8>(),
            i in any::<u8>(),
            c in any::<u8>(),
            m in any::<u8>(),
            k in any::<u8>(),
        ) {
            let valid = r <= 100 && i <= 100 && c <= 100 && m <= 100 && k <= 100;
            let parsed = FaultProfile::try_from_raw(r, i, c, m, k);
            prop_assert_eq!(parsed.is_ok(), valid);
            if let Ok(profile) = parsed {
                let expected_clean = r == 0 && i == 0 && c == 0 && m == 0 && k == 0;
                prop_assert_eq!(profile.is_clean(), expected_clean);
                prop_assert_eq!(profile.has_any_fault(), !expected_clean);
            }
        }
    }
}
