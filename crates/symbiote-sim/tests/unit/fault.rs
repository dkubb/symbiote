use core::str::FromStr;

use verin::DomainType;

use super::{FaultProfile, Percent};
use crate::rng::SimRng;

mod percent {
    use super::*;

    #[test]
    fn enforces_zero_to_hundred_bounds_and_helpers() {
        assert_eq!(Percent::ZERO.as_u8(), 0);
        assert!(Percent::ZERO.is_zero());
        assert!(!Percent::ZERO.is_nonzero());

        assert_eq!(Percent::HUNDRED.as_u8(), 100);
        assert!(!Percent::HUNDRED.is_zero());
        assert!(Percent::HUNDRED.is_nonzero());

        let fifty = Percent::try_new(50);
        assert_eq!(fifty.map(Percent::as_u8), Ok(50));
        assert_eq!(Percent::from_str("50").map(Percent::as_u8), Ok(50));
        assert!(Percent::try_new(101).is_err());
        assert!(Percent::try_new(u8::MAX).is_err());
        assert!(Percent::from_str("101").is_err());
        assert!(Percent::from_str("bad").is_err());
        let _schema = Percent::schema();
    }

    #[test]
    fn sample_bimodal_covers_all_five_corner_biased_buckets() {
        let mut rng = SimRng::from_u64(42);
        let mut buckets = [0usize; 5];
        for _ in 0..250 {
            let pct = Percent::sample_bimodal(&mut rng).as_u8();
            match pct {
                0 => buckets[0] += 1,
                1..=15 => buckets[1] += 1,
                16..=84 => buckets[2] += 1,
                85..=99 => buckets[3] += 1,
                100 => buckets[4] += 1,
                101..=u8::MAX => assert!(pct <= 100),
            }
        }
        for count in buckets {
            assert!(count > 0, "expected every bimodal bucket to be hit: {buckets:?}");
        }
    }

    mod saturating_from_u8 {
        use super::*;

        #[test]
        fn preserves_0_through_100_and_clamps_above_hundred() {
            assert_eq!(Percent::saturating_from_u8(0), Percent::ZERO);
            assert_eq!(Percent::saturating_from_u8(42), Percent::const_new::<42>());
            assert_eq!(Percent::saturating_from_u8(100), Percent::HUNDRED);
            assert_eq!(Percent::saturating_from_u8(101), Percent::HUNDRED);
            assert_eq!(Percent::saturating_from_u8(u8::MAX), Percent::HUNDRED);
        }
    }
}

mod fault_profile {
    use super::*;

    #[test]
    fn clean_and_chaos_presets_have_expected_fault_flags() {
        let clean = FaultProfile::clean();
        assert_eq!(clean, FaultProfile::default());
        assert!(clean.is_clean());
        assert!(!clean.has_any_fault());

        let chaos = FaultProfile::chaos();
        assert!(!chaos.is_clean());
        assert!(chaos.has_any_fault());
        assert!(chaos.reorder_pct.is_nonzero());
        assert!(chaos.in_doubt_pct.is_nonzero());
        assert!(chaos.cancel_race_pct.is_nonzero());
        assert!(chaos.malformed_splice_pct.is_nonzero());
        assert!(chaos.crash_recover_pct.is_nonzero());
        assert!(chaos.store_fault_pct.is_nonzero());
        assert!(chaos.oversized_splice_pct.is_nonzero());

        let store_only = FaultProfile::clean().with_store_fault_pct(Percent::const_new::<25>());
        assert!(!store_only.is_clean());
        assert!(store_only.has_any_fault());
        assert_eq!(store_only.store_fault_pct, Percent::const_new::<25>());

        let oversized_only =
            FaultProfile::clean().with_oversized_splice_pct(Percent::const_new::<30>());
        assert!(!oversized_only.is_clean());
        assert!(oversized_only.has_any_fault());
        assert_eq!(oversized_only.oversized_splice_pct, Percent::const_new::<30>());

        let single_axis_profiles = [
            FaultProfile { reorder_pct: Percent::const_new::<1>(), ..FaultProfile::clean() },
            FaultProfile { in_doubt_pct: Percent::const_new::<1>(), ..FaultProfile::clean() },
            FaultProfile { cancel_race_pct: Percent::const_new::<1>(), ..FaultProfile::clean() },
            FaultProfile {
                malformed_splice_pct: Percent::const_new::<1>(),
                ..FaultProfile::clean()
            },
            FaultProfile { crash_recover_pct: Percent::const_new::<1>(), ..FaultProfile::clean() },
            FaultProfile { store_fault_pct: Percent::const_new::<1>(), ..FaultProfile::clean() },
            FaultProfile {
                oversized_splice_pct: Percent::const_new::<1>(),
                ..FaultProfile::clean()
            },
        ];
        for profile in single_axis_profiles {
            assert!(!profile.is_clean());
            assert!(profile.has_any_fault());
        }

        let store_corner = FaultProfile::extreme_store_faults();
        assert_eq!(store_corner.store_fault_pct, Percent::HUNDRED);
        assert_eq!(store_corner.reorder_pct, Percent::HUNDRED);

        let cancel_corner = FaultProfile::extreme_reorder_cancel();
        assert_eq!(cancel_corner.reorder_pct, Percent::HUNDRED);
        assert_eq!(cancel_corner.in_doubt_pct, Percent::HUNDRED);
        assert_eq!(cancel_corner.cancel_race_pct, Percent::HUNDRED);

        let splice_corner = FaultProfile::extreme_splice_pressure();
        assert_eq!(splice_corner.malformed_splice_pct, Percent::HUNDRED);
        assert_eq!(splice_corner.oversized_splice_pct, Percent::HUNDRED);
    }

