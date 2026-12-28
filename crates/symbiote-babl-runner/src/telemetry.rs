//! Operational `run-plan` and session telemetry emitter recording `ClaimStatus::Observed`
//! `symbiote-babl` `SignalEvent`s through an injectable [`SignalLogStore`].
//!
//! Records four operational signal classes under `SignalSource::RunPlanTelemetry`:
//! - execution latency excursions beyond [`LatencyBudgetMs`],
//! - token and cost excursions beyond [`TokenBudgetLimit`] / [`CostBudgetMicros`],
//! - provider gateway and ACL parse rejections, and
//! - retry and `InDoubt` episodes,
//!
//! alongside `1x` soft-limit crossings emitted through [`EventLogSoftLimitObserver`] under
//! `SignalSource::SoftLimit`. Raw telemetry is structurally confined to
//! `ClaimStatus::Observed` and can never mutate specifications or policy automatically.

use core::fmt;
use core::num::{NonZeroU16, NonZeroU32};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{int, old, use_type_invariant};

use symbiote_adapter_cli::{CliFailureClass, CliFailureDiagnostic, WorkerProgressTelemetry};
use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, FormatVersion as BablFormatVersion, GitOid,
    LinkedTags, ObservationPayload, PreventionLayer, SignalBody, SignalEvent, SignalEventParams,
    SignalLog, SignalSource, SignalSummary, WorkStratum,
};
use symbiote_kernel::{Fact, FailureKind, JobId};
use symbiote_runtime::{
    BablSignalLogError, ClockPort, EventLogSoftLimitObserver, InMemorySignalLogStore,
    MonotonicInstant, RUN_PLAN_TELEMETRY_PRODUCER_ID, SignalLogStore, SoftLimitCrossing,
    SoftLimitObserver as _, build_signal_subgraph,
};
#[cfg(verus_keep_ghost)]
use vstd::prelude::nat;

/// Default execution latency threshold in milliseconds before emitting a latency excursion (`60_000` ms).
pub const DEFAULT_MAX_LATENCY_MS: u32 = 60_000;

/// Default per-job total token threshold before emitting a token/cost excursion (`200_000`).
pub const DEFAULT_MAX_TOTAL_TOKENS: u32 = 200_000;

/// Default per-job cost threshold in micro-USD before emitting a token/cost excursion (`1_000_000` = $1.00).
pub const DEFAULT_MAX_COST_MICROS: u32 = 1_000_000;

const MAX_SIGNAL_SUMMARY_BYTES: usize = 512;

/// Bounded positive per-job latency threshold in milliseconds (`1..=86_400_000`).
///
/// Backed by [`NonZeroU32`] so `0` is unrepresentable in layout.
#[verin::domain(1..=86_400_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LatencyBudgetMs(NonZeroU32);

const _: () = assert!(
    core::mem::size_of::<Option<LatencyBudgetMs>>() == core::mem::size_of::<LatencyBudgetMs>()
);
const _: () = assert!(core::mem::size_of::<LatencyBudgetMs>() == core::mem::size_of::<u32>());

/// Bounded positive per-job total token threshold (`1..=100_000_000`).
///
/// Backed by [`NonZeroU32`] so `0` is unrepresentable in layout.
#[verin::domain(1..=100_000_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TokenBudgetLimit(NonZeroU32);

const _: () = assert!(
    core::mem::size_of::<Option<TokenBudgetLimit>>() == core::mem::size_of::<TokenBudgetLimit>()
);
const _: () = assert!(core::mem::size_of::<TokenBudgetLimit>() == core::mem::size_of::<u32>());

/// Bounded positive per-job cost threshold in micro-USD (`1..=1_000_000_000`).
///
/// Backed by [`NonZeroU32`] so `0` is unrepresentable in layout.
#[verin::domain(1..=1_000_000_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CostBudgetMicros(NonZeroU32);

const _: () = assert!(
    core::mem::size_of::<Option<CostBudgetMicros>>() == core::mem::size_of::<CostBudgetMicros>()
);
const _: () = assert!(core::mem::size_of::<CostBudgetMicros>() == core::mem::size_of::<u32>());

/// Bounded positive limit on deferred operational signals retained while
/// retrying transient signal log lock contention (`1..=4_096`).
///
/// Backed by [`NonZeroU16`] so `0` is unrepresentable in layout.
#[verin::domain(1..=4_096)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeferredSignalLimit(NonZeroU16);

const _: () = assert!(
    core::mem::size_of::<Option<DeferredSignalLimit>>()
        == core::mem::size_of::<DeferredSignalLimit>()
);
const _: () = assert!(core::mem::size_of::<DeferredSignalLimit>() == core::mem::size_of::<u16>());

impl Default for DeferredSignalLimit {
    fn default() -> Self {
        Self::const_new::<DEFAULT_MAX_DEFERRED_SIGNALS>()
    }
}

/// Bounded positive capacity for active jobs tracked per threshold breach kind (`1..=65_536`).
///
/// Backed by [`NonZeroU32`] so `0` is unrepresentable in layout.
#[verin::domain(1..=65_536)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TrackedBreachCapacity(NonZeroU32);

const _: () = assert!(
    core::mem::size_of::<Option<TrackedBreachCapacity>>()
        == core::mem::size_of::<TrackedBreachCapacity>()
);
const _: () = assert!(core::mem::size_of::<TrackedBreachCapacity>() == core::mem::size_of::<u32>());

/// Closed two-state classification of a lazy [`SignalLogStore`] open failure.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SignalLogOpenFailureKind {
    /// Transient exclusive-lock contention; keep the opener and retry on later signals.
    #[verin(wire = "retryable")]
    Retryable,
    /// Damaged log, causal violation, poisoned store, or unrecoverable I/O error;
    /// drop the opener so later signals do not repeat expensive failing opens.
    #[verin(wire = "permanent")]
    Permanent,
}

/// Closed three-state persistence lifecycle mode of [`RunPlanTelemetryEmitter`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SignalSinkMode {
    /// Waiting to open lazily, or retrying after retryable lock contention.
    #[verin(wire = "lazy_pending")]
    LazyPending,
    /// Durable or direct in-memory store is open and accepting appends.
    #[verin(wire = "active")]
    Active,
    /// Opening failed permanently; opener has been dropped and signals stay unsaved.
    #[verin(wire = "permanently_failed")]
    PermanentlyFailed,
}

/// Classify a [`BablSignalLogError`] from lazy store opening as retryable lock
/// contention or a permanent failure.
#[inline]
#[must_use]
pub const fn classify_open_failure(err: &BablSignalLogError) -> SignalLogOpenFailureKind {
    match err {
        BablSignalLogError::LockHeld => SignalLogOpenFailureKind::Retryable,
        BablSignalLogError::LineTooLong { .. }
        | BablSignalLogError::InvalidLine { .. }
        | BablSignalLogError::CausalAdmission { .. }
        | BablSignalLogError::DepthMismatch { .. }
        | BablSignalLogError::Poisoned
        | BablSignalLogError::Io { .. } => SignalLogOpenFailureKind::Permanent,
    }
}

