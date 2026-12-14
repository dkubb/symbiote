//! Injectable monotonic [`ClockPort`] seam, [`SystemClock`], and deterministic [`ManualClock`].
//!
//! Keeps production timing logic decoupled from raw OS clock and sleep calls so
//! Deterministic Simulation Testing and unit tests control deadlines and waits
//! deterministically without real wall-clock delays.

use core::time::Duration;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use symbiote_kernel::EpochMillis;

#[cfg(verus_keep_ghost)]
use vstd::prelude::int;

verin::verus! {

/// Monotonic timestamp expressed in milliseconds since an arbitrary clock origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MonotonicInstant {
    millis: u64,
}

impl MonotonicInstant {
    /// Spec accessor for the underlying millisecond counter.
    pub closed spec fn spec_millis(self) -> u64 {
        self.millis
    }

    /// Construct a [`MonotonicInstant`] from an explicit millisecond offset.
    #[inline]
    #[must_use]
    pub const fn from_millis(millis: u64) -> (out: Self)
        ensures
            out.spec_millis() == millis,
    {
        Self { millis }
    }

    /// Return the underlying monotonic millisecond offset.
    #[inline]
    #[must_use]
    pub const fn as_millis(self) -> (out: u64)
        ensures
            out == self.spec_millis(),
    {
        self.millis
    }

    /// Advance this instant by `delta_ms` milliseconds, saturating at `u64::MAX`.
    #[inline]
    #[must_use]
    pub const fn saturating_add_millis(self, delta_ms: u64) -> (out: Self)
        ensures
            out.spec_millis() >= self.spec_millis(),
            if (self.spec_millis() as int) + (delta_ms as int) <= u64::MAX as int {
                out.spec_millis() as int == (self.spec_millis() as int) + (delta_ms as int)
            } else {
                out.spec_millis() == u64::MAX
            },
    {
        if self.millis > u64::MAX - delta_ms {
            Self { millis: u64::MAX }
        } else {
            Self { millis: self.millis + delta_ms }
        }
    }

    /// Return elapsed milliseconds since `earlier`, saturating at `0` when `self < earlier`.
    #[inline]
    #[must_use]
    #[cfg_attr(
        not(verus_keep_ghost),
        expect(
            clippy::implicit_saturating_sub,
            reason = "explicit comparison allows Verus to verify saturating subtraction in const fn"
        )
    )]
    pub const fn saturating_duration_since(self, earlier: Self) -> (out: u64)
        ensures
            if self.spec_millis() >= earlier.spec_millis() {
                out as int == (self.spec_millis() as int) - (earlier.spec_millis() as int)
            } else {
                out == 0
            },
    {
        if self.millis >= earlier.millis {
            self.millis - earlier.millis
        } else {
            0
        }
    }

    /// Return `true` if and only if this instant has reached or passed `deadline`.
    #[inline]
    #[must_use]
    pub const fn has_reached(self, deadline: Self) -> (out: bool)
        ensures
            out == (self.spec_millis() >= deadline.spec_millis()),
    {
        self.millis >= deadline.millis
    }
}

} // verin::verus!

impl MonotonicInstant {
    /// Zero origin offset (`0 ms`).
    pub const ZERO: Self = Self::from_millis(0);

