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
    #[expect(
        clippy::implicit_saturating_sub,
        reason = "explicit comparison allows Verus to verify saturating subtraction in const fn"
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

pub(crate) fn duration_to_millis_ceil(duration: Duration) -> u64 {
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemClock;

impl SystemClock {
    /// Construct a [`SystemClock`].
    #[expect(
        clippy::new_without_default,
        reason = "concrete real-world ports intentionally omit Default so non-root modules cannot bypass composition-root isolation via Default::default() or #[derive(Default)]"
    )]
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl ClockPort for SystemClock {
    #[inline]
    #[expect(
        clippy::disallowed_methods,
        reason = "SystemClock is the sole production OS monotonic clock composition root"
    )]
    fn now(&self) -> MonotonicInstant {
        let origin = PROCESS_CLOCK_ORIGIN.get_or_init(Instant::now);
        let elapsed_ms = u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX);
        MonotonicInstant::from_millis(elapsed_ms)
    }

    #[inline]
    #[expect(
        clippy::disallowed_methods,
        reason = "SystemClock is the sole production OS wall clock composition root"
    )]
    fn now_epoch_millis(&self) -> EpochMillis {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
        EpochMillis::from_millis(millis)
    }

    #[inline]
    #[expect(
        clippy::disallowed_methods,
        reason = "SystemClock is the sole production OS thread sleep composition root"
    )]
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
        let mut updated = 0u64;
        let _ = self.now_ms.try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            let next = current.saturating_add(delta_ms);
            updated = next;
            Some(next)
        });
        MonotonicInstant::from_millis(updated)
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
#[path = "../tests/unit/clock.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/clock.rs"]
mod proptests;