/// Closed four-variant classification of operational `run-plan` telemetry observations
/// emitted under `SignalSource::RunPlanTelemetry` as `ClaimStatus::Observed`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OperationalSignalKind {
    /// Job execution latency exceeded [`LatencyBudgetMs`].
    #[verin(wire = "latency_excursion")]
    LatencyExcursion,
    /// Job token usage or estimated cost exceeded [`TokenBudgetLimit`] or [`CostBudgetMicros`].
    #[verin(wire = "token_cost_excursion")]
    TokenCostExcursion,
    /// Provider output failed gateway or ACL response parsing.
    #[verin(wire = "provider_parse_rejection")]
    ProviderParseRejection,
    /// Job entered `InDoubt`, recorded retry safety evidence, or executed a retry.
    #[verin(wire = "retry_or_in_doubt")]
    RetryOrInDoubt,
}

/// Closed decision produced for one active per-job threshold check under a
/// bounded deduplication set.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ActiveBreachDecision {
    /// Sample stayed within budget; emit nothing and leave tracking state unchanged.
    #[verin(wire = "within_budget")]
    WithinBudget,
    /// Sample exceeded budget, but this job was already reported for this breach kind.
    #[verin(wire = "already_reported")]
    AlreadyReported,
    /// First breach for this job with room in the bounded tracking set; emit once and record.
    #[verin(wire = "emit_and_track")]
    EmitAndTrack,
    /// First breach for this job while active tracking is at capacity; suppress
    /// fail-closed without evicting active jobs or risking duplicate emissions.
    #[verin(wire = "suppressed_at_capacity")]
    SuppressedAtCapacity,
}

/// Closed decision produced for one job-completion threshold check.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CompletionBreachDecision {
    /// Job had no active breach recorded and stayed within budget at completion.
    #[verin(wire = "within_budget")]
    WithinBudget,
    /// Job was already reported while active; do not emit again and clear its tracking slot.
    #[verin(wire = "already_reported_clear")]
    AlreadyReportedClear,
    /// Job was not reported while active and exceeded budget at completion; emit once
    /// without inserting into active tracking because the job has ended.
    #[verin(wire = "emit_on_completion")]
    EmitOnCompletion,
}

