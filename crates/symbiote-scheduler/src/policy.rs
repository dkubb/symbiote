//! Pure unlogged `Ranker` traits and `SchedulerPolicy` admission parameters.

use symbiote_kernel::{CapabilityId, CreatedJobSummary, SessionId};

use crate::domain::Capacity;

/// Pure deterministic priority key extractor for `Created` `Job` summaries.
///
/// Smaller keys rank ahead of larger keys. Ties break strictly by ascending
/// `(causal_depth, job_id)`.
pub trait Ranker {
    /// Total-ordered priority key produced for each `Created` `Job`.
    type Key: Ord;

    /// Compute the deterministic priority key for `job`.
    fn rank(&self, job: &CreatedJobSummary) -> Self::Key;
}

/// Default [`Ranker`] that assigns a uniform key so `(causal_depth, job_id)`
/// determines the complete submission order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct CausalFifoRanker;

impl Ranker for CausalFifoRanker {
    type Key = ();

    #[inline]
    fn rank(&self, _job: &CreatedJobSummary) -> Self::Key {}
}

/// Built-in [`Ranker`] that orders `Created` `Job`s by ascending `CapabilityId`.
///
/// Equal `CapabilityId` values break ties by `(causal_depth, job_id)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct CapabilityPriorityRanker;

impl Ranker for CapabilityPriorityRanker {
    type Key = CapabilityId;

    #[inline]
    fn rank(&self, job: &CreatedJobSummary) -> Self::Key {
        job.capability
    }
}

/// Built-in [`Ranker`] that orders `Created` `Job`s by ascending `SessionId`.
///
/// Equal `SessionId` values break ties strictly by `(causal_depth, job_id)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct SessionPriorityRanker;

impl Ranker for SessionPriorityRanker {
    type Key = SessionId;

    #[inline]
    fn rank(&self, job: &CreatedJobSummary) -> Self::Key {
        job.session_id
    }
}

/// Pure unlogged admission parameter pairing a [`Capacity`] bound with a [`Ranker`].
///
/// `SchedulerPolicy` never enters the `EventLog` and may vary across replays
/// without mutating causal history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SchedulerPolicy<R = CausalFifoRanker> {
    capacity: Capacity,
    ranker: R,
}

impl<R> SchedulerPolicy<R> {
    /// Construct a `SchedulerPolicy` with the given [`Capacity`] and [`Ranker`].
    #[inline]
    #[must_use]
    pub const fn new(capacity: Capacity, ranker: R) -> Self {
        Self { capacity, ranker }
    }

    /// Return the configured maximum admitted `Job` [`Capacity`].
    #[inline]
    #[must_use]
    pub const fn capacity(&self) -> Capacity {
        self.capacity
    }

    /// Borrow the configured [`Ranker`].
    #[inline]
    #[must_use]
    pub const fn ranker(&self) -> &R {
        &self.ranker
    }
}

#[cfg(test)]
#[path = "../tests/unit/policy.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/policy.rs"]
mod proptests;
