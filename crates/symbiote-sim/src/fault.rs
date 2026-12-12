//! Verus-verified `Percent` domain, bimodal samplers, and `FaultProfile` presets.

#[cfg(any(test, feature = "proptest"))]
use proptest::prelude::*;
#[cfg(verus_keep_ghost)]
use vstd::prelude::View;

use crate::rng::SimRng;

/// Bounded percentage probability in `0..=100`.
#[verin::domain(0..=100)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Percent(u8);

impl Percent {
    /// Zero percent probability (`0`).
    pub const ZERO: Self = Self::const_new::<0>();

    /// Certain probability (`100`).
    pub const HUNDRED: Self = Self::const_new::<100>();

    /// Sample a corner-biased bimodal percentage across `{0%, 1..=15%, 16..=84%, 85..=99%, 100%}`.
    ///
    /// Giving equal weight to exact off (`0%`), low-tail (`1..=15%`), interior
    /// (`16..=84%`), high-tail (`85..=99%`), and exact saturation (`100%`)
    /// explores extreme fault-injection corners far more effectively than
    /// uniform sampling or a single fixed preset.
    #[must_use]
    pub fn sample_bimodal(rng: &mut SimRng) -> Self {
        let raw = match rng.next_usize_below(5) {
            0 => 0u8,
            1 => 1u8 + u8::try_from(rng.next_usize_below(15)).unwrap_or(0),
            2 => 16u8 + u8::try_from(rng.next_usize_below(69)).unwrap_or(0),
            3 => 85u8 + u8::try_from(rng.next_usize_below(15)).unwrap_or(0),
            _ => 100u8,
        };
        Self::try_new(raw).unwrap_or(Self::HUNDRED)
    }
}

verin::verus! {
    impl Percent {
        /// Return the underlying raw `u8` percentage in `0..=100`.
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self@,
                out <= 100,
        {
            *self.as_inner()
        }

        /// Return `true` when this percentage is exactly `0`.
        #[inline]
        #[must_use]
        pub const fn is_zero(self) -> (out: bool)
            ensures
                out <==> self@ == 0,
        {
            *self.as_inner() == 0
        }

        /// Return `true` when this percentage is strictly positive (`1..=100`).
        #[inline]
        #[must_use]
        pub const fn is_nonzero(self) -> (out: bool)
            ensures
                out <==> self@ > 0,
        {
            *self.as_inner() > 0
        }
    }
}

/// Deterministic fault-injection probabilities covering all runtime fault classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FaultProfile {
    /// Probability (`0..=100`) of arbitrarily reordering in-flight completion delivery.
    pub reorder_pct: Percent,
    /// Probability (`0..=100`) of dropping a `Running` acknowledgment (`InDoubt`).
    pub in_doubt_pct: Percent,
    /// Probability (`0..=100`) of running a cooperative cancellation race.
    pub cancel_race_pct: Percent,
    /// Probability (`0..=100`) of proposing a missing `PatternRef` splice.
    pub malformed_splice_pct: Percent,
    /// Probability (`0..=100`) of dropping and recovering `Coordinator` mid-flight.
    pub crash_recover_pct: Percent,
    /// Probability (`0..=100`) of injecting a transient `EventLogStore` persistence error.
    pub store_fault_pct: Percent,
    /// Probability (`0..=100`) of proposing an oversized inline `WorkflowNet` exceeding `MAX_PLACES`.
    pub oversized_splice_pct: Percent,
}

impl Default for FaultProfile {
    #[inline]
    fn default() -> Self {
        Self::clean()
    }
}

impl FaultProfile {
    /// Construct a fault-free [`FaultProfile`] with every probability set to `0`.
    #[inline]
    #[must_use]
    pub const fn clean() -> Self {
        Self {
            reorder_pct: Percent::ZERO,
            in_doubt_pct: Percent::ZERO,
            cancel_race_pct: Percent::ZERO,
            malformed_splice_pct: Percent::ZERO,
            crash_recover_pct: Percent::ZERO,
            store_fault_pct: Percent::ZERO,
            oversized_splice_pct: Percent::ZERO,
        }
    }