verin::verus! {
    /// Default maximum number of active jobs tracked per threshold breach kind (`2_048`).
    ///
    /// Sized at `2x` the maximum concurrent scheduler job capacity (`1_024`) so normal
    /// runs never saturate active tracking while never-completed telemetry streams stay
    /// bounded in memory without evicting active jobs.
    pub const DEFAULT_MAX_TRACKED_BREACH_JOBS: u32 = 2_048;

    impl LatencyBudgetMs {
        /// Return the underlying latency threshold in milliseconds as `u32` (`1..=86_400_000`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= 86_400_000,
        {
            self.as_inner().get()
        }

        /// Return the underlying latency threshold widened to `u64`.
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 86_400_000,
        {
            self.as_u32() as u64
        }
    }

    impl TokenBudgetLimit {
        /// Return the underlying token threshold as `u32` (`1..=100_000_000`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= 100_000_000,
        {
            self.as_inner().get()
        }

        /// Return the underlying token threshold widened to `u64`.
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 100_000_000,
        {
            self.as_u32() as u64
        }
    }

    impl CostBudgetMicros {
        /// Return the underlying micro-USD cost threshold as `u32` (`1..=1_000_000_000`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= 1_000_000_000,
        {
            self.as_inner().get()
        }

        /// Return the underlying micro-USD cost threshold widened to `u64`.
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 1_000_000_000,
        {
            self.as_u32() as u64
        }
    }

    impl DeferredSignalLimit {
        /// Return the underlying deferred-signal limit as `u16` (`1..=4_096`).
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                1 <= out && out <= 4_096,
        {
            self.as_inner().get()
        }

        /// Return the underlying deferred-signal limit widened to `usize`.
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                1 <= out && out <= 4_096,
        {
            self.as_u16() as usize
        }
    }

    impl TrackedBreachCapacity {
        /// Return the underlying active-job tracking capacity as `u32` (`1..=65_536`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= 65_536,
        {
            self.as_inner().get()
        }

        /// Return the underlying active-job tracking capacity widened to `usize` (`1..=65_536`).
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                1 <= out && out <= 65_536,
        {
            self.as_u32() as usize
        }
    }

    /// Default maximum number of operational signals buffered in memory while a
    /// busy signal log lock is temporarily held (`256`).
    pub const DEFAULT_MAX_DEFERRED_SIGNALS: u16 = 256;

    /// Formal proof that [`DEFAULT_MAX_DEFERRED_SIGNALS`] lies within [`DeferredSignalLimit`] (`1..=4_096`).
    pub(crate) proof fn lemma_default_deferred_limit_in_bounds()
        ensures
            1 <= DEFAULT_MAX_DEFERRED_SIGNALS && DEFAULT_MAX_DEFERRED_SIGNALS <= 4_096,
    {
    }

    /// Verus-verified persistence lifecycle and unsaved-signal accounting state
    /// machine governing [`RunPlanTelemetryEmitter`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct SignalPersistenceAccounting {
        mode: SignalSinkMode,
        deferred_limit: DeferredSignalLimit,
        deferred_count: usize,
        dropped_deferred: u64,
        failed_appends: u64,
        saved_count: u64,
    }

    impl SignalPersistenceAccounting {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            &&& self.deferred_count <= self.deferred_limit@
            &&& (self.mode != SignalSinkMode::LazyPending ==> self.deferred_count == 0)
        }

        /// Spec view of the current lifecycle mode.
        pub closed spec fn spec_mode(self) -> SignalSinkMode {
            self.mode
        }

        /// Spec view of the bounded deferred buffer capacity.
        pub closed spec fn spec_deferred_limit(self) -> int {
            self.deferred_limit@
        }

        /// Spec view of currently buffered deferred signals.
        pub closed spec fn spec_deferred_count(self) -> int {
            self.deferred_count as int
        }

        /// Spec view of signals dropped when the bounded deferred buffer was full.
        pub closed spec fn spec_dropped_deferred(self) -> int {
            self.dropped_deferred as int
        }

        /// Spec view of signals that failed to persist or arrived after permanent open failure.
        pub closed spec fn spec_failed_appends(self) -> int {
            self.failed_appends as int
        }

        /// Spec view of total unsaved signals across deferred, dropped, and failed appends.
        pub open spec fn spec_unsaved_count(self) -> int {
            self.spec_deferred_count() + self.spec_dropped_deferred() + self.spec_failed_appends()
        }

        /// Spec view of whether the emitter should invoke its lazy opener.
        pub open spec fn spec_should_attempt_open(self, has_new_signal: bool) -> bool {
            self.spec_mode() == SignalSinkMode::LazyPending
                && (has_new_signal || self.spec_deferred_count() > 0)
        }

        /// Construct accounting for an already active store.
        #[must_use]
        pub(crate) const fn active(deferred_limit: DeferredSignalLimit) -> (out: Self)
            ensures
                out.spec_mode() == SignalSinkMode::Active,
                out.spec_deferred_limit() == deferred_limit@,
                out.spec_deferred_count() == 0,
                out.spec_unsaved_count() == 0,
        {
            Self {
                mode: SignalSinkMode::Active,
                deferred_limit,
                deferred_count: 0,
                dropped_deferred: 0,
                failed_appends: 0,
                saved_count: 0,
            }
        }

        /// Construct accounting for a lazy pending store waiting to open on demand.
        #[must_use]
        pub(crate) const fn lazy_pending(deferred_limit: DeferredSignalLimit) -> (out: Self)
            ensures
                out.spec_mode() == SignalSinkMode::LazyPending,
                out.spec_deferred_limit() == deferred_limit@,
                out.spec_deferred_count() == 0,
                out.spec_unsaved_count() == 0,
        {
            Self {
                mode: SignalSinkMode::LazyPending,
                deferred_limit,
                deferred_count: 0,
                dropped_deferred: 0,
                failed_appends: 0,
                saved_count: 0,
            }
        }

        /// Return the current [`SignalSinkMode`].
        #[inline]
        #[must_use]
        pub(crate) const fn mode(self) -> (out: SignalSinkMode)
            ensures
                out == self.spec_mode(),
        {
            self.mode
        }

        /// Return the number of currently buffered deferred observations.
        #[inline]
        #[must_use]
        pub(crate) const fn deferred_count(self) -> (out: usize)
            ensures
                out == self.spec_deferred_count(),
                out <= self.spec_deferred_limit(),
        {
            proof {
                use_type_invariant(&self);
            }
            self.deferred_count
        }

        /// Return the total count of signals that have not been durably saved.
        #[inline]
        #[must_use]
        pub(crate) const fn unsaved_count(self) -> (out: u64)
            ensures
                out as int <= self.spec_unsaved_count(),
                self.spec_unsaved_count() <= u64::MAX ==> out as int == self.spec_unsaved_count(),
        {
            (self.deferred_count as u64)
                .saturating_add(self.dropped_deferred)
                .saturating_add(self.failed_appends)
        }

        /// Return `true` iff the emitter should attempt to invoke its lazy opener.
        #[inline]
        #[must_use]
        pub(crate) const fn should_attempt_open(self, has_new_signal: bool) -> (out: bool)
            ensures
                out == self.spec_should_attempt_open(has_new_signal),
                self.spec_mode() == SignalSinkMode::Active ==> !out,
                self.spec_mode() == SignalSinkMode::PermanentlyFailed ==> !out,
                self.spec_mode() == SignalSinkMode::LazyPending
                    && !has_new_signal
                    && self.spec_deferred_count() == 0 ==> !out,
        {
            matches!(self.mode, SignalSinkMode::LazyPending)
                && (has_new_signal || self.deferred_count > 0)
        }

        /// Record a lazy open failure, retaining retry eligibility on
        /// [`SignalLogOpenFailureKind::Retryable`] and transitioning permanently on
        /// [`SignalLogOpenFailureKind::Permanent`].
        pub(crate) fn record_open_failure(&mut self, kind: SignalLogOpenFailureKind)
            ensures
                kind == SignalLogOpenFailureKind::Retryable ==> (
                    final(self).spec_mode() == old(self).spec_mode()
                        && final(self).spec_deferred_count() == old(self).spec_deferred_count()
                        && final(self).spec_unsaved_count() == old(self).spec_unsaved_count()
                ),
                kind == SignalLogOpenFailureKind::Permanent ==> (
                    final(self).spec_mode() == SignalSinkMode::PermanentlyFailed
                        && final(self).spec_deferred_count() == 0
                        && !final(self).spec_should_attempt_open(true)
                        && !final(self).spec_should_attempt_open(false)
                ),
        {
            proof {
                use_type_invariant(&*self);
            }
            if matches!(kind, SignalLogOpenFailureKind::Permanent) {
                self.failed_appends =
                    self.failed_appends.saturating_add(self.deferred_count as u64);
                self.deferred_count = 0;
                self.mode = SignalSinkMode::PermanentlyFailed;
            }
        }

        /// Record that a lazy open succeeded and return the exact number of
        /// previously deferred observations to flush into the active store.
        pub(crate) fn record_open_succeeded(&mut self) -> (flushed_to_attempt: usize)
            ensures
                final(self).spec_mode() == SignalSinkMode::Active,
                final(self).spec_deferred_count() == 0,
                flushed_to_attempt == old(self).spec_deferred_count(),
                !final(self).spec_should_attempt_open(true),
                !final(self).spec_should_attempt_open(false),
        {
            proof {
                use_type_invariant(&*self);
            }
            let pending = self.deferred_count;
            self.deferred_count = 0;
            self.mode = SignalSinkMode::Active;
            pending
        }

        /// Record one observation arriving while in [`SignalSinkMode::LazyPending`],
        /// returning `true` iff it fits within [`DeferredSignalLimit`] and should
        /// be pushed to the bounded deferred queue.
        pub(crate) fn record_lazy_observation(&mut self) -> (buffered: bool)
            requires
                old(self).spec_mode() == SignalSinkMode::LazyPending,
            ensures
                final(self).spec_mode() == SignalSinkMode::LazyPending,
                buffered ==> (
                    old(self).spec_deferred_count() < old(self).spec_deferred_limit()
                        && final(self).spec_deferred_count() == old(self).spec_deferred_count() + 1
                        && final(self).spec_dropped_deferred() == old(self).spec_dropped_deferred()
                ),
                !buffered ==> (
                    old(self).spec_deferred_count() == old(self).spec_deferred_limit()
                        && final(self).spec_deferred_count() == old(self).spec_deferred_count()
                ),
        {
            proof {
                use_type_invariant(&*self);
            }
            if self.deferred_count < self.deferred_limit.as_usize() {
                self.deferred_count += 1;
                true
            } else {
                self.dropped_deferred = self.dropped_deferred.saturating_add(1);
                false
            }
        }

        /// Record the result of appending one signal to the active store.
        pub(crate) fn record_active_append(&mut self, succeeded: bool)
            ensures
                final(self).spec_mode() == old(self).spec_mode(),
                final(self).spec_deferred_count() == old(self).spec_deferred_count(),
                succeeded ==> final(self).spec_failed_appends() == old(self).spec_failed_appends(),
        {
            proof {
                use_type_invariant(&*self);
            }
            if succeeded {
                self.saved_count = self.saved_count.saturating_add(1);
            } else {
                self.failed_appends = self.failed_appends.saturating_add(1);
            }
        }

        /// Record one observation arriving after a permanent open failure.
        pub(crate) fn record_permanent_unsaved(&mut self)
            ensures
                final(self).spec_mode() == old(self).spec_mode(),
                final(self).spec_deferred_count() == old(self).spec_deferred_count(),
        {
            proof {
                use_type_invariant(&*self);
            }
            self.failed_appends = self.failed_appends.saturating_add(1);
        }
    }

    /// Formal proof that a permanently failed sink never retries opening for
    /// either new observations or end-of-run flush.
    pub(crate) proof fn lemma_permanent_failure_stops_all_reopens(
        state: SignalPersistenceAccounting,
        has_new_signal: bool,
    )
        requires
            state.spec_mode() == SignalSinkMode::PermanentlyFailed,
        ensures
            !state.spec_should_attempt_open(has_new_signal),
    {
    }

    /// Formal proof that an idle lazy sink with zero deferred signals never
    /// triggers an open during end-of-run flush.
    pub(crate) proof fn lemma_idle_lazy_flush_never_opens(
        state: SignalPersistenceAccounting,
    )
        requires
            state.spec_mode() == SignalSinkMode::LazyPending,
            state.spec_deferred_count() == 0,
        ensures
            !state.spec_should_attempt_open(false),
    {
    }

    impl ActiveBreachDecision {
        /// Return `true` iff this active check must emit a signal and record the job.
        #[inline]
        #[must_use]
        pub const fn should_emit(self) -> (out: bool)
            ensures
                out == (self == Self::EmitAndTrack),
        {
            matches!(self, Self::EmitAndTrack)
        }
    }

    impl CompletionBreachDecision {
        /// Return `true` iff this completion check must emit a signal.
        #[inline]
        #[must_use]
        pub const fn should_emit(self) -> (out: bool)
            ensures
                out == (self == Self::EmitOnCompletion),
        {
            matches!(self, Self::EmitOnCompletion)
        }
    }

    /// Pure specification of [`decide_active_breach`].
    #[cfg(verus_keep_ghost)]
    pub open spec fn spec_decide_active_breach(
        exceeds_budget: bool,
        already_reported: bool,
        tracked_len: usize,
        capacity: TrackedBreachCapacity,
    ) -> ActiveBreachDecision {
        if !exceeds_budget {
            ActiveBreachDecision::WithinBudget
        } else if already_reported {
            ActiveBreachDecision::AlreadyReported
        } else if tracked_len < capacity@ {
            ActiveBreachDecision::EmitAndTrack
        } else {
            ActiveBreachDecision::SuppressedAtCapacity
        }
    }

    /// Pure specification of [`decide_completion_breach`].
    #[cfg(verus_keep_ghost)]
    pub open spec fn spec_decide_completion_breach(
        exceeds_budget: bool,
        already_reported: bool,
    ) -> CompletionBreachDecision {
        if already_reported {
            CompletionBreachDecision::AlreadyReportedClear
        } else if exceeds_budget {
            CompletionBreachDecision::EmitOnCompletion
        } else {
            CompletionBreachDecision::WithinBudget
        }
    }

    /// Decide whether an active per-job threshold sample emits a new breach signal
    /// while preserving per-job deduplication and bounded tracking cardinality.
    #[inline]
    #[must_use]
    pub const fn decide_active_breach(
        exceeds_budget: bool,
        already_reported: bool,
        tracked_len: usize,
        capacity: TrackedBreachCapacity,
    ) -> (out: ActiveBreachDecision)
        ensures
            out == spec_decide_active_breach(
                exceeds_budget,
                already_reported,
                tracked_len,
                capacity,
            ),
            !exceeds_budget <==> out == ActiveBreachDecision::WithinBudget,
            (exceeds_budget && already_reported)
                <==> out == ActiveBreachDecision::AlreadyReported,
            (exceeds_budget && !already_reported && tracked_len < capacity@)
                <==> out == ActiveBreachDecision::EmitAndTrack,
            (exceeds_budget && !already_reported && tracked_len >= capacity@)
                <==> out == ActiveBreachDecision::SuppressedAtCapacity,
    {
        if !exceeds_budget {
            ActiveBreachDecision::WithinBudget
        } else if already_reported {
            ActiveBreachDecision::AlreadyReported
        } else if tracked_len < capacity.as_usize() {
            ActiveBreachDecision::EmitAndTrack
        } else {
            ActiveBreachDecision::SuppressedAtCapacity
        }
    }

    /// Decide whether a job-completion threshold check emits a new breach signal
    /// and whether a previously tracked active entry must be cleared.
    #[inline]
    #[must_use]
    pub const fn decide_completion_breach(
        exceeds_budget: bool,
        already_reported: bool,
    ) -> (out: CompletionBreachDecision)
        ensures
            out == spec_decide_completion_breach(exceeds_budget, already_reported),
            already_reported <==> out == CompletionBreachDecision::AlreadyReportedClear,
            (!already_reported && exceeds_budget)
                <==> out == CompletionBreachDecision::EmitOnCompletion,
            (!already_reported && !exceeds_budget)
                <==> out == CompletionBreachDecision::WithinBudget,
    {
        if already_reported {
            CompletionBreachDecision::AlreadyReportedClear
        } else if exceeds_budget {
            CompletionBreachDecision::EmitOnCompletion
        } else {
            CompletionBreachDecision::WithinBudget
        }
    }

    /// Specification next tracked-set cardinality after an active breach decision.
    #[cfg(verus_keep_ghost)]
    pub(crate) open spec fn spec_next_tracked_len_active(
        tracked_len: nat,
        decision: ActiveBreachDecision,
    ) -> nat {
        match decision {
            ActiveBreachDecision::EmitAndTrack => tracked_len + 1,
            ActiveBreachDecision::WithinBudget
            | ActiveBreachDecision::AlreadyReported
            | ActiveBreachDecision::SuppressedAtCapacity => tracked_len,
        }
    }

    /// Specification next tracked-set cardinality after a completion breach decision.
    #[cfg(verus_keep_ghost)]
    pub(crate) open spec fn spec_next_tracked_len_completion(
        tracked_len: nat,
        decision: CompletionBreachDecision,
    ) -> nat {
        match decision {
            CompletionBreachDecision::AlreadyReportedClear => (tracked_len - 1) as nat,
            CompletionBreachDecision::WithinBudget
            | CompletionBreachDecision::EmitOnCompletion => tracked_len,
        }
    }

    /// Specification total emissions for one job lifecycle given an active-phase
    /// emission flag (`0` or `1`) and a final completion decision.
    #[cfg(verus_keep_ghost)]
    pub(crate) open spec fn spec_job_lifecycle_emissions(
        already_reported_active: bool,
        completion: CompletionBreachDecision,
    ) -> nat {
        (if already_reported_active { 1nat } else { 0nat })
            + (if completion == CompletionBreachDecision::EmitOnCompletion { 1nat } else { 0nat })
    }

    /// Proof: an active breach step preserves `next_len <= capacity` without evicting active jobs.
    #[cfg(verus_keep_ghost)]
    pub(crate) proof fn lemma_active_breach_preserves_bound(
        exceeds_budget: bool,
        already_reported: bool,
        tracked_len: usize,
        capacity: TrackedBreachCapacity,
    )
        requires
            tracked_len <= capacity@,
        ensures
            spec_next_tracked_len_active(
                tracked_len as nat,
                spec_decide_active_breach(exceeds_budget, already_reported, tracked_len, capacity),
            ) <= capacity@,
    {
    }

    /// Proof: across any active-poll sequence followed by completion for one job,
    /// total breach emissions for that `(job, kind)` are at most `1`, and a job reported
    /// while active emits `0` additional signals at completion while freeing its slot.
    #[cfg(verus_keep_ghost)]
    pub(crate) proof fn lemma_job_lifecycle_emits_at_most_once(
        already_reported_active: bool,
        exceeds_at_completion: bool,
        tracked_len: nat,
    )
        requires
            already_reported_active ==> tracked_len >= 1,
        ensures
            ({
                let comp = spec_decide_completion_breach(
                    exceeds_at_completion,
                    already_reported_active,
                );
                spec_job_lifecycle_emissions(already_reported_active, comp) <= 1
                    && (already_reported_active ==> (
                        comp == CompletionBreachDecision::AlreadyReportedClear
                            && spec_next_tracked_len_completion(tracked_len, comp) == tracked_len - 1
                    ))
                    && (!already_reported_active ==> (
                        spec_next_tracked_len_completion(tracked_len, comp) == tracked_len
                    ))
            }),
    {
    }

    /// Proof: repeated active breach polls for an already-reported job emit `0` signals
    /// and leave tracking cardinality unchanged.
    #[cfg(verus_keep_ghost)]
    pub(crate) proof fn lemma_repeated_active_breach_is_idempotent(
        exceeds_budget: bool,
        tracked_len: usize,
        capacity: TrackedBreachCapacity,
    )
        ensures
            ({
                let dec = spec_decide_active_breach(exceeds_budget, true, tracked_len, capacity);
                dec != ActiveBreachDecision::EmitAndTrack
                    && spec_next_tracked_len_active(tracked_len as nat, dec) == tracked_len as nat
            }),
    {
    }

    /// Proof: [`DEFAULT_MAX_TRACKED_BREACH_JOBS`] fits strictly within [`TrackedBreachCapacity`] bounds.
    #[cfg(verus_keep_ghost)]
    pub(crate) proof fn lemma_default_tracked_breach_capacity_in_bounds()
        ensures
            1 <= DEFAULT_MAX_TRACKED_BREACH_JOBS && DEFAULT_MAX_TRACKED_BREACH_JOBS <= 65_536,
    {
    }
}