    /// Advance this instant by `duration`, rounding any non-zero sub-millisecond
    /// remainder up to the next millisecond and saturating at `u64::MAX`.
    #[inline]
    #[must_use]
    pub fn saturating_add(self, duration: Duration) -> Self {
        self.saturating_add_millis(duration_to_millis_ceil(duration))
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for MonotonicInstant {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_u64(self.as_millis())
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for MonotonicInstant {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        u64::deserialize(deserializer).map(Self::from_millis)
    }
}

fn duration_to_millis_ceil(duration: Duration) -> u64 {
    if duration.is_zero() {
        return 0;
    }
    let whole_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    if duration.subsec_nanos().is_multiple_of(1_000_000) {
        whole_ms
    } else {
        whole_ms.saturating_add(1)
    }
}

/// Injectable monotonic time and wait seam for adapters, runtime loops, and DST.
pub trait ClockPort: Send + Sync {
    /// Return the current monotonic timestamp in milliseconds.
    #[must_use]
    fn now(&self) -> MonotonicInstant;

    /// Return the current wall-clock timestamp in milliseconds for durable
    /// cross-restart `Job` deadlines.
    ///
    /// Defaults to projecting [`Self::now`] from origin `0` for test doubles
    /// that only supply monotonic timestamps. [`SystemClock`] reads the OS wall
    /// clock; [`ManualClock`] adds its configurable wall-clock origin.
    #[must_use]
    fn now_epoch_millis(&self) -> EpochMillis {
        EpochMillis::from_millis(self.now().as_millis())
    }

    /// Sleep or advance virtual time by `duration`.
    fn sleep(&self, duration: Duration);
}

impl<C: ClockPort + ?Sized> ClockPort for &C {
    #[inline]
    fn now(&self) -> MonotonicInstant {
        (**self).now()
    }

    #[inline]
    fn now_epoch_millis(&self) -> EpochMillis {
        (**self).now_epoch_millis()
    }

    #[inline]
    fn sleep(&self, duration: Duration) {
        (**self).sleep(duration);
    }
}

impl<C: ClockPort + ?Sized> ClockPort for Arc<C> {
    #[inline]
    fn now(&self) -> MonotonicInstant {
        (**self).now()
    }

    #[inline]
    fn now_epoch_millis(&self) -> EpochMillis {
        (**self).now_epoch_millis()
    }

    #[inline]
    fn sleep(&self, duration: Duration) {
        (**self).sleep(duration);
    }
}

static PROCESS_CLOCK_ORIGIN: OnceLock<Instant> = OnceLock::new();

/// Production [`ClockPort`] backed by the OS monotonic [`Instant`] and [`thread::sleep`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SystemClock;

impl SystemClock {
    /// Construct a [`SystemClock`].
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl ClockPort for SystemClock {
    #[inline]
    fn now(&self) -> MonotonicInstant {
        let origin = PROCESS_CLOCK_ORIGIN.get_or_init(Instant::now);
        let elapsed_ms = u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX);
        MonotonicInstant::from_millis(elapsed_ms)
    }

    #[inline]
    fn now_epoch_millis(&self) -> EpochMillis {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
        EpochMillis::from_millis(millis)
    }

    #[inline]
    fn sleep(&self, duration: Duration) {
        thread::sleep(duration);
    }
}

/// Deterministic virtual [`ClockPort`] for unit tests and Deterministic Simulation Testing.
///
/// Advances strictly monotonically via [`ManualClock::advance`] /
/// [`ManualClock::advance_millis`] and optionally advances virtual time on
/// [`ClockPort::sleep`] with zero real OS sleep latency.
#[derive(Debug)]
pub struct ManualClock {
    now_ms: AtomicU64,
    epoch_origin_ms: u64,
    sleep_calls: AtomicU64,
    advance_on_sleep: bool,
}

impl Default for ManualClock {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl ManualClock {
    /// Construct a [`ManualClock`] starting at `0 ms` whose [`ClockPort::sleep`]
    /// advances virtual time immediately without blocking.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self::at(MonotonicInstant::ZERO)
    }

    /// Construct a [`ManualClock`] starting at `initial` whose [`ClockPort::sleep`]
    /// advances virtual time immediately without blocking.
    #[inline]
    #[must_use]
    pub const fn at(initial: MonotonicInstant) -> Self {
        Self::at_epoch(initial, EpochMillis::ZERO)
    }

    /// Construct a [`ManualClock`] starting at monotonic `initial` anchored at
    /// wall-clock `origin` so [`ClockPort::now_epoch_millis`] returns
    /// `origin + now`.
    #[inline]
    #[must_use]
    pub const fn at_epoch(initial: MonotonicInstant, origin: EpochMillis) -> Self {
        Self {
            now_ms: AtomicU64::new(initial.as_millis()),
            epoch_origin_ms: origin.as_millis(),
            sleep_calls: AtomicU64::new(0),
            advance_on_sleep: true,
        }
    }

    /// Construct a [`ManualClock`] starting at `initial` whose [`ClockPort::sleep`]
    /// records sleep counts without advancing virtual time (only explicit
    /// [`ManualClock::advance`] calls move time forward).
    #[inline]
    #[must_use]
    pub const fn frozen(initial: MonotonicInstant) -> Self {
        Self {
            now_ms: AtomicU64::new(initial.as_millis()),
            epoch_origin_ms: 0,
            sleep_calls: AtomicU64::new(0),
            advance_on_sleep: false,
        }
    }

    /// Advance the virtual clock by `delta_ms` milliseconds (saturating at `u64::MAX`)
    /// and return the new [`MonotonicInstant`].
    #[must_use]
    pub fn advance_millis(&self, delta_ms: u64) -> MonotonicInstant {
        let mut current = self.now_ms.load(Ordering::Acquire);
        loop {
            let next = current.saturating_add(delta_ms);
            match self.now_ms.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return MonotonicInstant::from_millis(next),
                Err(observed) => current = observed,
            }
        }
    }

    /// Advance the virtual clock by `duration` (rounding non-zero sub-millisecond
    /// remainders up to `1 ms`) and return the new [`MonotonicInstant`].
    #[must_use]
    pub fn advance(&self, duration: Duration) -> MonotonicInstant {
        self.advance_millis(duration_to_millis_ceil(duration))
    }

    /// Return the total number of [`ClockPort::sleep`] invocations observed.
    #[inline]
    #[must_use]
    pub fn sleep_count(&self) -> u64 {
        self.sleep_calls.load(Ordering::Acquire)
    }
}

impl ClockPort for ManualClock {
    #[inline]
    fn now(&self) -> MonotonicInstant {
        MonotonicInstant::from_millis(self.now_ms.load(Ordering::Acquire))
    }