    /// Construct a high-entropy [`FaultProfile`] with non-zero probabilities across every fault class.
    #[inline]
    #[must_use]
    pub const fn chaos() -> Self {
        Self {
            reorder_pct: Percent::const_new::<50>(),
            in_doubt_pct: Percent::const_new::<35>(),
            cancel_race_pct: Percent::const_new::<30>(),
            malformed_splice_pct: Percent::const_new::<25>(),
            crash_recover_pct: Percent::const_new::<25>(),
            store_fault_pct: Percent::const_new::<20>(),
            oversized_splice_pct: Percent::const_new::<25>(),
        }
    }

    /// Construct a corner [`FaultProfile`] saturating transient store persistence faults
    /// and delivery reordering while cycling mid-flight crash recovery.
    #[inline]
    #[must_use]
    pub const fn extreme_store_faults() -> Self {
        Self {
            reorder_pct: Percent::HUNDRED,
            in_doubt_pct: Percent::const_new::<25>(),
            cancel_race_pct: Percent::const_new::<25>(),
            malformed_splice_pct: Percent::const_new::<15>(),
            crash_recover_pct: Percent::const_new::<50>(),
            store_fault_pct: Percent::HUNDRED,
            oversized_splice_pct: Percent::const_new::<15>(),
        }
    }

    /// Construct a corner [`FaultProfile`] saturating delivery reordering, `InDoubt`
    /// acknowledgment loss, and cooperative cancel races.
    #[inline]
    #[must_use]
    pub const fn extreme_reorder_cancel() -> Self {
        Self {
            reorder_pct: Percent::HUNDRED,
            in_doubt_pct: Percent::HUNDRED,
            cancel_race_pct: Percent::HUNDRED,
            malformed_splice_pct: Percent::ZERO,
            crash_recover_pct: Percent::const_new::<35>(),
            store_fault_pct: Percent::const_new::<25>(),
            oversized_splice_pct: Percent::ZERO,
        }
    }

    /// Construct a corner [`FaultProfile`] saturating malformed and oversized splice
    /// rejection paths alongside reordering and store faults.
    #[inline]
    #[must_use]
    pub const fn extreme_splice_pressure() -> Self {
        Self {
            reorder_pct: Percent::HUNDRED,
            in_doubt_pct: Percent::ZERO,
            cancel_race_pct: Percent::ZERO,
            malformed_splice_pct: Percent::HUNDRED,
            crash_recover_pct: Percent::const_new::<25>(),
            store_fault_pct: Percent::const_new::<50>(),
            oversized_splice_pct: Percent::HUNDRED,
        }
    }

    /// Sample a corner-biased bimodal [`FaultProfile`] using `rng`.
    ///
    /// With 1-in-8 probability this picks one of the explicit corner presets
    /// (`clean`, `extreme_store_faults`, `extreme_reorder_cancel`, or
    /// `extreme_splice_pressure`); otherwise each of the seven fault axes is
    /// drawn independently via [`Percent::sample_bimodal`].
    #[must_use]
    pub fn sample_bimodal(rng: &mut SimRng) -> Self {
        if rng.next_usize_below(8) == 0 {
            return match rng.next_usize_below(4) {
                0 => Self::clean(),
                1 => Self::extreme_store_faults(),
                2 => Self::extreme_reorder_cancel(),
                _ => Self::extreme_splice_pressure(),
            };
        }
        Self {
            reorder_pct: Percent::sample_bimodal(rng),
            in_doubt_pct: Percent::sample_bimodal(rng),
            cancel_race_pct: Percent::sample_bimodal(rng),
            malformed_splice_pct: Percent::sample_bimodal(rng),
            crash_recover_pct: Percent::sample_bimodal(rng),
            store_fault_pct: Percent::sample_bimodal(rng),
            oversized_splice_pct: Percent::sample_bimodal(rng),
        }
    }

    /// Override `store_fault_pct` on this [`FaultProfile`].
    #[inline]
    #[must_use]
    pub const fn with_store_fault_pct(mut self, pct: Percent) -> Self {
        self.store_fault_pct = pct;
        self
    }

    /// Override `oversized_splice_pct` on this [`FaultProfile`].
    #[inline]
    #[must_use]
    pub const fn with_oversized_splice_pct(mut self, pct: Percent) -> Self {
        self.oversized_splice_pct = pct;
        self
    }

