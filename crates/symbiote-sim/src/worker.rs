//! Seeded deterministic `SimWorker` implementing `WorkerPort<String>` with fault injection.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use symbiote_atlas::{ModelName, PatternId, sequence};
use symbiote_context::Context;
use symbiote_event_log::EventId;
use symbiote_kernel::{
    CapabilityId, FailureKind, JobId, RetrySafetyEvidence, RetryWitnessId, ScopeInstanceId,
};
use symbiote_petri::{GuardTag, MAX_PLACES, TransitionId};
use symbiote_runtime::{
    CancelSignal, DispatchedJob, EpochMillis, ExpansionProposal, JobDeadlineTarget,
    JobReportCursor, JobReportSeq, ProducerPatternRef, ProducerProvenance, ProviderName,
    RecordedProducer, SequencedWorkerReport, SessionBinding, SteeringGuidance, WorkerError,
    WorkerJobOwnership, WorkerPort, WorkerReport, WorkerRetentionState, WorkerSessionContextSlot,
    WorkerSessionError, verify_worker_session_binding,
};

use crate::fault::{FaultProfile, Percent};
use crate::rng::{SimRng, SimSeed};

/// Maximum repeated `InDoubt -> RetryEvidence` attempts injected per `(ScopeInstanceId, TransitionId)`.
const MAX_TRANSITION_RETRIES: usize = 2;

/// Sentinel nonexistent `JobId` used by hostile report probes to exercise `UnknownJob` refusals.
const HOSTILE_UNKNOWN_JOB_ID: JobId = JobId::const_new::<999_999>();

/// Bogus `EventId` used by hostile `CancelAcknowledged` probes to exercise kernel refusal.
fn hostile_probe_event_id() -> Option<EventId> {
    EventId::try_new(999, 1).ok()
}

/// Programmable execution behavior registered for one simulated atomic `CapabilityId`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityBehavior {
    /// Output outcome `GuardTag` emitted when the `Job` succeeds.
    pub outcome: GuardTag,
    /// Context items appended to the `Job`'s derived `Dependency` `Context`.
    pub context_delta: Vec<String>,
    /// Optional dynamic `Splice` expansion proposed on success.
    pub expansion: Option<ExpansionProposal>,
    /// Emit `expansion` at most once per `CapabilityId` during a `Session`.
    pub expand_once: bool,
    /// Mark this capability as belonging to an isolated `Terminal` side-branch
    /// eligible for destructive cancellation and missing `PatternRef` fault injection.
    pub isolated_branch: bool,
}

impl CapabilityBehavior {
    /// Construct a standard succeeding capability appending one context item under `GuardTag(1)`.
    #[must_use]
    pub fn ok(delta: impl Into<String>) -> Self {
        Self {
            outcome: GuardTag::const_new::<1>(),
            context_delta: vec![delta.into()],
            expansion: None,
            expand_once: false,
            isolated_branch: false,
        }
    }

    /// Override the output outcome `GuardTag`.
    #[inline]
    #[must_use]
    pub const fn with_outcome(mut self, outcome: GuardTag) -> Self {
        self.outcome = outcome;
        self
    }

    /// Attach a dynamic `Splice` [`ExpansionProposal`] emitted on success.
    #[inline]
    #[must_use]
    pub fn with_expansion(mut self, expansion: ExpansionProposal, expand_once: bool) -> Self {
        self.expansion = Some(expansion);
        self.expand_once = expand_once;
        self
    }

    /// Mark this capability as an isolated `Terminal` side-branch.
    #[inline]
    #[must_use]
    pub const fn isolated(mut self) -> Self {
        self.isolated_branch = true;
        self
    }
}