    #[inline]
    fn now_epoch_millis(&self) -> EpochMillis {
        EpochMillis::from_millis(self.epoch_origin_ms).saturating_add_millis(self.now().as_millis())
    }

    #[inline]
    fn sleep(&self, duration: Duration) {
        let _ = self.sleep_calls.fetch_add(1, Ordering::AcqRel);
        if self.advance_on_sleep {
            let _ = self.advance(duration);
        }
    }
}

#[cfg(test)]
mod tests {
    use core::time::Duration;
    use std::sync::Arc;

    use symbiote_kernel::EpochMillis;

    use super::{ClockPort, ManualClock, MonotonicInstant, SystemClock};

    mod monotonic_instant {
        use super::*;

        mod from_millis {
            use super::*;

            #[test]
            fn constructs_zero_and_explicit_offsets() {
                assert_eq!(MonotonicInstant::ZERO, MonotonicInstant::from_millis(0));
                assert_eq!(MonotonicInstant::from_millis(500).as_millis(), 500);
                assert_eq!(MonotonicInstant::from_millis(u64::MAX).as_millis(), u64::MAX);
            }
        }

        mod as_millis {
            use super::*;

            #[test]
            fn returns_underlying_millisecond_offset() {
                assert_eq!(MonotonicInstant::ZERO.as_millis(), 0);
                assert_eq!(MonotonicInstant::from_millis(42).as_millis(), 42);
            }
        }

        mod saturating_add_millis {
            use super::*;

            #[test]
            fn advances_within_bounds_and_saturates_at_max() {
                let t0 = MonotonicInstant::ZERO;
                assert_eq!(t0.saturating_add_millis(500), MonotonicInstant::from_millis(500));
                let max = MonotonicInstant::from_millis(u64::MAX);
                assert_eq!(max.saturating_add_millis(1), max);
            }
        }

        mod saturating_duration_since {
            use super::*;

            #[test]
            fn returns_elapsed_or_zero_when_earlier_is_greater() {
                let t0 = MonotonicInstant::ZERO;
                let t1 = MonotonicInstant::from_millis(500);
                assert_eq!(t1.saturating_duration_since(t0), 500);
                assert_eq!(t0.saturating_duration_since(t1), 0);
            }
        }

        mod has_reached {
            use super::*;

            #[test]
            fn returns_true_at_or_after_deadline_and_false_before() {
                let t0 = MonotonicInstant::ZERO;
                let t1 = MonotonicInstant::from_millis(500);
                assert!(t1.has_reached(t0));
                assert!(t1.has_reached(t1));
                assert!(!t0.has_reached(t1));
            }
        }

        mod saturating_add {
            use super::*;

