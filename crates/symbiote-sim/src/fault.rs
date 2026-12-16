//! Verus-verified `Percent` domain, bimodal samplers, and `FaultProfile` presets.

#[cfg(any(test, feature = "proptest"))]
use proptest::prelude::*;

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

        /// Clamp `raw` into the valid percentage domain `0..=100`.
        #[inline]
        #[must_use]
        pub const fn saturating_from_u8(raw: u8) -> (out: Self)
            ensures
                raw <= 100 ==> out@ == raw,
                raw > 100 ==> out@ == 100,
        {
            match Self::try_new(raw) {
                Ok(val) => val,
                Err(_) => Self::const_new::<100>(),
            }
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
#[path = "../tests/unit/fault.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/fault.rs"]
mod proptests;