/// Operational latency, token, and cost thresholds monitored by [`RunPlanTelemetryEmitter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TelemetryBudget {
    /// Maximum tolerated per-job latency before emitting [`OperationalSignalKind::LatencyExcursion`].
    pub max_latency_ms: LatencyBudgetMs,
    /// Maximum tolerated per-job total tokens before emitting [`OperationalSignalKind::TokenCostExcursion`].
    pub max_total_tokens: TokenBudgetLimit,
    /// Maximum tolerated per-job cost in micro-USD before emitting [`OperationalSignalKind::TokenCostExcursion`].
    pub max_cost_micros: CostBudgetMicros,
}

impl Default for TelemetryBudget {
    fn default() -> Self {
        Self {
            max_latency_ms: LatencyBudgetMs::const_new::<DEFAULT_MAX_LATENCY_MS>(),
            max_total_tokens: TokenBudgetLimit::const_new::<DEFAULT_MAX_TOTAL_TOKENS>(),
            max_cost_micros: CostBudgetMicros::const_new::<DEFAULT_MAX_COST_MICROS>(),
        }
    }
}

/// Pure worker-job telemetry sample evaluated against [`TelemetryBudget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JobTelemetrySample {
    /// Job identifier whose execution metrics were sampled.
    pub job_id: JobId,
    /// Elapsed wall or virtual execution time in milliseconds.
    pub elapsed_ms: u64,
    /// Total tokens consumed by the job, if reported.
    pub total_tokens: u64,
    /// Estimated cost in micro-USD consumed by the job, if reported.
    pub cost_micros: u64,
}