            #[test]
            fn rounds_sub_millisecond_remainders_up_and_saturates_overflow() {
                let t1 = MonotonicInstant::from_millis(500);
                let max = MonotonicInstant::from_millis(u64::MAX);
                assert_eq!(t1.saturating_add(Duration::ZERO), t1);
                assert_eq!(
                    t1.saturating_add(Duration::from_micros(1)),
                    MonotonicInstant::from_millis(501)
                );
                assert_eq!(
                    t1.saturating_add(Duration::from_millis(25)),
                    MonotonicInstant::from_millis(525)
                );
                assert_eq!(t1.saturating_add(Duration::from_secs(u64::MAX)), max);
            }
        }

        #[cfg(feature = "serde")]
        mod serde {
            use super::*;

            #[test]
            fn roundtrips_as_json_u64() {
                let t1 = MonotonicInstant::from_millis(500);
                let json = serde_json::to_string(&t1).ok();
                assert_eq!(json.as_deref(), Some("500"));
                let decoded = json.and_then(|s| serde_json::from_str::<MonotonicInstant>(&s).ok());
                assert_eq!(decoded, Some(t1));
            }
        }
    }

    mod clock_port {
        use super::*;

        struct MonotonicOnlyClock(MonotonicInstant);

        impl ClockPort for MonotonicOnlyClock {
            fn now(&self) -> MonotonicInstant {
                self.0
            }

            fn sleep(&self, _duration: Duration) {}
        }

        mod now_epoch_millis {
            use super::*;

            #[test]
            fn default_projects_monotonic_millis_from_zero_origin() {
                let clock = MonotonicOnlyClock(MonotonicInstant::from_millis(750));
                assert_eq!(clock.now_epoch_millis(), EpochMillis::from_millis(750));
            }

            #[test]
            fn reference_and_arc_impls_forward_to_inner_clock() {
                let anchored = Arc::new(ManualClock::at_epoch(
                    MonotonicInstant::from_millis(100),
                    EpochMillis::from_millis(1_700_000_000_000),
                ));
                let clock_ref: &ManualClock = &anchored;
                assert_eq!(
                    ClockPort::now_epoch_millis(&anchored),
                    EpochMillis::from_millis(1_700_000_000_100)
                );
                assert_eq!(
                    ClockPort::now_epoch_millis(&clock_ref),
                    EpochMillis::from_millis(1_700_000_000_100)
                );
            }
        }
    }

    mod manual_clock {
        use super::*;

        mod new {
            use super::*;

            #[test]
            fn starts_at_zero_with_zero_sleep_calls() {
                let clock = ManualClock::default();
                assert_eq!(clock.now(), MonotonicInstant::ZERO);
                assert_eq!(clock.now_epoch_millis(), EpochMillis::ZERO);
                assert_eq!(clock.sleep_count(), 0);
            }
        }

        mod at {
            use super::*;

            #[test]
            fn starts_at_specified_monotonic_instant() {
                let clock = ManualClock::at(MonotonicInstant::from_millis(250));
                assert_eq!(clock.now(), MonotonicInstant::from_millis(250));
                assert_eq!(clock.now_epoch_millis(), EpochMillis::from_millis(250));
            }
        }

        mod at_epoch {
            use super::*;

            #[test]
            fn anchors_epoch_clock_to_origin_plus_monotonic_instant() {
                let origin = EpochMillis::from_millis(1_700_000_000_000);
                let clock = ManualClock::at_epoch(MonotonicInstant::from_millis(100), origin);
                assert_eq!(clock.now(), MonotonicInstant::from_millis(100));
                assert_eq!(clock.now_epoch_millis(), origin.saturating_add_millis(100));
            }
        }

        mod frozen {
            use super::*;

            #[test]
            fn counts_sleeps_without_advancing_virtual_time() {
                let frozen = ManualClock::frozen(MonotonicInstant::from_millis(42));
                frozen.sleep(Duration::from_secs(10));
                assert_eq!(frozen.now(), MonotonicInstant::from_millis(42));
                assert_eq!(frozen.sleep_count(), 1);
            }
        }

        mod advance_millis {
            use super::*;

            #[test]
            fn advances_monotonic_and_epoch_timestamps_together() {
                let origin = EpochMillis::from_millis(1_700_000_000_000);
                let clock = ManualClock::at_epoch(MonotonicInstant::from_millis(100), origin);
                assert_eq!(clock.advance_millis(400), MonotonicInstant::from_millis(500));
                assert_eq!(clock.now(), MonotonicInstant::from_millis(500));
                assert_eq!(clock.now_epoch_millis(), origin.saturating_add_millis(500));
            }
        }