    #[test]
    fn sample_bimodal_is_deterministic_and_hits_corners_and_interior() {
        let mut rng_a = SimRng::from_u64(777);
        let mut rng_b = SimRng::from_u64(777);
        let mut saw_clean = false;
        let mut saw_store_corner = false;
        let mut saw_cancel_corner = false;
        let mut saw_splice_corner = false;
        let mut saw_zero_axis = false;
        let mut saw_hundred_axis = false;
        for _ in 0..512 {
            let a = FaultProfile::sample_bimodal(&mut rng_a);
            let b = FaultProfile::sample_bimodal(&mut rng_b);
            assert_eq!(a, b);
            if a == FaultProfile::clean() {
                saw_clean = true;
            }
            if a == FaultProfile::extreme_store_faults() {
                saw_store_corner = true;
            }
            if a == FaultProfile::extreme_reorder_cancel() {
                saw_cancel_corner = true;
            }
            if a == FaultProfile::extreme_splice_pressure() {
                saw_splice_corner = true;
            }
            if a.store_fault_pct.is_zero() {
                saw_zero_axis = true;
            }
            if a.store_fault_pct == Percent::HUNDRED {
                saw_hundred_axis = true;
            }
        }
        assert!(saw_clean);
        assert!(saw_store_corner);
        assert!(saw_cancel_corner);
        assert!(saw_splice_corner);
        assert!(saw_zero_axis);
        assert!(saw_hundred_axis);
    }

    mod try_from_raw {
        use super::*;

        #[test]
        fn accepts_valid_percentages_and_rejects_any_field_above_hundred() {
            let built = FaultProfile::try_from_raw(10, 20, 30, 40, 50);
            assert_eq!(
                built,
                Ok(FaultProfile {
                    reorder_pct: Percent::const_new::<10>(),
                    in_doubt_pct: Percent::const_new::<20>(),
                    cancel_race_pct: Percent::const_new::<30>(),
                    malformed_splice_pct: Percent::const_new::<40>(),
                    crash_recover_pct: Percent::const_new::<50>(),
                    store_fault_pct: Percent::ZERO,
                    oversized_splice_pct: Percent::ZERO,
                })
            );

            assert!(FaultProfile::try_from_raw(101, 0, 0, 0, 0).is_err());
            assert!(FaultProfile::try_from_raw(0, 101, 0, 0, 0).is_err());
            assert!(FaultProfile::try_from_raw(0, 0, 101, 0, 0).is_err());
            assert!(FaultProfile::try_from_raw(0, 0, 0, 101, 0).is_err());
            assert!(FaultProfile::try_from_raw(0, 0, 0, 0, 101).is_err());
        }
    }

    #[test]
    fn proptest_strategies_sample_deterministically_across_presets_and_independent_axes() {
        use proptest::strategy::{Strategy as _, ValueTree as _};
        use proptest::test_runner::TestRunner;

        let pct_strat = super::super::arb_percent_bimodal();
        let mut runner = TestRunner::deterministic();
        for _ in 0..32 {
            let tree = pct_strat.new_tree(&mut runner);
            assert!(tree.is_ok());
            if let Ok(t) = tree {
                assert!(t.current().as_u8() <= 100);
            }
        }

        let profile_strat = super::super::arb_fault_profile_bimodal();
        let mut saw_clean = false;
        let mut saw_non_clean = false;
        for _ in 0..512 {
            let tree = profile_strat.new_tree(&mut runner);
            assert!(tree.is_ok());
            if let Ok(t) = tree {
                let p = t.current();
                if p.is_clean() {
                    saw_clean = true;
                } else {
                    saw_non_clean = true;
                }
                if saw_clean && saw_non_clean {
                    break;
                }
            }
        }
        assert!(saw_clean && saw_non_clean);
    }
}