/// Return `true` iff `class` represents a provider output or ACL parse rejection.
#[inline]
#[must_use]
pub const fn is_provider_parse_rejection(class: CliFailureClass) -> bool {
    matches!(
        class,
        CliFailureClass::EmptyOutput
            | CliFailureClass::MalformedOutput
            | CliFailureClass::MissingAssistantText
            | CliFailureClass::ValidationRejected
    )
}

/// Return the owning workspace crates and declared Gherkin requirement tags for `kind`.
#[must_use]
pub const fn operational_signal_subgraph_spec(
    kind: OperationalSignalKind,
) -> (&'static [&'static str], &'static [&'static str]) {
    match kind {
        OperationalSignalKind::LatencyExcursion => {
            (&["symbiote", "symbiote-adapter-cli", "symbiote-runtime"], &["@BABL-10", "@APP-05"])
        }
        OperationalSignalKind::TokenCostExcursion => {
            (&["symbiote", "symbiote-adapter-llm", "symbiote-atlas"], &["@BABL-10", "@ALLM-01"])
        }
        OperationalSignalKind::ProviderParseRejection => (
            &[
                "symbiote",
                "symbiote-provider-contract",
                "symbiote-adapter-cli",
                "symbiote-adapter-llm",
            ],
            &["@BABL-10", "@PC-01"],
        ),
        OperationalSignalKind::RetryOrInDoubt => (
            &["symbiote", "symbiote-kernel", "symbiote-runtime"],
            &["@BABL-10", "@KERNEL-01", "@RT-01"],
        ),
    }
}

/// Return the validated owning [`AffectedCrates`] and [`LinkedTags`] subgraph for `kind`.
#[must_use]
pub fn operational_signal_subgraph(kind: OperationalSignalKind) -> (AffectedCrates, LinkedTags) {
    let (crates, tags) = operational_signal_subgraph_spec(kind);
    build_signal_subgraph(crates, tags)
}

/// Return the [`WorkStratum`] governed by `kind`.
#[inline]
#[must_use]
pub const fn operational_signal_stratum(kind: OperationalSignalKind) -> WorkStratum {
    match kind {
        OperationalSignalKind::LatencyExcursion | OperationalSignalKind::TokenCostExcursion => {
            WorkStratum::L1
        }
        OperationalSignalKind::ProviderParseRejection | OperationalSignalKind::RetryOrInDoubt => {
            WorkStratum::L2
        }
    }
}

/// Return the suggested [`PreventionLayer`] associated with `kind`.
#[inline]
#[must_use]
pub const fn operational_signal_target_layer(kind: OperationalSignalKind) -> PreventionLayer {
    match kind {
        OperationalSignalKind::ProviderParseRejection => PreventionLayer::BoundaryProof,
        OperationalSignalKind::LatencyExcursion
        | OperationalSignalKind::TokenCostExcursion
        | OperationalSignalKind::RetryOrInDoubt => PreventionLayer::Evaluation,
    }
}

/// Normalize arbitrary operational diagnostic text into a bounded single-line printable
/// [`SignalSummary`] (`1..=512` bytes).
#[must_use]
pub fn sanitize_signal_summary(raw: &str, fallback: &str) -> Option<SignalSummary> {
    let mut cleaned = String::new();
    for ch in raw.chars() {
        let mapped = if ch.is_control() { ' ' } else { ch };
        if cleaned.len() + mapped.len_utf8() > MAX_SIGNAL_SUMMARY_BYTES {
            break;
        }
        cleaned.push(mapped);
    }
    let trimmed = cleaned.trim();
    let candidate = if trimmed.is_empty() { fallback } else { trimmed };
    SignalSummary::try_new(candidate.to_owned()).ok()
}