/// Resolution mode controlling `Succeeded` vs. `CancelAcknowledged` race order on `send_cancel`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum CancelRaceMode {
    /// Randomly race `CancelAcknowledged` before vs. after `Succeeded` on isolated branches,
    /// and deliver `Succeeded` before late `CancelAcknowledged` on main-path jobs.
    #[default]
    Randomized,
    /// Always deliver `CancelAcknowledged` before stale `Succeeded` (`ObservedNoSuccess`).
    AlwaysAckFirst,
    /// Always deliver `Succeeded` before stale `CancelAcknowledged`.
    AlwaysSuccessFirst,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InFlightPhase {
    Dispatched,
    InDoubt { will_retry: bool },
    AwaitingRetry,
    Running,
    CancelRace { ack_first: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InFlightJob {
    job: DispatchedJob<String>,
    phase: InFlightPhase,
}

/// Deterministic fault-injecting [`WorkerPort`] for single-threaded simulation worlds.
#[derive(Debug, Clone)]
pub struct SimWorker {
    rng: SimRng,
    profile: FaultProfile,
    cancel_race_mode: CancelRaceMode,
    variable_latency: bool,
    hostile_report_pct: Percent,
    behaviors: BTreeMap<CapabilityId, CapabilityBehavior>,
    context_outcomes: BTreeMap<CapabilityId, Vec<(String, GuardTag)>>,
    scope_expansions: BTreeMap<CapabilityId, ExpansionProposal>,
    in_flight: Vec<InFlightJob>,
    ready_reports: VecDeque<WorkerReport<String>>,
    unacked_report: Option<WorkerReport<String>>,
    session: WorkerSessionContextSlot<String>,
    expanded_capabilities: BTreeMap<CapabilityId, JobId>,
    expanded_scopes: BTreeMap<(ScopeInstanceId, CapabilityId), JobId>,
    superseded_jobs: BTreeSet<JobId>,
    cancel_requested_jobs: BTreeSet<JobId>,
    cancel_tokens: BTreeMap<JobId, EventId>,
    retry_attempts: BTreeMap<(ScopeInstanceId, TransitionId), usize>,
    dispatched_count: usize,
    reorder_events: usize,
    malformed_splices_injected: usize,
    oversized_splices_injected: usize,
    observed_cancel_races: usize,
    success_won_cancel_races: usize,
    hostile_reports_injected: usize,
    explicit_policy_retries: usize,
}

impl SimWorker {
    /// Construct a fresh [`SimWorker`] initialized with `seed` and `profile`.
    #[must_use]
    pub const fn new(seed: SimSeed, profile: FaultProfile) -> Self {
        Self {
            rng: SimRng::new(seed),
            profile,
            cancel_race_mode: CancelRaceMode::Randomized,
            variable_latency: false,
            hostile_report_pct: Percent::ZERO,
            behaviors: BTreeMap::new(),
            context_outcomes: BTreeMap::new(),
            scope_expansions: BTreeMap::new(),
            in_flight: Vec::new(),
            ready_reports: VecDeque::new(),
            unacked_report: None,
            session: WorkerSessionContextSlot::new(),
            expanded_capabilities: BTreeMap::new(),
            expanded_scopes: BTreeMap::new(),
            superseded_jobs: BTreeSet::new(),
            cancel_requested_jobs: BTreeSet::new(),
            cancel_tokens: BTreeMap::new(),
            retry_attempts: BTreeMap::new(),
            dispatched_count: 0,
            reorder_events: 0,
            malformed_splices_injected: 0,
            oversized_splices_injected: 0,
            observed_cancel_races: 0,
            success_won_cancel_races: 0,
            hostile_reports_injected: 0,
            explicit_policy_retries: 0,
        }
    }

    /// Override how `send_cancel` resolves `Succeeded` vs. `CancelAcknowledged` races.
    #[inline]
    #[must_use]
    pub const fn with_cancel_race_mode(mut self, mode: CancelRaceMode) -> Self {
        self.cancel_race_mode = mode;
        self
    }

    /// Enable or disable per-job variable-latency delivery.
    ///
    /// When enabled, [`Self::step_delivery`] advances a deterministic non-empty
    /// subset of actionable in-flight `Job`s per call instead of advancing all
    /// jobs in lockstep waves, producing genuine skewed completion interleavings.
    #[inline]
    #[must_use]
    pub const fn with_variable_latency(mut self, enabled: bool) -> Self {
        self.variable_latency = enabled;
        self
    }

    /// Configure probability (`0..=100`) of injecting protocol-violating hostile
    /// [`WorkerReport`]s (out-of-phase transitions, unsolicited cancellations,
    /// invalid observed-cancel failures, premature late notifications, and
    /// unknown `JobId` probes) to exercise kernel refusal paths.
    #[inline]
    #[must_use]
    pub const fn with_hostile_report_pct(mut self, pct: Percent) -> Self {
        self.hostile_report_pct = pct;
        self
    }

    /// Register a programmable [`CapabilityBehavior`] for `capability`.
    pub fn register_capability(
        &mut self,
        capability: CapabilityId,
        behavior: CapabilityBehavior,
    ) -> &mut Self {
        drop(self.behaviors.insert(capability, behavior));
        self
    }

    /// Register a context-dependent output `GuardTag` rule for `capability`.
    ///
    /// When a `Job` for `capability` succeeds, `SimWorker` inspects its derived
    /// `EffectiveInput` `Context`. If one registered marker matches, its
    /// `GuardTag` overrides the default outcome. If two or more markers match
    /// simultaneously, `SimWorker` emits `GuardTag(1024)` so cross-scope
    /// contamination fails closed.
    pub fn register_context_outcome(
        &mut self,
        capability: CapabilityId,
        marker: impl Into<String>,
        outcome: GuardTag,
    ) -> &mut Self {
        self.context_outcomes.entry(capability).or_default().push((marker.into(), outcome));
        self
    }

    /// Register a dynamic `Splice` [`ExpansionProposal`] emitted at most once per
    /// `(ScopeInstanceId, CapabilityId)` pair so concurrent `ScopeInstance`s can
    /// each splice independently.
    pub fn register_scope_expansion(
        &mut self,
        capability: CapabilityId,
        expansion: ExpansionProposal,
    ) -> &mut Self {
        drop(self.scope_expansions.insert(capability, expansion));
        self
    }

    /// Return the active [`FaultProfile`].
    #[inline]
    #[must_use]
    pub const fn profile(&self) -> FaultProfile {
        self.profile
    }

    /// Return total `Job`s dispatched to this worker.
    #[inline]
    #[must_use]
    pub const fn dispatched_count(&self) -> usize {
        self.dispatched_count
    }

    /// Return how many multi-job delivery waves were shuffled under `reorder_pct`.
    #[inline]
    #[must_use]
    pub const fn reorder_events(&self) -> usize {
        self.reorder_events
    }

    /// Return how many missing `PatternRef` expansions were injected under `malformed_splice_pct`.
    #[inline]
    #[must_use]
    pub const fn malformed_splices_injected(&self) -> usize {
        self.malformed_splices_injected
    }

    /// Return how many oversized inline `WorkflowNet` expansions were injected under `oversized_splice_pct`.
    #[inline]
    #[must_use]
    pub const fn oversized_splices_injected(&self) -> usize {
        self.oversized_splices_injected
    }

    /// Return how many cancel races delivered `CancelAcknowledged` before stale `Succeeded`.
    #[inline]
    #[must_use]
    pub const fn observed_cancel_races(&self) -> usize {
        self.observed_cancel_races
    }

    /// Return how many cancel races delivered `Succeeded` before late `CancelAcknowledged`.
    #[inline]
    #[must_use]
    pub const fn success_won_cancel_races(&self) -> usize {
        self.success_won_cancel_races
    }

    /// Return how many protocol-hostile [`WorkerReport`]s were injected under `hostile_report_pct`.
    #[inline]
    #[must_use]
    pub const fn hostile_reports_injected(&self) -> usize {
        self.hostile_reports_injected
    }

    /// Return how many retries emitted [`RetrySafetyEvidence::explicit_policy`].
    #[inline]
    #[must_use]
    pub const fn explicit_policy_retries(&self) -> usize {
        self.explicit_policy_retries
    }

    /// Return `true` when unacknowledged reports, queued reports, or in-flight `Job`s remain in this worker.
    #[inline]
    #[must_use]
    pub fn has_pending_work(&self) -> bool {
        self.unacked_report.is_some()
            || !self.ready_reports.is_empty()
            || !self.in_flight.is_empty()
    }

    /// Return `true` when `job` has been reported as superseded via [`Self::notify_job_retried`].
    #[inline]
    #[must_use]
    pub fn is_superseded(&self, job: JobId) -> bool {
        self.superseded_jobs.contains(&job)
    }

    /// Release any once-only capability or scope expansions held by `job` so a
    /// replacement `Job` can propose them again if `job`'s success report is
    /// superseded, lost, or refused as stale.
    pub fn release_expansions_held_by(&mut self, job: JobId) {
        self.expanded_scopes.retain(|_, holder| *holder != job);
        self.expanded_capabilities.retain(|_, holder| *holder != job);
    }

    /// Notify this worker that `superseded` moved to `JobPhase::Retried` and optionally
    /// enqueue a resurfaced [`WorkerReport::LateNotification`] for isolation testing.
    pub fn notify_job_retried(&mut self, superseded: JobId) {
        let _ = self.superseded_jobs.insert(superseded);
        self.release_expansions_held_by(superseded);
        self.in_flight.retain(|entry| entry.job.job_id != superseded);
        self.ready_reports.push_back(WorkerReport::LateNotification {
            job: superseded,
            detail: format!("resurfaced report from superseded job {}", superseded.as_u64()),
        });
    }

    /// Advance staged in-flight `Job`s by one delivery wave, shuffling
    /// distinct-job report batches when `reorder_pct` triggers.
    ///
    /// When [`Self::with_variable_latency`] is enabled, a deterministic non-empty
    /// subset of actionable in-flight jobs advances while remaining jobs stay
    /// in flight for later ticks.
    ///
    /// Returns the number of [`WorkerReport`]s appended to the poll queue.
    pub fn step_delivery(&mut self) -> usize {
        let staged = core::mem::take(&mut self.in_flight);
        let advance_flags = self.select_advancing_jobs(&staged);
        let mut next_in_flight = Vec::with_capacity(staged.len());
        let mut batches: Vec<Vec<WorkerReport<String>>> = Vec::new();

        for (entry, should_advance) in staged.into_iter().zip(advance_flags) {
            if !should_advance {
                next_in_flight.push(entry);
                continue;
            }
            if let Some(batch) = self.advance_in_flight_job(entry, &mut next_in_flight) {
                batches.push(batch);
            }
        }

        self.in_flight = next_in_flight;
        if batches.len() > 1 && self.rng.chance_percent(self.profile.reorder_pct.as_u8()) {
            self.rng.shuffle(&mut batches);
            self.reorder_events += 1;
        }

        let mut emitted = 0usize;
        for batch in batches {
            emitted += batch.len();
            self.ready_reports.extend(batch);
        }
        emitted
    }

    fn select_advancing_jobs(&mut self, staged: &[InFlightJob]) -> Vec<bool> {
        if !self.variable_latency || staged.len() <= 1 {
            return vec![true; staged.len()];
        }
        let actionable: Vec<usize> = staged
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| {
                (!matches!(entry.phase, InFlightPhase::AwaitingRetry)).then_some(idx)
            })
            .collect();
        if actionable.len() <= 1 {
            return vec![true; staged.len()];
        }
        let mut flags = vec![false; staged.len()];
        let mut picked = 0usize;
        for &idx in &actionable {
            if self.rng.chance_percent(50) {
                flags[idx] = true;
                picked += 1;
            }
        }
        if picked == 0 {
            let forced = actionable[self.rng.next_usize_below(actionable.len())];
            flags[forced] = true;
        }
        flags
    }

    fn advance_in_flight_job(
        &mut self,
        mut entry: InFlightJob,
        next_in_flight: &mut Vec<InFlightJob>,
    ) -> Option<Vec<WorkerReport<String>>> {
        let job_id = entry.job.job_id;
        match entry.phase {
            InFlightPhase::Dispatched => {
                let mut batch = self.hostile_probes_for_submitted(job_id);
                let report = self.step_dispatched(&mut entry);
                batch.push(report);
                next_in_flight.push(entry);
                Some(batch)
            }
            InFlightPhase::InDoubt { will_retry: false } => {
                let mut batch = self.hostile_probes_for_in_doubt(job_id);
                batch.push(WorkerReport::Reconciled { job: job_id });
                entry.phase = self.running_or_cancel_phase(&entry.job);
                next_in_flight.push(entry);
                Some(batch)
            }
            InFlightPhase::InDoubt { will_retry: true } => {
                let mut batch = self.hostile_probes_for_in_doubt(job_id);
                let witness_id = RetryWitnessId::from(job_id);
                let evidence = if self.rng.chance_percent(50) {
                    self.explicit_policy_retries += 1;
                    RetrySafetyEvidence::explicit_policy(witness_id)
                } else {
                    RetrySafetyEvidence::typed_semantics(witness_id)
                };
                batch.push(WorkerReport::RetryEvidence { job: job_id, evidence });
                entry.phase = InFlightPhase::AwaitingRetry;
                next_in_flight.push(entry);
                Some(batch)
            }
            InFlightPhase::AwaitingRetry => {
                next_in_flight.push(entry);
                None
            }
            InFlightPhase::Running => Some(self.advance_running_job(&entry.job)),
            InFlightPhase::CancelRace { ack_first: true } => {
                Some(self.advance_cancel_ack_first(&entry.job))
            }
            InFlightPhase::CancelRace { ack_first: false } => {
                self.success_won_cancel_races += 1;
                let winning_success = self.build_success_report(&entry.job, false);
                let mut batch = vec![winning_success];
                if let Some(ack) = self.cancel_ack_report(job_id) {
                    batch.push(ack);
                }
                Some(batch)
            }
        }
    }

    fn advance_running_job(&mut self, job: &DispatchedJob<String>) -> Vec<WorkerReport<String>> {
        let job_id = job.job_id;
        let cap = *job.input.capability();
        let isolated = self.behaviors.get(&cap).is_some_and(|b| b.isolated_branch);
        let mut batch = self.hostile_probes_for_running(job_id);
        let unacked_cancel_pct = self.hostile_report_pct.as_u8() / 4;
        if isolated && unacked_cancel_pct > 0 && self.rng.chance_percent(unacked_cancel_pct) {
            batch.push(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled });
            return batch;
        }
        let report = self.build_success_report(job, true);
        batch.push(report);
        if self.rng.chance_percent(self.hostile_report_pct.as_u8()) {
            self.hostile_reports_injected += 1;
            let stale = match self.rng.next_usize_below(3) {
                0 => WorkerReport::Failed { job: job_id, reason: FailureKind::CapabilityError },
                1 => WorkerReport::Started { job: job_id },
                _ => WorkerReport::Succeeded {
                    job: job_id,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: Vec::new(),
                    expansion: None,
                },
            };
            batch.push(stale);
        }
        batch
    }

    fn cancel_ack_report(&self, job: JobId) -> Option<WorkerReport<String>> {
        self.cancel_tokens
            .get(&job)
            .copied()
            .map(|cancel_event| WorkerReport::CancelAcknowledged { job, cancel_event })
    }

    fn advance_cancel_ack_first(
        &mut self,
        job: &DispatchedJob<String>,
    ) -> Vec<WorkerReport<String>> {
        let job_id = job.job_id;
        self.observed_cancel_races += 1;
        let stale_success = self.build_success_report(job, false);
        // The stale success follows `CancelAcknowledged` and will be refused by
        // `ObservedNoSuccess`, so release any once-only expansion lock it took.
        self.release_expansions_held_by(job_id);
        let mut batch = Vec::with_capacity(4);
        if let Some(ack) = self.cancel_ack_report(job_id) {
            batch.push(ack);
        }
        batch.push(stale_success);
        if self.rng.chance_percent(self.hostile_report_pct.as_u8()) {
            self.hostile_reports_injected += 1;
            let illegal_reason = if self.rng.chance_percent(50) {
                FailureKind::CapabilityError
            } else {
                FailureKind::ValidationRejected
            };
            batch.push(WorkerReport::Failed { job: job_id, reason: illegal_reason });
        }
        let terminal_reason = if self.hostile_report_pct.is_nonzero() && self.rng.chance_percent(25)
        {
            FailureKind::TimedOut
        } else {
            FailureKind::Cancelled
        };
        batch.push(WorkerReport::Failed { job: job_id, reason: terminal_reason });
        batch
    }

    fn hostile_probes_for_submitted(&mut self, job_id: JobId) -> Vec<WorkerReport<String>> {
        if !self.rng.chance_percent(self.hostile_report_pct.as_u8()) {
            return Vec::new();
        }
        self.hostile_reports_injected += 1;
        let probe = match self.rng.next_usize_below(5) {
            0 => Some(WorkerReport::Succeeded {
                job: job_id,
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec!["hostile-early-success".to_owned()],
                expansion: None,
            }),
            1 => Some(WorkerReport::Reconciled { job: job_id }),
            2 => Some(WorkerReport::RetryEvidence {
                job: job_id,
                evidence: RetrySafetyEvidence::explicit_policy(RetryWitnessId::from(job_id)),
            }),
            3 => hostile_probe_event_id()
                .map(|cancel_event| WorkerReport::CancelAcknowledged { job: job_id, cancel_event }),
            _ => Some(WorkerReport::LateNotification {
                job: job_id,
                detail: "hostile premature late notification on submitted job".to_owned(),
            }),
        };
        probe.into_iter().collect()
    }

    fn hostile_probes_for_in_doubt(&mut self, job_id: JobId) -> Vec<WorkerReport<String>> {
        if !self.rng.chance_percent(self.hostile_report_pct.as_u8()) {
            return Vec::new();
        }
        self.hostile_reports_injected += 1;
        let probe = match self.rng.next_usize_below(3) {
            0 => Some(WorkerReport::Succeeded {
                job: job_id,
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec!["hostile-indoubt-success".to_owned()],
                expansion: None,
            }),
            1 => hostile_probe_event_id()
                .map(|cancel_event| WorkerReport::CancelAcknowledged { job: job_id, cancel_event }),
            _ => Some(WorkerReport::LateNotification {
                job: job_id,
                detail: "hostile premature late notification on in-doubt job".to_owned(),
            }),
        };
        probe.into_iter().collect()
    }

    fn hostile_probes_for_running(&mut self, job_id: JobId) -> Vec<WorkerReport<String>> {
        if !self.rng.chance_percent(self.hostile_report_pct.as_u8()) {
            return Vec::new();
        }
        self.hostile_reports_injected += 1;
        let probe = match self.rng.next_usize_below(6) {
            0 => hostile_probe_event_id()
                .map(|cancel_event| WorkerReport::CancelAcknowledged { job: job_id, cancel_event }),
            1 => Some(WorkerReport::Started { job: job_id }),
            2 => Some(WorkerReport::Reconciled { job: job_id }),
            3 => Some(WorkerReport::RetryEvidence {
                job: job_id,
                evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::from(job_id)),
            }),
            4 => Some(WorkerReport::LateNotification {
                job: job_id,
                detail: "hostile premature late notification on running job".to_owned(),
            }),
            _ => Some(WorkerReport::Started { job: HOSTILE_UNKNOWN_JOB_ID }),
        };
        probe.into_iter().collect()
    }

    fn step_dispatched(&mut self, entry: &mut InFlightJob) -> WorkerReport<String> {
        let job_id = entry.job.job_id;
        if self.rng.chance_percent(self.profile.in_doubt_pct.as_u8()) {
            let key = (entry.job.scope, entry.job.transition);
            let prior_retries = self.retry_attempts.get(&key).copied().unwrap_or(0);
            let will_retry = !self.cancel_requested_jobs.contains(&job_id)
                && prior_retries < MAX_TRANSITION_RETRIES
                && self.rng.chance_percent(50);
            if will_retry {
                let _ = self.retry_attempts.insert(key, prior_retries + 1);
            }
            entry.phase = InFlightPhase::InDoubt { will_retry };
            WorkerReport::InDoubt { job: job_id }
        } else {
            entry.phase = self.running_or_cancel_phase(&entry.job);
            WorkerReport::Started { job: job_id }
        }
    }

    fn resolve_cancel_ack_first(&mut self, cap: CapabilityId) -> bool {
        let isolated = self.behaviors.get(&cap).is_some_and(|b| b.isolated_branch);
        match self.cancel_race_mode {
            CancelRaceMode::AlwaysAckFirst => true,
            CancelRaceMode::AlwaysSuccessFirst => false,
            CancelRaceMode::Randomized => isolated && self.rng.chance_percent(50),
        }
    }

    fn running_or_cancel_phase(&mut self, job: &DispatchedJob<String>) -> InFlightPhase {
        if self.cancel_requested_jobs.contains(&job.job_id) {
            InFlightPhase::CancelRace {
                ack_first: self.resolve_cancel_ack_first(*job.input.capability()),
            }
        } else {
            InFlightPhase::Running
        }
    }

    fn build_success_report(
        &mut self,
        dispatched: &DispatchedJob<String>,
        allow_malformed_splice: bool,
    ) -> WorkerReport<String> {
        let cap = *dispatched.input.capability();
        let behavior = self
            .behaviors
            .get(&cap)
            .cloned()
            .unwrap_or_else(|| CapabilityBehavior::ok(format!("cap:{}", cap.as_u16())));

        let expansion = if allow_malformed_splice
            && behavior.isolated_branch
            && self.rng.chance_percent(self.profile.malformed_splice_pct.as_u8())
        {
            self.malformed_splices_injected += 1;
            PatternId::try_new("missing/unregistered".to_owned())
                .ok()
                .map(|id| ExpansionProposal::PatternRef { id, version: None })
        } else if allow_malformed_splice
            && behavior.isolated_branch
            && self.rng.chance_percent(self.profile.oversized_splice_pct.as_u8())
        {
            self.oversized_splices_injected += 1;
            sequence(vec![CapabilityId::const_new::<999>(); MAX_PLACES - 1])
                .ok()
                .map(ExpansionProposal::Inline)
        } else if let Some(scope_exp) = self.scope_expansions.get(&cap) {
            if let std::collections::btree_map::Entry::Vacant(slot) =
                self.expanded_scopes.entry((dispatched.scope, cap))
            {
                let _ = slot.insert(dispatched.job_id);
                Some(scope_exp.clone())
            } else {
                None
            }
        } else {
            behavior.expansion.filter(|_| {
                if !behavior.expand_once {
                    return true;
                }
                if let std::collections::btree_map::Entry::Vacant(slot) =
                    self.expanded_capabilities.entry(cap)
                {
                    let _ = slot.insert(dispatched.job_id);
                    true
                } else {
                    false
                }
            })
        };

        let outcome =
            self.resolve_outcome(cap, dispatched.input.context().items(), behavior.outcome);

        WorkerReport::Succeeded {
            job: dispatched.job_id,
            outcome,
            context_delta: behavior.context_delta,
            expansion,
        }
    }

    fn resolve_outcome(&self, cap: CapabilityId, items: &[String], default: GuardTag) -> GuardTag {
        let Some(rules) = self.context_outcomes.get(&cap) else {
            return default;
        };
        let mut matched: Option<GuardTag> = None;
        for (marker, tag) in rules {
            if items.iter().any(|item| item == marker) {
                if matched.is_some() {
                    return GuardTag::const_new::<1024>();
                }
                matched = Some(*tag);
            }
        }
        matched.unwrap_or(default)
    }
}