    /// Validate five raw `u8` percentages (`0..=100`) into a [`FaultProfile`].
    ///
    /// # Errors
    ///
    /// Returns [`PercentError`] if any supplied raw percentage exceeds `100`.
    pub fn try_from_raw(
        reorder: u8,
        in_doubt: u8,
        cancel_race: u8,
        malformed_splice: u8,
        crash_recover: u8,
    ) -> Result<Self, PercentError> {
        Ok(Self {
            reorder_pct: Percent::try_new(reorder)?,
            in_doubt_pct: Percent::try_new(in_doubt)?,
            cancel_race_pct: Percent::try_new(cancel_race)?,
            malformed_splice_pct: Percent::try_new(malformed_splice)?,
            crash_recover_pct: Percent::try_new(crash_recover)?,
            store_fault_pct: Percent::ZERO,
            oversized_splice_pct: Percent::ZERO,
        })
    }

    /// Return `true` when every fault-injection probability is `0`.
    #[inline]
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.reorder_pct.is_zero()
            && self.in_doubt_pct.is_zero()
            && self.cancel_race_pct.is_zero()
            && self.malformed_splice_pct.is_zero()
            && self.crash_recover_pct.is_zero()
            && self.store_fault_pct.is_zero()
            && self.oversized_splice_pct.is_zero()
    }

    /// Return `true` when at least one fault-injection probability is non-zero.
    #[inline]
    #[must_use]
    pub const fn has_any_fault(&self) -> bool {
        !self.is_clean()
    }
}

/// Reusable `proptest` strategy matching [`Percent::sample_bimodal`]'s five corner-biased buckets.
#[cfg(any(test, feature = "proptest"))]
pub fn arb_percent_bimodal() -> impl Strategy<Value = Percent> {
    prop_oneof![Just(0u8), 1u8..=15u8, 16u8..=84u8, 85u8..=99u8, Just(100u8),]
        .prop_map(|raw| Percent::try_new(raw).unwrap_or(Percent::HUNDRED))
}

/// Reusable `proptest` strategy matching [`FaultProfile::sample_bimodal`], mixing
/// explicit extreme corner presets with independent bimodal fault axes.
#[cfg(any(test, feature = "proptest"))]
pub fn arb_fault_profile_bimodal() -> impl Strategy<Value = FaultProfile> {
    let independent = (
        arb_percent_bimodal(),
        arb_percent_bimodal(),
        arb_percent_bimodal(),
        arb_percent_bimodal(),
        arb_percent_bimodal(),
        arb_percent_bimodal(),
        arb_percent_bimodal(),
    )
        .prop_map(
            |(
                reorder_pct,
                in_doubt_pct,
                cancel_race_pct,
                malformed_splice_pct,
                crash_recover_pct,
                store_fault_pct,
                oversized_splice_pct,
            )| FaultProfile {
                reorder_pct,
                in_doubt_pct,
                cancel_race_pct,
                malformed_splice_pct,
                crash_recover_pct,
                store_fault_pct,
                oversized_splice_pct,
            },
        );
    prop_oneof![
        1 => Just(FaultProfile::clean()),
        1 => Just(FaultProfile::extreme_store_faults()),
        1 => Just(FaultProfile::extreme_reorder_cancel()),
        1 => Just(FaultProfile::extreme_splice_pressure()),
        28 => independent,
    ]
}

#[cfg(test)]
mod tests {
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
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{FaultProfile, Percent, arb_fault_profile_bimodal, arb_percent_bimodal};
    use crate::rng::SimRng;

    mod percent {
        use super::*;

        proptest! {
            #[test]
            fn try_new_matches_zero_through_hundred_inclusive(raw in any::<u8>()) {
                let parsed = Percent::try_new(raw);
                prop_assert_eq!(parsed.is_ok(), raw <= 100);
                if let Ok(pct) = parsed {
                    prop_assert_eq!(pct.as_u8(), raw);
                    prop_assert_eq!(pct.is_zero(), raw == 0);
                    prop_assert_eq!(pct.is_nonzero(), raw > 0);
                }
            }
            #[test]
            fn arb_percent_bimodal_always_produces_valid_percent(pct in arb_percent_bimodal()) {
                prop_assert!(pct.as_u8() <= 100);
                prop_assert_eq!(pct.is_zero(), pct.as_u8() == 0);
                prop_assert_eq!(pct.is_nonzero(), pct.as_u8() > 0);
            }
        }
    }

    mod fault_profile {
        use super::*;

        proptest! {
            #[test]
            fn arb_fault_profile_bimodal_preserves_clean_predicate(
                profile in arb_fault_profile_bimodal(),
            ) {
                prop_assert_eq!(profile.has_any_fault(), !profile.is_clean());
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
}