/// Construct a validated `ClaimStatus::Observed`, `SignalSource::RunPlanTelemetry`
/// [`SignalEvent`] bound to the owning crate and requirement-tag subgraph for `kind`.
#[must_use]
pub fn build_operational_signal_event(
    kind: OperationalSignalKind,
    summary_text: &str,
    commit_oid: GitOid,
    causal_parents: CausalParents,
) -> Option<SignalEvent> {
    let (affected_crates, linked_tags) = operational_signal_subgraph(kind);
    sanitize_signal_summary(summary_text, kind.as_str()).and_then(|summary| {
        SignalEvent::try_new(SignalEventParams {
            format_version: BablFormatVersion::V1,
            source: SignalSource::RunPlanTelemetry,
            stratum: operational_signal_stratum(kind),
            status: ClaimStatus::Observed,
            commit_oid,
            affected_crates,
            linked_tags,
            causal_parents,
            body: SignalBody::Observation(ObservationPayload {
                summary,
                target_layer: Some(operational_signal_target_layer(kind)),
                witness: None,
            }),
        })
        .ok()
    })
}

/// Deferred reusable [`SignalLogStore`] factory injected by a composition root
/// for lazy durable opening and bounded retries after transient lock contention.
pub type LazySignalStoreOpener =
    Box<dyn FnMut() -> Result<Box<dyn SignalLogStore>, BablSignalLogError>>;

struct DeferredOperationalSignal {
    kind: OperationalSignalKind,
    summary: String,
}

enum TelemetrySignalSink {
    Active(Box<dyn SignalLogStore>),
    LazyPending {
        opener: LazySignalStoreOpener,
        deferred: Vec<DeferredOperationalSignal>,
        fallback: InMemorySignalLogStore,
    },
    PermanentlyFailed {
        fallback: InMemorySignalLogStore,
    },
}

impl fmt::Debug for TelemetrySignalSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Active(store) => f.debug_tuple("Active").field(store).finish(),
            Self::LazyPending { deferred, fallback, .. } => f
                .debug_struct("LazyPending")
                .field("deferred_len", &deferred.len())
                .field("fallback", fallback)
                .finish_non_exhaustive(),
            Self::PermanentlyFailed { fallback } => {
                f.debug_struct("PermanentlyFailed").field("fallback", fallback).finish()
            }
        }
    }
}

fn append_operational_to_store(
    store: &mut dyn SignalLogStore,
    producer: u16,
    commit_oid: &GitOid,
    kind: OperationalSignalKind,
    summary: &str,
) -> Result<(), BablSignalLogError> {
    let parents = CausalParents::try_new(store.last_event_for(producer).into_iter().collect())
        .unwrap_or_default();
    build_operational_signal_event(kind, summary, commit_oid.clone(), parents)
        .into_iter()
        .try_for_each(|event| store.append_next(producer, event).map(|_| ()))
}

fn record_store_append(
    store: &mut dyn SignalLogStore,
    producer: u16,
    commit_oid: &GitOid,
    accounting: &mut SignalPersistenceAccounting,
    last_persist_error: &mut Option<BablSignalLogError>,
    kind: OperationalSignalKind,
    summary: &str,
) {
    match append_operational_to_store(store, producer, commit_oid, kind, summary) {
        Ok(()) => accounting.record_active_append(true),
        Err(err) => {
            *last_persist_error = Some(err);
            accounting.record_active_append(false);
        }
    }
}

/// Operational telemetry emitter recording `run-plan` latency excursions, token/cost
/// excursions, provider parse rejections, and retry/`InDoubt` episodes as
/// `ClaimStatus::Observed` `SignalSource::RunPlanTelemetry` `SignalEvent`s through
/// an injectable [`SignalLogStore`].
#[derive(Debug)]
pub struct RunPlanTelemetryEmitter {
    commit_oid: GitOid,
    budget: TelemetryBudget,
    tracked_breach_capacity: TrackedBreachCapacity,
    producer: u16,
    job_started_at: BTreeMap<JobId, MonotonicInstant>,
    reported_latency_jobs: BTreeSet<JobId>,
    reported_token_cost_jobs: BTreeSet<JobId>,
    sink: TelemetrySignalSink,
    accounting: SignalPersistenceAccounting,
    last_persist_error: Option<BablSignalLogError>,
}

impl RunPlanTelemetryEmitter {
    /// Construct an in-memory [`RunPlanTelemetryEmitter`] with explicit `commit_oid` and `budget`.
    #[must_use]
    pub fn in_memory(commit_oid: GitOid, budget: TelemetryBudget) -> Self {
        Self::from_store(Box::new(InMemorySignalLogStore::new()), commit_oid, budget)
    }

    /// Construct a [`RunPlanTelemetryEmitter`] backed by an injected [`SignalLogStore`].
    #[must_use]
    pub fn from_store(
        store: Box<dyn SignalLogStore>,
        commit_oid: GitOid,
        budget: TelemetryBudget,
    ) -> Self {
        Self {
            commit_oid,
            budget,
            tracked_breach_capacity: TrackedBreachCapacity::const_new::<
                DEFAULT_MAX_TRACKED_BREACH_JOBS,
            >(),
            producer: RUN_PLAN_TELEMETRY_PRODUCER_ID,
            job_started_at: BTreeMap::new(),
            reported_latency_jobs: BTreeSet::new(),
            reported_token_cost_jobs: BTreeSet::new(),
            sink: TelemetrySignalSink::Active(store),
            accounting: SignalPersistenceAccounting::active(DeferredSignalLimit::default()),
            last_persist_error: None,
        }
    }

    /// Construct a [`RunPlanTelemetryEmitter`] that invokes `opener` lazily on the
    /// first emitted observation, retrying transient lock contention with the
    /// default [`DeferredSignalLimit`] and dropping the opener on permanent failures.
    #[must_use]
    pub fn lazy_with_opener(
        opener: LazySignalStoreOpener,
        commit_oid: GitOid,
        budget: TelemetryBudget,
    ) -> Self {
        Self::lazy_with_opener_and_limit(opener, commit_oid, budget, DeferredSignalLimit::default())
    }

    /// Construct a [`RunPlanTelemetryEmitter`] that invokes `opener` lazily with
    /// an explicit bounded [`DeferredSignalLimit`].
    #[must_use]
    pub fn lazy_with_opener_and_limit(
        opener: LazySignalStoreOpener,
        commit_oid: GitOid,
        budget: TelemetryBudget,
        deferred_limit: DeferredSignalLimit,
    ) -> Self {
        Self {
            commit_oid,
            budget,
            tracked_breach_capacity: TrackedBreachCapacity::const_new::<
                DEFAULT_MAX_TRACKED_BREACH_JOBS,
            >(),
            producer: RUN_PLAN_TELEMETRY_PRODUCER_ID,
            job_started_at: BTreeMap::new(),
            reported_latency_jobs: BTreeSet::new(),
            reported_token_cost_jobs: BTreeSet::new(),
            sink: TelemetrySignalSink::LazyPending {
                opener,
                deferred: Vec::new(),
                fallback: InMemorySignalLogStore::new(),
            },
            accounting: SignalPersistenceAccounting::lazy_pending(deferred_limit),
            last_persist_error: None,
        }
    }

