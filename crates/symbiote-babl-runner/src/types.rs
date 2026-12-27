//! Shared Verus-verified domain types and exclusive single-writer file locking
//! helpers used across `symbiote-babl-runner` and Tier 5 CLI callers.

use core::num::{NonZeroU16, NonZeroU32};
use std::fs::File;

use crate::error::RunnerError;

/// Validated non-empty path to a `dag-chart` `plan.yaml` file (`1..=4096` printable bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=4096), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PlanPath(String);

/// Bounded polling interval in milliseconds (`1..=60_000`).
///
/// Backed by [`NonZeroU16`] so `0` is unrepresentable in layout and
/// `Option<PollIntervalMs>` carries zero size overhead.
#[verin::domain(1..=60_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PollIntervalMs(NonZeroU16);

const _: () = assert!(
    core::mem::size_of::<Option<PollIntervalMs>>() == core::mem::size_of::<PollIntervalMs>()
);
const _: () = assert!(core::mem::size_of::<PollIntervalMs>() == core::mem::size_of::<u16>());

/// Bounded positive DST seed count (`1..=100_000`).
///
/// Backed by [`NonZeroU32`] so `0` is unrepresentable in layout and
/// `Option<SeedCount>` carries zero size overhead.
#[verin::domain(1..=100_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SeedCount(NonZeroU32);

const _: () =
    assert!(core::mem::size_of::<Option<SeedCount>>() == core::mem::size_of::<SeedCount>());
const _: () = assert!(core::mem::size_of::<SeedCount>() == core::mem::size_of::<u32>());

verin::verus! {
    impl PollIntervalMs {
        /// Return the underlying poll interval in milliseconds as `u16` (`1..=60_000`).
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                1 <= out && out <= 60_000,
        {
            self.as_inner().get()
        }

        /// Return the underlying poll interval in milliseconds widened to `u64` (`1..=60_000`).
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 60_000,
        {
            self.as_u16() as u64
        }
    }

    impl SeedCount {
        /// Return the underlying DST seed count as `u32` (`1..=100_000`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= 100_000,
        {
            self.as_inner().get()
        }

        /// Return the underlying DST seed count widened to `u64` (`1..=100_000`).
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 100_000,
        {
            self.as_u32() as u64
        }
    }
}

/// Closed set selecting text vs. JSON CLI output formatting.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OutputFormat {
    /// Human-readable plain text summary output.
    #[verin(wire = "text")]
    Text,
    /// Pretty-printed structured JSON output.
    #[verin(wire = "json")]
    Json,
}

/// RAII guard owning a locked [`File`] and releasing the exclusive OS lock on drop.
#[derive(Debug)]
pub struct ExclusiveFileGuard(File);

impl ExclusiveFileGuard {
    /// Borrow the underlying locked [`File`].
    #[inline]
    #[must_use]
    pub const fn file(&self) -> &File {
        &self.0
    }

    /// Mutably borrow the underlying locked [`File`].
    #[inline]
    #[must_use]
    pub const fn file_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

impl Drop for ExclusiveFileGuard {
    fn drop(&mut self) {
        drop(self.0.unlock());
    }
}

/// Acquire a non-blocking exclusive OS file lock on `file`, failing closed with
/// [`RunnerError::Io`] if another active writer holds the lock.
///
/// # Errors
///
/// Returns [`RunnerError::Io`] on lock contention or OS locking failure.
pub fn lock_exclusive_file(
    file: File,
    operation: &'static str,
) -> Result<ExclusiveFileGuard, RunnerError> {
    file.try_lock()
        .map_err(|err| RunnerError::Io { operation, detail: err.to_string() })
        .map(|()| ExclusiveFileGuard(file))
}

#[cfg(test)]
#[path = "../tests/unit/types.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/types.rs"]
mod proptests;
