//! Typed soft-limit observation port (`SoftLimitObserver`) enforcing the
//! `1x` expected worst-case vs `2x` hard-ceiling observability policy.
//!
//! Every Tier 0 bounded collection defines an expected worst-case (`1x`)
//! threshold alongside its hard ceiling (`2x`). Real runs and Deterministic
//! Simulation Testing observe [`SoftLimitCrossing`] events whenever usage
//! exceeds the expected `1x` worst case before hitting the hard bound.

use std::collections::BTreeMap;
use std::fmt;

use symbiote_context::{
    EXPECTED_MAX_CONTEXT_STORE_ENTRIES, EXPECTED_MAX_CONTEXT_TOTAL_BYTES,
    MAX_CONTEXT_STORE_ENTRIES, MAX_CONTEXT_TOTAL_BYTES,
};
use symbiote_event_log::EventCapacity;
use symbiote_kernel::ExecutionView;
use symbiote_petri::{EXPECTED_MAX_OUTPUT_PLACES, MAX_OUTPUT_PLACES};

use crate::refusal_limit::MAX_STORED_REFUSALS_PER_JOB;

/// Closed classification of bounded Tier 0 resources monitored for `1x`
/// soft-limit crossings ahead of their `2x` hard ceilings.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BoundedResourceKind {
    /// Accepted events stored in an `EventLog` (`1x = 32_768`, `2x = 65_536`).
    #[verin(wire = "accepted_events")]
    AcceptedEvents,
    /// Permanently rejected `EventId`s stored in `RejectedIdSet` (`1x = 32_768`, `2x = 65_536`).
    #[verin(wire = "rejected_events")]
    RejectedEvents,
    /// Total raw payload bytes held by a single `Context` (`1x = 1 MiB`, `2x = 2 MiB`).
    #[verin(wire = "context_total_bytes")]
    ContextTotalBytes,
    /// Distinct `Context` entries interned in a `ContextStore` (`1x = 32_769`, `2x = 65_537`).
    #[verin(wire = "context_store_entries")]
    ContextStoreEntries,
    /// Output `PlaceId`s declared on a single `Transition` (`1x = 32`, `2x = 64`).
    #[verin(wire = "transition_outputs")]
    TransitionOutputs,
    /// Runs of a worker that nobody holds any more and whose stop is not confirmed
    /// (`1x = 1_024`, `2x = 2_048`). One session runs at most 1024 jobs at a time, and each can
    /// leave one such run.
    #[verin(wire = "unconfirmed_runs")]
    UnconfirmedRuns,
    /// Refused worker reports of one `Job` stored by one `Coordinator` (`1x = 16`, `2x = 32`).
    #[verin(wire = "stored_refusals_of_job")]
    StoredRefusalsOfJob,
}