    /// Override the per-breach active-job tracking capacity on this emitter.
    #[must_use]
    pub const fn with_tracked_breach_capacity(mut self, capacity: TrackedBreachCapacity) -> Self {
        self.tracked_breach_capacity = capacity;
        self
    }

    /// Return the configured [`TelemetryBudget`].
    #[must_use]
    pub const fn budget(&self) -> TelemetryBudget {
        self.budget
    }

    /// Return the current persistence lifecycle [`SignalSinkMode`].
    #[must_use]
    pub const fn sink_mode(&self) -> SignalSinkMode {
        self.accounting.mode()
    }

    /// Return the number of observations currently buffered in the bounded
    /// deferred queue waiting for a busy signal log lock to clear.
    #[must_use]
    pub const fn deferred_signal_count(&self) -> usize {
        self.accounting.deferred_count()
    }

    /// Return the total count of emitted observations that have not been saved
    /// to the durable signal log.
    #[must_use]
    pub const fn unsaved_signal_count(&self) -> u64 {
        self.accounting.unsaved_count()
    }

    /// Return the configured [`TrackedBreachCapacity`] per threshold breach kind.
    #[must_use]
    pub const fn tracked_breach_capacity(&self) -> TrackedBreachCapacity {
        self.tracked_breach_capacity
    }

    /// Return the number of active jobs currently tracked as reported for latency excursions.
    #[must_use]
    pub fn tracked_latency_breach_count(&self) -> usize {
        self.reported_latency_jobs.len()
    }

    /// Return the number of active jobs currently tracked as reported for token/cost excursions.
    #[must_use]
    pub fn tracked_token_cost_breach_count(&self) -> usize {
        self.reported_token_cost_jobs.len()
    }

    /// Borrow the underlying causal [`SignalLog`].
    #[must_use]
    pub fn signal_log(&self) -> &SignalLog {
        match &self.sink {
            TelemetrySignalSink::Active(store) => store.signal_log(),
            TelemetrySignalSink::LazyPending { fallback, .. }
            | TelemetrySignalSink::PermanentlyFailed { fallback } => fallback.signal_log(),
        }
    }

    /// Return the most recent persistence error captured while opening or appending, if any.
    #[must_use]
    pub const fn last_persist_error(&self) -> Option<&BablSignalLogError> {
        self.last_persist_error.as_ref()
    }

    /// Attempt one final open and FIFO flush of buffered deferred signals when
    /// the emitter is still retrying after transient lock contention.
    ///
    /// Never invokes the opener when zero signals were emitted or after a
    /// permanent open failure.
    pub fn flush_deferred(&mut self) {
        self.ensure_lazy_opened(false);
    }

    /// Write at most one human-readable warning to `sink` when any emitted
    /// signals remain unsaved.
    pub fn write_unsaved_warning(&self, sink: &mut dyn Write) {
        let unsaved = self.accounting.unsaved_count();
        if let Some(reason) = self.last_persist_error.as_ref() {
            write_unsaved_signals_warning(unsaved, reason, sink);
        }
    }

    /// Flush any deferred signals and emit at most one warning to `sink` if
    /// emitted signals remain unsaved before releasing the emitter.
    pub fn finish_and_warn(&mut self, sink: &mut dyn Write) {
        self.flush_deferred();
        self.write_unsaved_warning(sink);
    }

    /// Evaluate a [`JobTelemetrySample`] against configured latency, token, and cost
    /// thresholds and record at most one `ClaimStatus::Observed` signal per active job
    /// and threshold breach kind (latency vs. token/cost).
    pub fn observe_job_telemetry(&mut self, sample: JobTelemetrySample) {
        let max_latency = self.budget.max_latency_ms.as_u64();
        let latency_decision = decide_active_breach(
            sample.elapsed_ms > max_latency,
            self.reported_latency_jobs.contains(&sample.job_id),
            self.reported_latency_jobs.len(),
            self.tracked_breach_capacity,
        );
        if latency_decision.should_emit() {
            let _ = self.reported_latency_jobs.insert(sample.job_id);
            let summary = format!(
                "run-plan latency excursion on job {}: elapsed {} ms exceeds budget {} ms",
                sample.job_id.as_u64(),
                sample.elapsed_ms,
                max_latency
            );
            self.emit_operational(OperationalSignalKind::LatencyExcursion, &summary);
        }

        let max_tokens = self.budget.max_total_tokens.as_u64();
        let max_cost = self.budget.max_cost_micros.as_u64();
        let token_cost_decision = decide_active_breach(
            sample.total_tokens > max_tokens || sample.cost_micros > max_cost,
            self.reported_token_cost_jobs.contains(&sample.job_id),
            self.reported_token_cost_jobs.len(),
            self.tracked_breach_capacity,
        );
        if token_cost_decision.should_emit() {
            let _ = self.reported_token_cost_jobs.insert(sample.job_id);
            let summary = format!(
                "run-plan token/cost excursion on job {}: total_tokens {} (budget {max_tokens}), cost_micros {} (budget {max_cost})",
                sample.job_id.as_u64(),
                sample.total_tokens,
                sample.cost_micros,
            );
            self.emit_operational(OperationalSignalKind::TokenCostExcursion, &summary);
        }
    }

    /// Inspect an admitted [`Fact`] using `clock` for deterministic latency measurement
    /// and emit any operational telemetry observations.
    pub fn observe_fact_with_clock(
        &mut self,
        clock: &dyn ClockPort,
        fact: &Fact,
        failure_diagnostic: Option<&CliFailureDiagnostic>,
        completed_telemetry: Option<WorkerProgressTelemetry>,
    ) {
        self.observe_fact_at(clock.now(), fact, failure_diagnostic, completed_telemetry);
    }