        mod advance {
            use super::*;

            #[test]
            fn advances_by_rounded_duration_even_when_frozen() {
                let frozen = ManualClock::frozen(MonotonicInstant::from_millis(42));
                assert_eq!(
                    frozen.advance(Duration::from_secs(2)),
                    MonotonicInstant::from_millis(2_042)
                );
            }
        }

        mod sleep_count {
            use super::*;

            #[test]
            fn increments_for_each_sleep_call_through_wrappers() {
                let clock = Arc::new(ManualClock::new());
                let clock_ref: &dyn ClockPort = &*clock;
                clock_ref.sleep(Duration::from_millis(750));
                ClockPort::sleep(&Arc::clone(&clock), Duration::from_micros(50));
                assert_eq!(clock.now(), MonotonicInstant::from_millis(751));
                assert_eq!(clock.sleep_count(), 2);
            }
        }
    }

    mod system_clock {
        use super::*;

        mod new {
            use super::*;

            #[test]
            fn constructs_unit_system_clock() {
                assert_eq!(SystemClock::new(), SystemClock);
            }
        }

        mod clock_port {
            use super::*;

            mod now {
                use super::*;

                #[test]
                fn returns_advancing_monotonic_instants_across_real_time() {
                    let clock = SystemClock::new();
                    let before = clock.now();
                    std::thread::sleep(Duration::from_millis(5));
                    let after = clock.now();
                    assert!(
                        after > before,
                        "expected monotonic time to advance: {before:?} -> {after:?}"
                    );
                }
            }

            mod now_epoch_millis {
                use super::*;

                #[test]
                fn tracks_and_advances_real_unix_epoch_millis() {
                    let clock = SystemClock::new();
                    let os_before = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                    let first = clock.now_epoch_millis().as_millis();
                    let os_after = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(u64::MAX, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                    assert!(first >= os_before && first <= os_after);
                    std::thread::sleep(Duration::from_millis(5));
                    let second = clock.now_epoch_millis().as_millis();
                    assert!(
                        second > first,
                        "expected epoch millis to advance: {first} -> {second}"
                    );
                }
            }

            mod sleep {
                use super::*;