verin::verus! {
    impl BoundedResourceKind {
        /// Specification `1x` expected worst-case threshold for this resource.
        pub open spec fn spec_expected_worst_case(self) -> u32 {
            match self {
                Self::AcceptedEvents | Self::RejectedEvents => 32_768,
                Self::ContextTotalBytes => 1_048_576,
                Self::ContextStoreEntries => 32_769,
                Self::TransitionOutputs => 32,
                Self::UnconfirmedRuns => 1_024,
                Self::StoredRefusalsOfJob => 16,
            }
        }

        /// Specification `2x` hard ceiling for this resource.
        pub open spec fn spec_hard_ceiling(self) -> u32 {
            match self {
                Self::AcceptedEvents | Self::RejectedEvents => 65_536,
                Self::ContextTotalBytes => 2_097_152,
                Self::ContextStoreEntries => 65_537,
                Self::TransitionOutputs => 64,
                Self::UnconfirmedRuns => 2_048,
                Self::StoredRefusalsOfJob => 32,
            }
        }

        /// Return the expected worst-case (`1x`) soft-limit threshold for this resource.
        #[inline]
        #[must_use]
        pub const fn expected_worst_case(self) -> (out: u32)
            ensures
                out == self.spec_expected_worst_case(),
                out > 0,
                out < self.spec_hard_ceiling(),
        {
            match self {
                Self::AcceptedEvents | Self::RejectedEvents => 32_768,
                Self::ContextTotalBytes => 1_048_576,
                Self::ContextStoreEntries => 32_769,
                Self::TransitionOutputs => 32,
                Self::UnconfirmedRuns => 1_024,
                Self::StoredRefusalsOfJob => 16,
            }
        }

        /// Return the hard ceiling (`2x`) capacity bound for this resource.
        #[inline]
        #[must_use]
        pub const fn hard_ceiling(self) -> (out: u32)
            ensures
                out == self.spec_hard_ceiling(),
                out > 0,
        {
            match self {
                Self::AcceptedEvents | Self::RejectedEvents => 65_536,
                Self::ContextTotalBytes => 2_097_152,
                Self::ContextStoreEntries => 65_537,
                Self::TransitionOutputs => 64,
                Self::UnconfirmedRuns => 2_048,
                Self::StoredRefusalsOfJob => 32,
            }
        }
    }

    /// Validated observation emitted when a bounded resource's usage crosses
    /// its expected worst-case (`1x`) soft limit while still within its hard ceiling.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct SoftLimitCrossing {
        resource: BoundedResourceKind,
        observed: u32,
        soft_limit: u32,
        hard_limit: u32,
    }

    impl SoftLimitCrossing {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.soft_limit < self.observed && self.observed <= self.hard_limit
        }

        /// Specification accessor for the observed resource kind.
        pub closed spec fn spec_resource(self) -> BoundedResourceKind {
            self.resource
        }

        /// Specification accessor for the observed usage value.
        pub closed spec fn spec_observed(self) -> u32 {
            self.observed
        }

        /// Specification accessor for the `1x` soft-limit threshold.
        pub closed spec fn spec_soft_limit(self) -> u32 {
            self.soft_limit
        }

        /// Specification accessor for the `2x` hard ceiling.
        pub closed spec fn spec_hard_limit(self) -> u32 {
            self.hard_limit
        }

        /// Check `observed` against `resource`'s default `1x` soft limit and
        /// `2x` hard ceiling, returning `Some(crossing)` when
        /// `expected_worst_case < observed <= hard_ceiling`.
        #[inline]
        #[must_use]
        pub const fn check(resource: BoundedResourceKind, observed: u32) -> (out: Option<Self>)
            ensures
                (resource.spec_expected_worst_case() < observed
                    && observed <= resource.spec_hard_ceiling()) <==> out is Some,
                out matches Some(crossing) ==> (
                    crossing.spec_resource() == resource
                    && crossing.spec_observed() == observed
                    && crossing.spec_soft_limit() == resource.spec_expected_worst_case()
                    && crossing.spec_hard_limit() == resource.spec_hard_ceiling()
                ),
        {
            Self::check_custom(
                resource,
                observed,
                resource.expected_worst_case(),
                resource.hard_ceiling(),
            )
        }

        /// Check `observed` against an explicit `(soft_limit, hard_limit)` pair
        /// (for example, a custom `EventCapacity` configured below `EventCapacity::MAX`).
        #[inline]
        #[must_use]
        pub const fn check_custom(
            resource: BoundedResourceKind,
            observed: u32,
            soft_limit: u32,
            hard_limit: u32,
        ) -> (out: Option<Self>)
            ensures
                (soft_limit < observed && observed <= hard_limit) <==> out is Some,
                out matches Some(crossing) ==> (
                    crossing.spec_resource() == resource
                    && crossing.spec_observed() == observed
                    && crossing.spec_soft_limit() == soft_limit
                    && crossing.spec_hard_limit() == hard_limit
                ),
        {
            if soft_limit < observed && observed <= hard_limit {
                Some(Self { resource, observed, soft_limit, hard_limit })
            } else {
                None
            }
        }

        /// Return the [`BoundedResourceKind`] that crossed its soft limit.
        #[inline]
        #[must_use]
        pub const fn resource(self) -> (out: BoundedResourceKind)
            ensures
                out == self.spec_resource(),
        {
            self.resource
        }

        /// Return the observed usage value (`soft_limit < observed <= hard_limit`).
        #[inline]
        #[must_use]
        pub const fn observed(self) -> (out: u32)
            ensures
                out == self.spec_observed(),
                self.spec_soft_limit() < out && out <= self.spec_hard_limit(),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.observed
        }

        /// Return the expected worst-case (`1x`) soft-limit threshold.
        #[inline]
        #[must_use]
        pub const fn soft_limit(self) -> (out: u32)
            ensures
                out == self.spec_soft_limit(),
                out < self.spec_observed(),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.soft_limit
        }

        /// Return the configured hard ceiling (`2x`) for this observation.
        #[inline]
        #[must_use]
        pub const fn hard_limit(self) -> (out: u32)
            ensures
                out == self.spec_hard_limit(),
                self.spec_observed() <= out,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.hard_limit
        }
    }
}

