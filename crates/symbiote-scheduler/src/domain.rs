//! Bounded `verin` domain types for `symbiote-scheduler`.

#[cfg(verus_keep_ghost)]
use vstd::prelude::View;

/// Maximum admitted in-flight `Job` count per `Session` in `1..=1024`.
///
/// Zero is invalid because a `Session` must admit at least one `Job` to make
/// progress. Values above `1024` are rejected to keep admission bounded.
#[verin::domain(1..=1024)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Capacity(usize);

/// Bounded count of currently admitted in-flight `Job`s in `0..=2_147_483_647`.
#[verin::domain(0..=2_147_483_647)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AdmissionCount(usize);

/// Bounded count of queued `Created` `Job`s awaiting submission in `0..=2_147_483_647`.
#[verin::domain(0..=2_147_483_647)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CreatedJobCount(usize);

/// Bounded remaining submission capacity in `0..=1024`.
#[verin::domain(0..=1024)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AvailableCapacity(usize);

/// Validated non-zero pair of admitted and queued `Job` counts for a `Blocked` disposition.
///
/// Cross-field invariant enforces `admitted > 0 || queued > 0`, making
/// `Blocked(0, 0)` unrepresentable by construction.
#[verin::model]
#[verin::check(
    NoBlockedWork,
    "blocked disposition requires at least one admitted or queued job",
    exec = Self::check_non_empty,
    spec = Self::spec_non_empty
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockedCounts {
    /// Count of admitted in-flight `Job`s (`Submitted`, `Running`, `InDoubt`, `CancelObserved`).
    admitted: AdmissionCount,
    /// Count of queued `Created` `Job`s awaiting submission.
    queued: CreatedJobCount,
}

/// Closed state indicating whether any `Created` `Job`s are queued for submission.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CreatedQueueState {
    /// Zero `Created` `Job`s are currently queued.
    #[verin(wire = "empty")]
    Empty,
    /// At least one `Created` `Job` is queued for submission.
    #[verin(wire = "non_empty")]
    NonEmpty,
}

/// Closed state indicating whether any unmatched guarded data `Token`s exist.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UnmatchedTokenState {
    /// Zero unmatched guarded data `Token`s exist.
    #[verin(wire = "none")]
    None,
    /// At least one unmatched guarded data `Token` exists.
    #[verin(wire = "present")]
    Present,
}

/// Closed state indicating whether any non-submission transition or expansion work is ready.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReadyWorkState {
    /// No ready atomic transition, composite entry/exit, or pending expansion exists.
    #[verin(wire = "none")]
    None,
    /// At least one ready transition or pending expansion can make progress.
    #[verin(wire = "available")]
    Available,
}

/// Named total-order tie-breaking key `(rank_key, causal_depth, job_id)` for `Scheduler` ranking.
#[verin::model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TieBreakKey {
    /// Policy-assigned numeric priority rank (`0..=9223372036854775807`).
    #[verin(0..=9223372036854775807)]
    rank_key: u64,
    /// View-independent causal depth (`0..=65535`).
    #[verin(0..=65535)]
    causal_depth: u32,
    /// Unique `Job` identifier (`1..=9223372036854775807`).
    #[verin(1..=9223372036854775807)]
    job_id: u64,
}

/// Closed four-state classification of `SessionDisposition` priority.
///
/// Priority strictly follows declaration order: `Selected` outranks `Blocked`,
/// `Blocked` outranks `Stuck`, and `Stuck` outranks `Waiting`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DispositionKind {
    /// Ready `Created` `Job`s selected for submission within remaining capacity.
    #[verin(wire = "selected")]
    Selected,
    /// Active admitted `Job`s or exhausted capacity block new submissions.
    #[verin(wire = "blocked")]
    Blocked,
    /// Unmatched guarded `Token`s exist with zero ready transitions or pending expansions.
    #[verin(wire = "stuck")]
    Stuck,
    /// Quiescent `Session` awaiting materialization, expansion, or continuation.
    #[verin(wire = "waiting")]
    Waiting,
}

verin::verus! {
    impl Capacity {
        /// Return the underlying raw `usize` capacity bound in `1..=1024`.
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                1 <= out && out <= 1024,
        {
            *self.as_inner()
        }
    }

    impl AdmissionCount {
        /// Return the underlying raw `usize` admitted count in `0..=2_147_483_647`.
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                out <= 2_147_483_647,
        {
            *self.as_inner()
        }
    }

    impl CreatedJobCount {
        /// Return the underlying raw `usize` created-job count in `0..=2_147_483_647`.
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                out <= 2_147_483_647,
        {
            *self.as_inner()
        }
    }

    impl AvailableCapacity {
        /// Return the underlying raw `usize` available capacity in `0..=1024`.
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                out <= 1024,
        {
            *self.as_inner()
        }
    }

    impl BlockedCounts {
        /// Specification predicate enforcing `admitted@ > 0 || queued@ > 0`.
        pub open spec fn spec_non_empty(admitted: AdmissionCount, queued: CreatedJobCount) -> bool {
            admitted@ > 0 || queued@ > 0
        }

        /// Executable predicate matching [`Self::spec_non_empty`].
        #[inline]
        fn check_non_empty(admitted: &AdmissionCount, queued: &CreatedJobCount) -> (out: bool)
            ensures
                out == Self::spec_non_empty(*admitted, *queued),
        {
            admitted.as_usize() > 0 || queued.as_usize() > 0
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/domain.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/domain.rs"]
mod proptests;
