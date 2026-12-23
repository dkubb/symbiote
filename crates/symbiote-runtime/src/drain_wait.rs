//! Injectable deterministic drain and poll wait seam ([`DrainWaitPort`]),
//! clock-backed [`ClockDrainWait`], and deterministic [`ManualDrainWait`].
//!
//! Keeps blocked-poll, worker-draining, and orphan-cleanup wait loops decoupled
//! from raw OS sleep calls so production execution delegates cleanly to
//! [`ClockPort`] while Deterministic Simulation Testing drives drain waits
//! through virtual time with zero wall-clock delay.

use core::time::Duration;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::clock::{ClockPort, ManualClock, SystemClock, duration_to_millis_ceil};

/// Closed classification of a bounded drain or poll wait requested through
/// [`DrainWaitPort`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DrainWaitKind {
    /// Waiting between blocked `Coordinator` polls during normal execution.
    #[verin(wire = "blocked_poll")]
    BlockedPoll,
    /// Waiting while draining in-flight worker handles or pending exits.
    #[verin(wire = "worker_drain")]
    WorkerDrain,
    /// Waiting between orphan-cleanup stop confirmation retry attempts.
    #[verin(wire = "orphan_cleanup")]
    OrphanCleanup,
}

/// Injectable deterministic wait seam for blocked-poll, worker-draining, and
/// orphan-cleanup loops.
pub trait DrainWaitPort: Send + Sync {
    /// Wait (or advance virtual time) by `duration` for the given `kind` of
    /// drain or poll pause.
    fn wait(&self, kind: DrainWaitKind, duration: Duration);
}

impl<W: DrainWaitPort + ?Sized> DrainWaitPort for &W {
    #[inline]
    fn wait(&self, kind: DrainWaitKind, duration: Duration) {
        (**self).wait(kind, duration);
    }
}

impl<W: DrainWaitPort + ?Sized> DrainWaitPort for Arc<W> {
    #[inline]
    fn wait(&self, kind: DrainWaitKind, duration: Duration) {
        (**self).wait(kind, duration);
    }
}

/// Generic [`DrainWaitPort`] adapter delegating every wait to an injected
/// [`ClockPort`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockDrainWait<C = SystemClock> {
    clock: C,
}

impl<C> ClockDrainWait<C> {
    /// Construct a [`ClockDrainWait`] delegating waits to `clock`.
    #[inline]
    #[must_use]
    pub const fn new(clock: C) -> Self {
        Self { clock }
    }

    /// Borrow the underlying [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }
}

impl<C: ClockPort> DrainWaitPort for ClockDrainWait<C> {
    #[inline]
    fn wait(&self, _kind: DrainWaitKind, duration: Duration) {
        self.clock.sleep(duration);
    }
}

fn atomic_saturating_add(target: &AtomicU64, delta: u64) {
    let mut current = target.load(Ordering::Acquire);
    loop {
        let next = current.saturating_add(delta);
        match target.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return,
            Err(observed) => current = observed,
        }
    }
}

/// Deterministic virtual [`DrainWaitPort`] backed by [`ManualClock`] that
/// advances virtual time immediately with zero OS sleep latency while recording
/// per-[`DrainWaitKind`] wait counts and total waited milliseconds.
#[derive(Debug)]
pub struct ManualDrainWait {
    clock: Arc<ManualClock>,
    blocked_poll_waits: AtomicU64,
    worker_drain_waits: AtomicU64,
    orphan_cleanup_waits: AtomicU64,
    total_waited_ms: AtomicU64,
}

impl Default for ManualDrainWait {
    #[inline]
    fn default() -> Self {
        Self::standalone()
    }
}

impl ManualDrainWait {
    /// Construct a [`ManualDrainWait`] driving the shared virtual `clock`.
    #[inline]
    #[must_use]
    pub const fn new(clock: Arc<ManualClock>) -> Self {
        Self {
            clock,
            blocked_poll_waits: AtomicU64::new(0),
            worker_drain_waits: AtomicU64::new(0),
            orphan_cleanup_waits: AtomicU64::new(0),
            total_waited_ms: AtomicU64::new(0),
        }
    }

    /// Construct a [`ManualDrainWait`] backed by a fresh [`ManualClock`]
    /// starting at `0 ms`.
    #[inline]
    #[must_use]
    pub fn standalone() -> Self {
        Self::new(Arc::new(ManualClock::new()))
    }

    /// Borrow the shared virtual [`ManualClock`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &Arc<ManualClock> {
        &self.clock
    }

    /// Return the number of [`DrainWaitPort::wait`] invocations observed for `kind`.
    #[inline]
    #[must_use]
    pub fn wait_count(&self, kind: DrainWaitKind) -> u64 {
        let counter = match kind {
            DrainWaitKind::BlockedPoll => &self.blocked_poll_waits,
            DrainWaitKind::WorkerDrain => &self.worker_drain_waits,
            DrainWaitKind::OrphanCleanup => &self.orphan_cleanup_waits,
        };
        counter.load(Ordering::Acquire)
    }

    /// Return the total number of [`DrainWaitPort::wait`] invocations across all
    /// [`DrainWaitKind`] variants (saturating at `u64::MAX`).
    #[inline]
    #[must_use]
    pub fn total_wait_count(&self) -> u64 {
        self.blocked_poll_waits
            .load(Ordering::Acquire)
            .saturating_add(self.worker_drain_waits.load(Ordering::Acquire))
            .saturating_add(self.orphan_cleanup_waits.load(Ordering::Acquire))
    }

    /// Return the cumulative waited milliseconds observed across all
    /// [`DrainWaitPort::wait`] calls (rounding non-zero sub-millisecond waits up
    /// to `1 ms` and saturating at `u64::MAX`).
    #[inline]
    #[must_use]
    pub fn total_waited_millis(&self) -> u64 {
        self.total_waited_ms.load(Ordering::Acquire)
    }
}

impl DrainWaitPort for ManualDrainWait {
    fn wait(&self, kind: DrainWaitKind, duration: Duration) {
        let counter = match kind {
            DrainWaitKind::BlockedPoll => &self.blocked_poll_waits,
            DrainWaitKind::WorkerDrain => &self.worker_drain_waits,
            DrainWaitKind::OrphanCleanup => &self.orphan_cleanup_waits,
        };
        atomic_saturating_add(counter, 1);
        atomic_saturating_add(&self.total_waited_ms, duration_to_millis_ceil(duration));
        self.clock.sleep(duration);
    }
}

/// Poll `step` until it yields `Ok(Some(value))`, fails with `Err(err)`, or
/// exhausts `max_polls` attempts, waiting `poll_interval` via `wait` between
/// pending attempts.
///
/// Returns `Ok(None)` when `max_polls == 0` or all `max_polls` attempts return
/// `Ok(None)`.
///
/// # Errors
///
/// Propagates the first `Err(E)` returned by `step`.
pub fn drain_until<W, T, E, F>(
    wait: &W,
    kind: DrainWaitKind,
    poll_interval: Duration,
    max_polls: usize,
    mut step: F,
) -> Result<Option<T>, E>
where
    W: DrainWaitPort + ?Sized,
    F: FnMut() -> Result<Option<T>, E>,
{
    for poll in 0..max_polls {
        if let Some(done) = step()? {
            return Ok(Some(done));
        }
        if poll + 1 < max_polls {
            wait.wait(kind, poll_interval);
        }
    }
    Ok(None)
}

#[cfg(test)]
#[path = "../tests/unit/drain_wait.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/drain_wait.rs"]
mod proptests;