const _: () = {
    assert!(
        BoundedResourceKind::AcceptedEvents.expected_worst_case()
            == EventCapacity::EXPECTED_WORST_CASE.as_u32()
    );
    assert!(BoundedResourceKind::AcceptedEvents.hard_ceiling() == EventCapacity::MAX.as_u32());
    assert!(
        BoundedResourceKind::RejectedEvents.expected_worst_case()
            == EventCapacity::EXPECTED_WORST_CASE.as_u32()
    );
    assert!(BoundedResourceKind::RejectedEvents.hard_ceiling() == EventCapacity::MAX.as_u32());
    assert!(
        BoundedResourceKind::ContextTotalBytes.expected_worst_case() as usize
            == EXPECTED_MAX_CONTEXT_TOTAL_BYTES
    );
    assert!(
        BoundedResourceKind::ContextTotalBytes.hard_ceiling() as usize == MAX_CONTEXT_TOTAL_BYTES
    );
    assert!(
        BoundedResourceKind::ContextStoreEntries.expected_worst_case() as usize
            == EXPECTED_MAX_CONTEXT_STORE_ENTRIES
    );
    assert!(
        BoundedResourceKind::ContextStoreEntries.hard_ceiling() as usize
            == MAX_CONTEXT_STORE_ENTRIES
    );
    assert!(
        BoundedResourceKind::TransitionOutputs.expected_worst_case() as usize
            == EXPECTED_MAX_OUTPUT_PLACES
    );
    assert!(BoundedResourceKind::TransitionOutputs.hard_ceiling() as usize == MAX_OUTPUT_PLACES);
    assert!(BoundedResourceKind::StoredRefusalsOfJob.hard_ceiling() == MAX_STORED_REFUSALS_PER_JOB);
};

impl fmt::Display for SoftLimitCrossing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "soft limit crossed for {}: observed {} exceeds expected worst case {} (hard ceiling {})",
            self.resource, self.observed, self.soft_limit, self.hard_limit
        )
    }
}

/// Injectable port receiving typed [`SoftLimitCrossing`] telemetry whenever a
/// bounded Tier 0 resource crosses its `1x` expected worst case ahead of its
/// `2x` hard ceiling.
pub trait SoftLimitObserver {
    /// Record or emit one [`SoftLimitCrossing`] event.
    fn observe_soft_limit(&mut self, crossing: SoftLimitCrossing);
}

/// No-op [`SoftLimitObserver`] for callers that do not collect telemetry.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NoopSoftLimitObserver;

impl SoftLimitObserver for NoopSoftLimitObserver {
    #[inline]
    fn observe_soft_limit(&mut self, _crossing: SoftLimitCrossing) {}
}

/// Bounded in-memory [`SoftLimitObserver`] retaining the highest observed
/// [`SoftLimitCrossing`] for each [`BoundedResourceKind`] (at most 6 entries).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RecordingSoftLimitObserver {
    crossings: BTreeMap<BoundedResourceKind, SoftLimitCrossing>,
}