                #[test]
                fn blocks_for_requested_duration_and_advances_monotonic_clock() {
                    let clock = SystemClock::new();
                    let requested = Duration::from_millis(10);
                    let wall_before = std::time::Instant::now();
                    let before = clock.now();
                    clock.sleep(requested);
                    let wall_elapsed = wall_before.elapsed();
                    let after = clock.now();
                    assert!(
                        wall_elapsed >= requested,
                        "expected sleep to block for at least {requested:?}, elapsed={wall_elapsed:?}"
                    );
                    assert!(
                        after.saturating_duration_since(before) >= 10,
                        "expected monotonic clock to advance by at least 10 ms: {before:?} -> {after:?}"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use core::time::Duration;
    use proptest::prelude::*;
    use std::sync::Arc;
    use symbiote_kernel::EpochMillis;

    use super::{ClockPort, ManualClock, MonotonicInstant, SystemClock};

    mod monotonic_instant {
        use super::*;

        mod saturating_add_millis {
            use super::*;

            proptest! {
                #[test]
                fn is_monotonic_and_consistent_with_duration_since(
                    base in any::<u64>(),
                    delta in any::<u64>(),
                ) {
                    let start = MonotonicInstant::from_millis(base);
                    let end = start.saturating_add_millis(delta);
                    prop_assert!(end >= start);
                    prop_assert!(end.has_reached(start));
                    prop_assert_eq!(end.as_millis(), base.saturating_add(delta));
                    prop_assert_eq!(end.saturating_duration_since(start), end.as_millis() - base);
                }
            }
        }
    }

    mod clock_port {
        use super::*;

        struct MonotonicOnlyClock(MonotonicInstant);

        impl ClockPort for MonotonicOnlyClock {
            fn now(&self) -> MonotonicInstant {
                self.0
            }

            fn sleep(&self, _duration: Duration) {}
        }

        mod now_epoch_millis {
            use super::*;

            proptest! {
                #[test]
                fn default_projects_arbitrary_monotonic_millis_from_zero_origin(
                    raw in any::<u64>(),
                ) {
                    let clock = MonotonicOnlyClock(MonotonicInstant::from_millis(raw));
                    prop_assert_eq!(clock.now_epoch_millis(), EpochMillis::from_millis(raw));
                }

                #[test]
                fn reference_and_arc_impls_forward_anchored_epoch_millis(
                    mono_ms in any::<u64>(),
                    origin_ms in any::<u64>(),
                ) {
                    let origin = EpochMillis::from_millis(origin_ms);
                    let anchored =
                        Arc::new(ManualClock::at_epoch(MonotonicInstant::from_millis(mono_ms), origin));
                    let clock_ref: &ManualClock = &anchored;
                    let expected = origin.saturating_add_millis(mono_ms);
                    prop_assert_eq!(ClockPort::now_epoch_millis(&anchored), expected);
                    prop_assert_eq!(ClockPort::now_epoch_millis(&clock_ref), expected);
                }
            }
        }
    }

    mod manual_clock {
        use super::*;

        mod clock_port {
            use super::*;

            proptest! {
                #[test]
                fn repeated_sleeps_advance_monotonic_and_epoch_monotonically(
                    initial in 0u64..100_000,
                    origin_ms in 0u64..1_000_000,
                    steps in prop::collection::vec(0u64..10_000, 1..=32),
                ) {
                    let origin = EpochMillis::from_millis(origin_ms);
                    let clock = ManualClock::at_epoch(MonotonicInstant::from_millis(initial), origin);
                    let mut prev = clock.now();
                    for ms in steps {
                        clock.sleep(Duration::from_millis(ms));
                        let next = clock.now();
                        prop_assert!(next >= prev);
                        prop_assert_eq!(next.saturating_duration_since(prev), ms);
                        prop_assert_eq!(
                            clock.now_epoch_millis(),
                            origin.saturating_add_millis(next.as_millis())
                        );
                        prev = next;
                    }
                }
            }
        }
    }

    mod system_clock {
        use super::*;

        mod new {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(8))]

                #[test]
                fn always_returns_unit_system_clock(_seed in any::<u8>()) {
                    prop_assert_eq!(SystemClock::new(), SystemClock);
                }
            }
        }

        mod clock_port {
            use super::*;

            mod now {
                use super::*;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(4))]

                    #[test]
                    fn repeated_samples_advance_across_real_time(
                        samples in 1usize..=4,
                        wait_ms in 2u64..=5,
                    ) {
                        let clock = SystemClock::new();
                        let start = clock.now();
                        let mut prev = start;
                        for _ in 0..samples {
                            let next = clock.now();
                            prop_assert!(next >= prev);
                            prev = next;
                        }
                        std::thread::sleep(Duration::from_millis(wait_ms));
                        let after = clock.now();
                        prop_assert!(after > start);
                    }
                }
            }

            mod now_epoch_millis {
                use super::*;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(4))]

                    #[test]
                    fn tracks_os_clock_and_advances_across_real_time(wait_ms in 2u64..=5) {
                        let clock = SystemClock::new();
                        let os_before = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                        let first = clock.now_epoch_millis().as_millis();
                        let os_after = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map_or(u64::MAX, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                        prop_assert!(first >= os_before && first <= os_after);
                        std::thread::sleep(Duration::from_millis(wait_ms));
                        let second = clock.now_epoch_millis().as_millis();
                        prop_assert!(second > first);
                    }
                }
            }

            mod sleep {
                use super::*;

                proptest! {
                    #![proptest_config(ProptestConfig::with_cases(4))]

                    #[test]
                    fn sleeps_for_requested_millis_and_advances_monotonic_clock(
                        millis in 5u64..=10,
                    ) {
                        let clock = SystemClock::new();
                        let requested = Duration::from_millis(millis);
                        let wall_before = std::time::Instant::now();
                        let before = clock.now();
                        clock.sleep(requested);
                        let wall_elapsed = wall_before.elapsed();
                        let after = clock.now();
                        prop_assert!(wall_elapsed >= requested);
                        prop_assert!(after.saturating_duration_since(before) >= millis);
                    }
                }
            }
        }
    }
}
