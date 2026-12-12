//! Verus-verified `Percent` domain and five-class `FaultProfile` presets.

#[cfg(verus_keep_ghost)]
use vstd::prelude::View;

/// Bounded percentage probability in `0..=100`.
#[verin::domain(0..=100)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Percent(u8);

impl Percent {
    /// Zero percent probability (`0`).
    pub const ZERO: Self = Self::const_new::<0>();

    /// Certain probability (`100`).
    pub const HUNDRED: Self = Self::const_new::<100>();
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

#[cfg(test)]
mod tests {
    use core::str::FromStr;

    use verin::DomainType;

    use super::{FaultProfile, Percent};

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

    use super::{FaultProfile, Percent};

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
        }
    }

    mod fault_profile {
        use super::*;

        proptest! {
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