impl RecordingSoftLimitObserver {
    /// Construct an empty [`RecordingSoftLimitObserver`].
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { crossings: BTreeMap::new() }
    }

    /// Return `true` when no soft-limit crossings have been recorded.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.crossings.is_empty()
    }

    /// Return the number of distinct [`BoundedResourceKind`]s that crossed
    /// their soft limit (`0..=6`).
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.crossings.len()
    }

    /// Look up the highest recorded crossing for `resource`, if any.
    #[inline]
    #[must_use]
    pub fn get(&self, resource: BoundedResourceKind) -> Option<SoftLimitCrossing> {
        self.crossings.get(&resource).copied()
    }

    /// Return all recorded crossings in deterministic [`BoundedResourceKind`] order.
    #[must_use]
    pub fn crossings(&self) -> Vec<SoftLimitCrossing> {
        self.crossings.values().copied().collect()
    }
}

impl SoftLimitObserver for RecordingSoftLimitObserver {
    fn observe_soft_limit(&mut self, crossing: SoftLimitCrossing) {
        let should_replace = self
            .crossings
            .get(&crossing.resource())
            .is_none_or(|prev| crossing.observed() > prev.observed());
        if should_replace {
            let _ = self.crossings.insert(crossing.resource(), crossing);
        }
    }
}

/// Check `usage` against `resource`'s default `1x`/`2x` thresholds and
/// notify `observer` when a crossing occurs.
pub fn observe_resource_soft_limit(
    observer: &mut dyn SoftLimitObserver,
    resource: BoundedResourceKind,
    usage: usize,
) {
    if let Some(crossing) =
        u32::try_from(usage).ok().and_then(|raw| SoftLimitCrossing::check(resource, raw))
    {
        observer.observe_soft_limit(crossing);
    }
}

/// Check `usage` against an explicit `hard_limit` (using `hard_limit / 2` as
/// the `1x` soft limit when `hard_limit >= 2`) and notify `observer` when a
/// crossing occurs.
pub fn observe_custom_soft_limit(
    observer: &mut dyn SoftLimitObserver,
    resource: BoundedResourceKind,
    usage: usize,
    hard_limit: u32,
) {
    let soft_limit = hard_limit / 2;
    if soft_limit > 0
        && let Some(crossing) = u32::try_from(usage)
            .ok()
            .and_then(|raw| SoftLimitCrossing::check_custom(resource, raw, soft_limit, hard_limit))
    {
        observer.observe_soft_limit(crossing);
    }
}

fn max_transition_outputs_in_view(view: ExecutionView<'_>) -> usize {
    let mut max_outputs = 0usize;
    for rollup in view.scope_rollup() {
        let workflows = view
            .scope_workflow(rollup.scope_id)
            .into_iter()
            .chain(view.scope_continuations(rollup.scope_id).into_iter().map(|(_, wf)| wf));
        for wf in workflows {
            for tr in wf.net().transitions() {
                max_outputs = max_outputs.max(tr.output_places().len());
            }
        }
    }
    max_outputs
}

/// Inspect a live or completed [`ExecutionView`] and `ContextStore` metrics,
/// emitting [`SoftLimitCrossing`] observations to `observer` for every bounded
/// Tier 0 resource that exceeded its `1x` expected worst case.
pub fn observe_execution_soft_limits(
    observer: &mut dyn SoftLimitObserver,
    view: ExecutionView<'_>,
    context_store_entries: usize,
    max_context_payload_bytes: usize,
) {
    let log = view.event_log();
    observe_custom_soft_limit(
        observer,
        BoundedResourceKind::AcceptedEvents,
        log.len(),
        log.max_events().as_u32(),
    );
    observe_custom_soft_limit(
        observer,
        BoundedResourceKind::RejectedEvents,
        log.rejected_set().len(),
        log.max_rejected().as_u32(),
    );
    observe_resource_soft_limit(
        observer,
        BoundedResourceKind::ContextStoreEntries,
        context_store_entries,
    );
    observe_resource_soft_limit(
        observer,
        BoundedResourceKind::ContextTotalBytes,
        max_context_payload_bytes,
    );
    observe_resource_soft_limit(
        observer,
        BoundedResourceKind::TransitionOutputs,
        max_transition_outputs_in_view(view),
    );
}

#[cfg(test)]
#[path = "../tests/unit/soft_limit.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/soft_limit.rs"]
mod proptests;