impl WorkerPort<String> for SimWorker {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.dispatched_count += 1;
        self.in_flight.push(InFlightJob { job, phase: InFlightPhase::Dispatched });
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId, signal: CancelSignal) {
        if signal == CancelSignal::Interrupted {
            if !self.cancel_tokens.contains_key(&job)
                && let Some(index) = self.in_flight.iter().position(|entry| entry.job.job_id == job)
            {
                let entry = self.in_flight.remove(index);
                if matches!(entry.phase, InFlightPhase::Dispatched | InFlightPhase::Running) {
                    self.ready_reports.push_back(WorkerReport::InDoubt { job });
                }
            }
            return;
        }
        if let CancelSignal::Requested(cancel_event) = signal {
            let _ = self.cancel_tokens.insert(job, cancel_event);
        }
        let _ = self.cancel_requested_jobs.insert(job);
        for entry in &mut self.in_flight {
            if entry.job.job_id == job {
                if entry.phase == InFlightPhase::Running {
                    let cap = *entry.job.input.capability();
                    let isolated = self.behaviors.get(&cap).is_some_and(|b| b.isolated_branch);
                    let ack_first = match self.cancel_race_mode {
                        CancelRaceMode::AlwaysAckFirst => true,
                        CancelRaceMode::AlwaysSuccessFirst => false,
                        CancelRaceMode::Randomized => isolated && self.rng.chance_percent(50),
                    };
                    entry.phase = InFlightPhase::CancelRace { ack_first };
                } else if matches!(
                    entry.phase,
                    InFlightPhase::InDoubt { will_retry: true } | InFlightPhase::AwaitingRetry
                ) {
                    entry.phase = InFlightPhase::InDoubt { will_retry: false };
                }
            }
        }
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.unacked_report.take() {
            return Some(report);
        }
        self.ready_reports.pop_front()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.unacked_report.as_ref() {
            return Some(report.clone());
        }
        let next = self.ready_reports.pop_front()?;
        self.unacked_report = Some(next.clone());
        Some(next)
    }

    fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<String>> {
        None
    }

    fn acknowledge_report(&mut self, job: JobId) {
        if self.unacked_report.as_ref().is_some_and(|report| report.job_id() == job) {
            self.unacked_report = None;
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacked_report.clone()
    }

    fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
        None
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.unacked_report.as_ref().is_some_and(|report| report.job_id() == job)
            || self.ready_reports.iter().any(|report| report.job_id() == job)
            || self
                .in_flight
                .iter()
                .any(|entry| entry.job.job_id == job && entry.phase != InFlightPhase::AwaitingRetry)
        {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    fn next_job_deadline(&self, _target: JobDeadlineTarget) -> Option<EpochMillis> {
        None
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        None
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn retention_state(&self) -> WorkerRetentionState {
        if self.dispatched_count > 0
            || self.has_pending_work()
            || !self.cancel_requested_jobs.is_empty()
        {
            WorkerRetentionState::RetainingWork
        } else {
            WorkerRetentionState::Clean
        }
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        verify_worker_session_binding(self.session.binding(), self.retention_state(), expected)
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_binding_with_state(binding, retention)
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        self.session.initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.session.verify_with_state(expected, initial_context, self.retention_state())
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_with_state(binding, initial_context, retention)
    }

    fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: JobReportCursor) {}

    fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[SteeringGuidance]) {}

    fn producer_provenance(&self, job: &DispatchedJob<String>) -> ProducerProvenance {
        ProviderName::try_new("sim".to_owned()).map_or(ProducerProvenance::Synthetic, |provider| {
            let model = ModelName::try_new("sim-model-v1".to_owned()).ok();
            let cap = *job.input.capability();
            let instruction_bytes =
                format!("sim-policy-v1:capability={}", cap.into_inner()).into_bytes();

            let items = job.input.context().items();
            let mut prompt_bytes = Vec::with_capacity(64 + items.len() * 16);
            prompt_bytes.extend_from_slice(b"sim-prompt-v1\0");
            prompt_bytes.extend_from_slice(&job.scope.as_u64().to_be_bytes());
            prompt_bytes.extend_from_slice(&job.transition.as_u16().to_be_bytes());
            prompt_bytes.extend_from_slice(&cap.as_u16().to_be_bytes());
            let item_count = u64::try_from(items.len()).unwrap_or(u64::MAX);
            prompt_bytes.extend_from_slice(&item_count.to_be_bytes());
            for item in items {
                let bytes = item.as_bytes();
                let byte_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                prompt_bytes.extend_from_slice(&byte_len.to_be_bytes());
                prompt_bytes.extend_from_slice(bytes);
            }

            let mut recorded =
                RecordedProducer::new(provider, model, Some(instruction_bytes), prompt_bytes);
            if let Some(ExpansionProposal::PatternRef { id, version: Some(version) }) =
                self.behaviors.get(&cap).and_then(|behavior| behavior.expansion.as_ref())
            {
                recorded = recorded.with_pattern(ProducerPatternRef::new(id.clone(), *version));
            }
            ProducerProvenance::Recorded(recorded)
        })
    }
}

#[cfg(test)]
#[path = "../tests/unit/worker.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/worker.rs"]
mod proptests;