    /// Inspect an admitted [`Fact`] at explicit monotonic instant `now` and emit any
    /// operational latency, parse-rejection, or retry/`InDoubt` observations.
    pub fn observe_fact_at(
        &mut self,
        now: MonotonicInstant,
        fact: &Fact,
        failure_diagnostic: Option<&CliFailureDiagnostic>,
        completed_telemetry: Option<WorkerProgressTelemetry>,
    ) {
        match fact {
            Fact::JobSubmitted { job, .. } => {
                if self.job_started_at.contains_key(job)
                    || self.job_started_at.len() < self.tracked_breach_capacity.as_usize()
                {
                    let _ = self.job_started_at.insert(*job, now);
                }
            }
            Fact::JobSucceeded { job, .. } | Fact::JobCancelled { job, .. } => {
                self.record_completion_latency(*job, now, completed_telemetry);
            }
            Fact::JobFailed { job, reason, .. } => {
                self.record_completion_latency(*job, now, completed_telemetry);
                if let Some(diag) = failure_diagnostic {
                    if is_provider_parse_rejection(diag.class()) {
                        let summary = format!(
                            "provider parse rejection on job {} ({}): {}",
                            job.as_u64(),
                            diag.class().as_str(),
                            diag.summary()
                        );
                        self.emit_operational(
                            OperationalSignalKind::ProviderParseRejection,
                            &summary,
                        );
                    }
                } else if *reason == FailureKind::ValidationRejected {
                    let summary = format!(
                        "provider parse rejection on job {} (validation_rejected)",
                        job.as_u64()
                    );
                    self.emit_operational(OperationalSignalKind::ProviderParseRejection, &summary);
                }
            }
            Fact::JobInDoubt { job, .. } => {
                let summary =
                    format!("retry/in-doubt episode on job {}: job entered in_doubt", job.as_u64());
                self.emit_operational(OperationalSignalKind::RetryOrInDoubt, &summary);
            }
            Fact::RetryEvidenceRecorded { job, .. } => {
                let summary = format!(
                    "retry/in-doubt episode on job {}: retry safety evidence recorded",
                    job.as_u64()
                );
                self.emit_operational(OperationalSignalKind::RetryOrInDoubt, &summary);
            }
            Fact::JobRetried { superseded, replacement, .. } => {
                self.clear_job_tracking(*superseded);
                let summary = format!(
                    "retry/in-doubt episode: job {} retried as replacement job {}",
                    superseded.as_u64(),
                    replacement.as_u64()
                );
                self.emit_operational(OperationalSignalKind::RetryOrInDoubt, &summary);
            }
            _ => {}
        }
    }

    fn clear_job_tracking(&mut self, job: JobId) {
        let _ = self.job_started_at.remove(&job);
        let _ = self.reported_latency_jobs.remove(&job);
        let _ = self.reported_token_cost_jobs.remove(&job);
    }

    fn record_completion_latency(
        &mut self,
        job: JobId,
        now: MonotonicInstant,
        completed_telemetry: Option<WorkerProgressTelemetry>,
    ) {
        let clock_elapsed = self
            .job_started_at
            .remove(&job)
            .map_or(0, |start| now.saturating_duration_since(start));
        let worker_elapsed = completed_telemetry.map_or(0, |t| t.elapsed_ms);
        let elapsed_ms = worker_elapsed.max(clock_elapsed);
        let max_latency = self.budget.max_latency_ms.as_u64();
        let already_reported = self.reported_latency_jobs.remove(&job);
        let _ = self.reported_token_cost_jobs.remove(&job);
        if decide_completion_breach(elapsed_ms > max_latency, already_reported).should_emit() {
            let summary = format!(
                "run-plan latency excursion on job {}: elapsed {} ms exceeds budget {} ms",
                job.as_u64(),
                elapsed_ms,
                max_latency
            );
            self.emit_operational(OperationalSignalKind::LatencyExcursion, &summary);
        }
    }

    fn ensure_lazy_opened(&mut self, has_new_signal: bool) {
        let should_open = self.accounting.should_attempt_open(has_new_signal);
        let TelemetrySignalSink::LazyPending { opener, deferred, fallback } = &mut self.sink else {
            return;
        };
        if !should_open {
            return;
        }
        match opener() {
            Ok(mut store) => {
                let pending = core::mem::take(deferred);
                let _ = self.accounting.record_open_succeeded();
                for item in pending {
                    record_store_append(
                        store.as_mut(),
                        self.producer,
                        &self.commit_oid,
                        &mut self.accounting,
                        &mut self.last_persist_error,
                        item.kind,
                        &item.summary,
                    );
                }
                self.sink = TelemetrySignalSink::Active(store);
                if self.accounting.unsaved_count() == 0 {
                    self.last_persist_error = None;
                }
            }
            Err(err) => {
                let failure_kind = classify_open_failure(&err);
                self.last_persist_error = Some(err);
                self.accounting.record_open_failure(failure_kind);
                if matches!(failure_kind, SignalLogOpenFailureKind::Permanent) {
                    let preserved_fallback = core::mem::take(fallback);
                    self.sink =
                        TelemetrySignalSink::PermanentlyFailed { fallback: preserved_fallback };
                }
            }
        }
    }

    fn emit_operational(&mut self, kind: OperationalSignalKind, summary: &str) {
        self.ensure_lazy_opened(true);
        match &mut self.sink {
            TelemetrySignalSink::Active(store) => {
                record_store_append(
                    store.as_mut(),
                    self.producer,
                    &self.commit_oid,
                    &mut self.accounting,
                    &mut self.last_persist_error,
                    kind,
                    summary,
                );
            }
            TelemetrySignalSink::LazyPending { deferred, fallback, .. } => {
                drop(append_operational_to_store(
                    fallback,
                    self.producer,
                    &self.commit_oid,
                    kind,
                    summary,
                ));
                if self.accounting.record_lazy_observation() {
                    deferred.push(DeferredOperationalSignal { kind, summary: summary.to_owned() });
                }
            }
            TelemetrySignalSink::PermanentlyFailed { fallback } => {
                drop(append_operational_to_store(
                    fallback,
                    self.producer,
                    &self.commit_oid,
                    kind,
                    summary,
                ));
                self.accounting.record_permanent_unsaved();
            }
        }
    }
}

/// Write human-readable soft-limit warnings for every crossing in `crossings` to `sink`.
pub fn write_soft_limit_warnings(crossings: &[SoftLimitCrossing], sink: &mut dyn Write) {
    for crossing in crossings {
        drop(writeln!(sink, "symbiote: warning: {crossing}"));
    }
}

/// Write one human-readable warning to `sink` reporting signals that were not
/// saved to the signal log, together with the underlying reason.
///
/// Writes nothing when `unsaved_count` is `0`.
pub fn write_unsaved_signals_warning(
    unsaved_count: u64,
    reason: &BablSignalLogError,
    sink: &mut dyn Write,
) {
    if unsaved_count == 0 {
        return;
    }
    let noun = if unsaved_count == 1 { "signal" } else { "signals" };
    drop(writeln!(
        sink,
        "symbiote: warning: {unsaved_count} {noun} not saved to signal log: {reason}"
    ));
}

/// Persist non-empty soft-limit crossings through an injected [`SignalLogStore`]
/// via [`EventLogSoftLimitObserver`].
///
/// # Errors
///
/// Returns the first persistence [`BablSignalLogError`] reported by `store`, if any.
pub fn persist_soft_limit_crossings_with_store(
    store: Box<dyn SignalLogStore>,
    commit_oid: GitOid,
    crossings: &[SoftLimitCrossing],
) -> Result<(), BablSignalLogError> {
    let mut observer = EventLogSoftLimitObserver::from_store(store, commit_oid);
    for &crossing in crossings {
        observer.observe_soft_limit(crossing);
    }
    observer.last_persist_error().cloned().map_or(Ok(()), Err)
}
