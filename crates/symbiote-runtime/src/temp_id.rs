//! Injectable temporary path and identifier allocation seam ([`TempIdPort`]),
//! real-OS [`OsTempIdPort`], and deterministic [`ManualTempIdPort`].
//!
//! Keeps temporary file, schema directory, and cgroup leaf allocation decoupled
//! from direct `std::process::id()`, process-global counters, `RandomState`,
//! and `std::env::temp_dir()` reads so Deterministic Simulation Testing and
//! unit tests control temporary names deterministically.

use core::hash::BuildHasher as _;
use core::num::NonZeroU32;
use std::collections::hash_map::RandomState;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// Injectable seam for temporary directory lookup, owner ID attribution,
/// monotonic temporary sequence allocation, and collision-avoidance nonces.
pub trait TempIdPort: Send + Sync {
    /// Return the base directory used for ephemeral temporary files and directories.
    #[must_use]
    fn temp_dir(&self) -> PathBuf;

    /// Return the non-zero owner identifier embedded in temporary names for
    /// stale-entry attribution (the current OS PID in [`OsTempIdPort`]).
    #[must_use]
    fn owner_id(&self) -> NonZeroU32;

    /// Allocate the next monotonically advancing sequence number for temporary
    /// names created through this port.
    #[must_use]
    fn next_seq(&self) -> u64;

    /// Return a 64-bit collision-avoidance nonce for temporary directory naming.
    ///
    /// `attempt == 0` selects the stable process-level baseline nonce; retry
    /// attempts (`attempt > 0`) derive distinct collision-avoidance nonces.
    #[must_use]
    fn next_nonce(&self, attempt: u64) -> u64;
}

impl<T: TempIdPort + ?Sized> TempIdPort for &T {
    #[inline]
    fn temp_dir(&self) -> PathBuf {
        (**self).temp_dir()
    }

    #[inline]
    fn owner_id(&self) -> NonZeroU32 {
        (**self).owner_id()
    }

    #[inline]
    fn next_seq(&self) -> u64 {
        (**self).next_seq()
    }

    #[inline]
    fn next_nonce(&self, attempt: u64) -> u64 {
        (**self).next_nonce(attempt)
    }
}

impl<T: TempIdPort + ?Sized> TempIdPort for Arc<T> {
    #[inline]
    fn temp_dir(&self) -> PathBuf {
        (**self).temp_dir()
    }

    #[inline]
    fn owner_id(&self) -> NonZeroU32 {
        (**self).owner_id()
    }

    #[inline]
    fn next_seq(&self) -> u64 {
        (**self).next_seq()
    }

    #[inline]
    fn next_nonce(&self, attempt: u64) -> u64 {
        (**self).next_nonce(attempt)
    }
}

static OS_TEMP_ID_SEQ: AtomicU64 = AtomicU64::new(1);
static OS_PROCESS_TEMP_NONCE: OnceLock<u64> = OnceLock::new();

#[inline]
const fn nonzero_owner_id(raw: u32) -> NonZeroU32 {
    NonZeroU32::MIN.saturating_add(raw.saturating_sub(1))
}

fn fresh_os_temp_nonce(owner_id: u32, salt: u64) -> u64 {
    RandomState::new().hash_one((owner_id, salt))
}

/// Production [`TempIdPort`] backed by [`std::env::temp_dir`], [`std::process::id`],
/// a process-wide atomic sequence counter, and [`RandomState`] entropy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OsTempIdPort;

impl OsTempIdPort {
    /// Construct an [`OsTempIdPort`].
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

impl TempIdPort for OsTempIdPort {
    #[inline]
    fn temp_dir(&self) -> PathBuf {
        std::env::temp_dir()
    }

    #[inline]
    fn owner_id(&self) -> NonZeroU32 {
        nonzero_owner_id(std::process::id())
    }

    #[inline]
    fn next_seq(&self) -> u64 {
        OS_TEMP_ID_SEQ.fetch_add(1, Ordering::Relaxed)
    }

    #[inline]
    fn next_nonce(&self, attempt: u64) -> u64 {
        let owner = self.owner_id().get();
        if attempt == 0 {
            *OS_PROCESS_TEMP_NONCE.get_or_init(|| fresh_os_temp_nonce(owner, 0))
        } else {
            fresh_os_temp_nonce(owner, attempt)
        }
    }
}

/// Deterministic in-memory [`TempIdPort`] for unit tests and Deterministic
/// Simulation Testing with zero OS process-ID, environment, or entropy reads.
#[derive(Debug)]
pub struct ManualTempIdPort {
    temp_dir: PathBuf,
    owner_id: NonZeroU32,
    next_seq: AtomicU64,
    nonce_base: u64,
}

impl ManualTempIdPort {
    /// Construct a [`ManualTempIdPort`] rooted at `temp_dir` with `owner_id`,
    /// sequence counter starting at `1`, and nonce base `0`.
    #[inline]
    #[must_use]
    pub fn new(temp_dir: impl Into<PathBuf>, owner_id: NonZeroU32) -> Self {
        Self { temp_dir: temp_dir.into(), owner_id, next_seq: AtomicU64::new(1), nonce_base: 0 }
    }

    /// Override the initial sequence number returned on the next
    /// [`TempIdPort::next_seq`] call.
    #[inline]
    #[must_use]
    pub fn with_initial_seq(self, seq: u64) -> Self {
        self.next_seq.store(seq, Ordering::Release);
        self
    }

    /// Override the deterministic base value used by [`TempIdPort::next_nonce`].
    #[inline]
    #[must_use]
    pub const fn with_nonce_base(mut self, nonce_base: u64) -> Self {
        self.nonce_base = nonce_base;
        self
    }

    /// Return the next sequence number that will be issued without advancing
    /// the counter.
    #[inline]
    #[must_use]
    pub fn peek_next_seq(&self) -> u64 {
        self.next_seq.load(Ordering::Acquire)
    }
}

impl TempIdPort for ManualTempIdPort {
    #[inline]
    fn temp_dir(&self) -> PathBuf {
        self.temp_dir.clone()
    }

    #[inline]
    fn owner_id(&self) -> NonZeroU32 {
        self.owner_id
    }

    #[inline]
    fn next_seq(&self) -> u64 {
        self.next_seq.fetch_add(1, Ordering::Relaxed)
    }

    #[inline]
    fn next_nonce(&self, attempt: u64) -> u64 {
        self.nonce_base.wrapping_add(attempt)
    }
}

#[cfg(test)]
#[path = "../tests/unit/temp_id.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/temp_id.rs"]
mod proptests;
