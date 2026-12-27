//! Bounded `verin` domain types for `symbiote-scheduler`.

use core::num::NonZeroU16;

/// Maximum admitted in-flight `Job` count per `Session` in `1..=1024`.
///
/// Zero is invalid because a `Session` must admit at least one `Job` to make
/// progress. Values above `1024` are rejected to keep admission bounded.
/// Backed by [`NonZeroU16`] so `0` is unrepresentable in layout and
/// `Option<Capacity>` carries zero size overhead.
#[verin::domain(1..=1024)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Capacity(NonZeroU16);

const _: () = assert!(core::mem::size_of::<Option<Capacity>>() == core::mem::size_of::<Capacity>());

/// Bounded count of currently admitted in-flight `Job`s in `0..=2_147_483_647`.
#[verin::domain(0..=2_147_483_647)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AdmissionCount(u32);

const _: () = assert!(core::mem::size_of::<AdmissionCount>() == core::mem::size_of::<u32>());

/// Bounded count of queued `Created` `Job`s awaiting submission in `0..=2_147_483_647`.
#[verin::domain(0..=2_147_483_647)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CreatedJobCount(u32);

const _: () = assert!(core::mem::size_of::<CreatedJobCount>() == core::mem::size_of::<u32>());

/// Bounded remaining submission capacity in `0..=1024`.
#[verin::domain(0..=1024)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AvailableCapacity(u16);

const _: () = assert!(core::mem::size_of::<AvailableCapacity>() == core::mem::size_of::<u16>());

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
        /// Return the underlying positive `u16` capacity bound in `1..=1024`.
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                1 <= out && out <= 1024,
        {
            self.as_inner().get()
        }

        /// Return the underlying capacity bound widened to `usize` (`1..=1024`).
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                1 <= out && out <= 1024,
        {
            self.as_u16() as usize
        }

        /// Validate `raw` (`1..=1024`) and construct a [`Capacity`].
        #[inline]
        #[must_use]
        pub fn try_from_u16(raw: u16) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= 1024) <==> out is Some,
                out matches Some(cap) ==> cap@ == raw,
        {
            let nz = NonZeroU16::new(raw)?;
            Self::try_new(nz).ok()
        }

        /// Validate `raw` (`1..=1024`) and construct a [`Capacity`].
        #[inline]
        #[must_use]
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Verus proves raw <= 1024 before narrowing usize to u16"
        )]
        pub fn try_from_usize(raw: usize) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= 1024) <==> out is Some,
                out matches Some(cap) ==> cap@ == raw,
        {
            if raw > 1024 {
                return None;
            }
            Self::try_from_u16(raw as u16)
        }
    }

    impl AdmissionCount {
        /// Return the underlying raw `u32` admitted count in `0..=2_147_483_647`.
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                out <= 2_147_483_647,
        {
            *self.as_inner()
        }

        /// Return the underlying admitted count widened to `usize` (`0..=2_147_483_647`).
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                out <= 2_147_483_647,
        {
            self.as_u32() as usize
        }

        /// Validate `raw` (`0..=2_147_483_647`) and construct an [`AdmissionCount`].
        #[inline]
        #[must_use]
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Verus proves raw <= 2_147_483_647 before narrowing usize to u32"
        )]
        pub fn try_from_usize(raw: usize) -> (out: Option<Self>)
            ensures
                (raw <= 2_147_483_647) <==> out is Some,
                out matches Some(count) ==> count@ == raw,
        {
            if raw > 2_147_483_647 {
                return None;
            }
            Self::try_new(raw as u32).ok()
        }
    }

    impl CreatedJobCount {
        /// Return the underlying raw `u32` created-job count in `0..=2_147_483_647`.
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                out <= 2_147_483_647,
        {
            *self.as_inner()
        }

        /// Return the underlying created-job count widened to `usize` (`0..=2_147_483_647`).
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                out <= 2_147_483_647,
        {
            self.as_u32() as usize
        }

        /// Validate `raw` (`0..=2_147_483_647`) and construct a [`CreatedJobCount`].
        #[inline]
        #[must_use]
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Verus proves raw <= 2_147_483_647 before narrowing usize to u32"
        )]
        pub fn try_from_usize(raw: usize) -> (out: Option<Self>)
            ensures
                (raw <= 2_147_483_647) <==> out is Some,
                out matches Some(count) ==> count@ == raw,
        {
            if raw > 2_147_483_647 {
                return None;
            }
            Self::try_new(raw as u32).ok()
        }
    }

    impl AvailableCapacity {
        /// Return the underlying raw `u16` available capacity in `0..=1024`.
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                out <= 1024,
        {
            *self.as_inner()
        }

        /// Return the underlying available capacity widened to `usize` (`0..=1024`).
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                out <= 1024,
        {
            self.as_u16() as usize
        }

        /// Validate `raw` (`0..=1024`) and construct an [`AvailableCapacity`].
        #[inline]
        #[must_use]
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Verus proves raw <= 1024 before narrowing usize to u16"
        )]
        pub fn try_from_usize(raw: usize) -> (out: Option<Self>)
            ensures
                (raw <= 1024) <==> out is Some,
                out matches Some(avail) ==> avail@ == raw,
        {
            if raw > 1024 {
                return None;
            }
            Self::try_new(raw as u16).ok()
        }

        /// Return the admission slots that `admitted` jobs leave free in `capacity`.
        ///
        /// Both arguments are bounded, so every call has an exact answer. No
        /// constructor takes a raw count on trust:
        ///
        /// ```compile_fail,E0599
        /// use symbiote_scheduler::AvailableCapacity;
        ///
        /// let _ = AvailableCapacity::from_proven_u16(1025);
        /// ```
        #[inline]
        #[must_use]
        pub fn remaining(capacity: Capacity, admitted: AdmissionCount) -> (out: Self)
            ensures
                out@ == (if admitted@ >= capacity@ { 0int } else { capacity@ - admitted@ }),
                out@ <= capacity@,
                out@ <= 1024,
        {
            Self::try_from_usize(capacity.as_usize().saturating_sub(admitted.as_usize()))
                .unwrap_or(Self::const_new::<0>())
        }
    }

    impl BlockedCounts {
        /// Specification predicate enforcing `admitted@ > 0 || queued@ > 0`.
        pub open spec fn spec_non_empty(admitted: AdmissionCount, queued: CreatedJobCount) -> bool {
            admitted@ > 0 || queued@ > 0
        }

        /// Executable predicate matching [`Self::spec_non_empty`].
        #[inline]
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::check passes model fields by shared reference"
        )]
        fn check_non_empty(admitted: &AdmissionCount, queued: &CreatedJobCount) -> (out: bool)
            ensures
                out == Self::spec_non_empty(*admitted, *queued),
        {
            admitted.as_usize() > 0 || queued.as_usize() > 0
        }

        /// Construct a [`BlockedCounts`] directly from Verus-proven non-empty counts
        /// (`admitted@ > 0 || queued@ > 0`) without fallback branches.
        #[inline]
        #[must_use]
        #[expect(
            clippy::unwrap_used,
            reason = "Verus proves BlockedCounts::spec_non_empty(admitted, queued) so try_new is guaranteed Ok"
        )]
        pub(crate) fn from_proven_non_empty(
            admitted: AdmissionCount,
            queued: CreatedJobCount,
        ) -> (out: Self)
            requires
                Self::spec_non_empty(admitted, queued),
            ensures
                out.spec_admitted() == admitted,
                out.spec_queued() == queued,
        {
            Self::try_new(admitted, queued).unwrap()
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/domain.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/domain.rs"]
mod proptests;
