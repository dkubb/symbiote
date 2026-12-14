//! Seeded deterministic `SimWorker` implementing `WorkerPort<String>` with fault injection.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use symbiote_atlas::{PatternId, sequence};
use symbiote_event_log::EventId;
use symbiote_kernel::{
    CapabilityId, FailureKind, JobId, RetrySafetyEvidence, RetryWitnessId, ScopeInstanceId,
};
use symbiote_petri::{GuardTag, MAX_PLACES, TransitionId};
use symbiote_runtime::{
    DispatchedJob, ExpansionProposal, SessionBinding, WorkerError, WorkerJobOwnership, WorkerPort,
    WorkerReport, WorkerRetentionState, WorkerSessionError, WorkerSessionSlot,
};

use crate::fault::{FaultProfile, Percent};
use crate::rng::{SimRng, SimSeed};

/// Maximum repeated `InDoubt -> RetryEvidence` attempts injected per `(ScopeInstanceId, TransitionId)`.
const MAX_TRANSITION_RETRIES: usize = 2;

/// Sentinel nonexistent `JobId` used by hostile report probes to exercise `UnknownJob` refusals.
const HOSTILE_UNKNOWN_JOB_ID: JobId = JobId::const_new::<999_999>();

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
    session: WorkerSessionSlot,
    expanded_capabilities: BTreeSet<CapabilityId>,
    expanded_scopes: BTreeSet<(ScopeInstanceId, CapabilityId)>,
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
            session: WorkerSessionSlot::new(),
            expanded_capabilities: BTreeSet::new(),
            expanded_scopes: BTreeSet::new(),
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

    /// Notify this worker that `superseded` moved to `JobPhase::Retried` and optionally
    /// enqueue a resurfaced [`WorkerReport::LateNotification`] for isolation testing.
    pub fn notify_job_retried(&mut self, superseded: JobId) {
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
                if self.cancel_requested_jobs.contains(&job_id) {
                    let mut batch = self.hostile_probes_for_in_doubt(job_id);
                    batch.push(WorkerReport::Reconciled { job: job_id });
                    entry.phase = self.running_or_cancel_phase(&entry.job);
                    next_in_flight.push(entry);
                    return Some(batch);
                }
                let mut batch = self.hostile_probes_for_in_doubt(job_id);
                let witness_id = RetryWitnessId::try_new(job_id.as_u64())
                    .unwrap_or(RetryWitnessId::const_new::<1>());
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
                Some(vec![winning_success, self.cancel_ack_report(job_id)])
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

    fn cancel_ack_report(&self, job: JobId) -> WorkerReport<String> {
        self.cancel_tokens
            .get(&job)
            .copied()
            .map_or(WorkerReport::CancelAcknowledged { job }, |cancel_event| {
                WorkerReport::CancelAcknowledgedWithToken { job, cancel_event }
            })
    }

    fn advance_cancel_ack_first(
        &mut self,
        job: &DispatchedJob<String>,
    ) -> Vec<WorkerReport<String>> {
        let job_id = job.job_id;
        self.observed_cancel_races += 1;
        let stale_success = self.build_success_report(job, false);
        let mut batch = vec![self.cancel_ack_report(job_id), stale_success];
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
            0 => WorkerReport::Succeeded {
                job: job_id,
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec!["hostile-early-success".to_owned()],
                expansion: None,
            },
            1 => WorkerReport::Reconciled { job: job_id },
            2 => WorkerReport::RetryEvidence {
                job: job_id,
                evidence: RetrySafetyEvidence::explicit_policy(
                    RetryWitnessId::try_new(job_id.as_u64())
                        .unwrap_or(RetryWitnessId::const_new::<1>()),
                ),
            },
            3 => WorkerReport::CancelAcknowledged { job: job_id },
            _ => WorkerReport::LateNotification {
                job: job_id,
                detail: "hostile premature late notification on submitted job".to_owned(),
            },
        };
        vec![probe]
    }

    fn hostile_probes_for_in_doubt(&mut self, job_id: JobId) -> Vec<WorkerReport<String>> {
        if !self.rng.chance_percent(self.hostile_report_pct.as_u8()) {
            return Vec::new();
        }
        self.hostile_reports_injected += 1;
        let probe = match self.rng.next_usize_below(3) {
            0 => WorkerReport::Succeeded {
                job: job_id,
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec!["hostile-indoubt-success".to_owned()],
                expansion: None,
            },
            1 => WorkerReport::CancelAcknowledged { job: job_id },
            _ => WorkerReport::LateNotification {
                job: job_id,
                detail: "hostile premature late notification on in-doubt job".to_owned(),
            },
        };
        vec![probe]
    }

    fn hostile_probes_for_running(&mut self, job_id: JobId) -> Vec<WorkerReport<String>> {
        if !self.rng.chance_percent(self.hostile_report_pct.as_u8()) {
            return Vec::new();
        }
        self.hostile_reports_injected += 1;
        let can_probe_unsolicited_cancel = !self.cancel_requested_jobs.contains(&job_id);
        let probe = match self.rng.next_usize_below(6) {
            0 if can_probe_unsolicited_cancel => WorkerReport::CancelAcknowledged { job: job_id },
            0 | 1 => WorkerReport::Started { job: job_id },
            2 => WorkerReport::Reconciled { job: job_id },
            3 => WorkerReport::RetryEvidence {
                job: job_id,
                evidence: RetrySafetyEvidence::typed_semantics(
                    RetryWitnessId::try_new(job_id.as_u64())
                        .unwrap_or(RetryWitnessId::const_new::<1>()),
                ),
            },
            4 => WorkerReport::LateNotification {
                job: job_id,
                detail: "hostile premature late notification on running job".to_owned(),
            },
            _ => WorkerReport::Started { job: HOSTILE_UNKNOWN_JOB_ID },
        };
        vec![probe]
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
            if self.expanded_scopes.insert((dispatched.scope, cap)) {
                Some(scope_exp.clone())
            } else {
                None
            }
        } else {
            behavior
                .expansion
                .filter(|_| !behavior.expand_once || self.expanded_capabilities.insert(cap))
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

    fn send_cancel(&mut self, job: JobId) {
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

    fn send_cancel_with_token(&mut self, job: JobId, cancel_event: EventId) {
        let _ = self.cancel_tokens.insert(job, cancel_event);
        self.send_cancel(job);
    }

    fn requires_cancel_token(&self) -> bool {
        true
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

    fn acknowledge_report(&mut self, job: JobId) {
        if self.unacked_report.as_ref().is_some_and(|report| report.job_id() == job) {
            self.unacked_report = None;
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacked_report.clone()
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

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_with_state(binding, retention)
    }
}

#[cfg(test)]
mod tests {
    use symbiote_atlas::sequence;
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
    use symbiote_petri::{GuardTag, TransitionId};
    use symbiote_runtime::{
        DispatchedJob, ExpansionProposal, WorkerJobOwnership, WorkerPort, WorkerReport,
    };

    use super::{CancelRaceMode, CapabilityBehavior, SimWorker};
    use crate::fault::{FaultProfile, Percent};
    use crate::rng::SimSeed;

    fn dispatched(job: u64, cap: u16, tr: u16) -> DispatchedJob<String> {
        DispatchedJob {
            job_id: JobId::try_new(job).unwrap_or(JobId::const_new::<1>()),
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::try_new(tr).unwrap_or(TransitionId::const_new::<1>()),
            input: EffectiveInput::new(
                CapabilityId::try_new(cap).unwrap_or(CapabilityId::const_new::<1>()),
                Context::empty(),
            ),
            deadline_epoch_ms: None,
        }
    }

    mod capability_behavior {
        use super::*;

        #[test]
        fn configures_outcome_expansion_and_isolation_flags() {
            let wf = sequence(vec![CapabilityId::const_new::<9>()]).ok();
            let checked = wf.map(|wf| {
                let b = CapabilityBehavior::ok("plan")
                    .with_outcome(GuardTag::const_new::<2>())
                    .with_expansion(ExpansionProposal::Inline(wf.clone()), true)
                    .isolated();
                assert_eq!(b.outcome, GuardTag::const_new::<2>());
                assert_eq!(b.context_delta, vec!["plan".to_owned()]);
                assert_eq!(b.expansion, Some(ExpansionProposal::Inline(wf)));
                assert!(b.expand_once);
                assert!(b.isolated_branch);
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod sim_worker {
        use super::*;

        #[test]
        fn runs_clean_dispatch_expand_once_and_default_capability_fallback() {
            let inline_wf = sequence(vec![CapabilityId::const_new::<8>()]).ok();
            let checked = inline_wf.map(|wf| {
                let mut worker = SimWorker::new(SimSeed(1), FaultProfile::clean());
                assert_eq!(worker.profile(), FaultProfile::clean());
                assert!(!worker.has_pending_work());
                assert_eq!(worker.dispatched_count(), 0);
                let _ = worker.register_capability(
                    CapabilityId::const_new::<1>(),
                    CapabilityBehavior::ok("plan")
                        .with_expansion(ExpansionProposal::Inline(wf.clone()), true),
                );

                // Dispatch cap 1 twice (expand_once suppresses second expansion) and unregistered cap 2.
                assert_eq!(worker.dispatch(dispatched(1, 1, 1)), Ok(()));
                assert_eq!(worker.dispatch(dispatched(2, 1, 1)), Ok(()));
                assert_eq!(worker.dispatch(dispatched(3, 2, 2)), Ok(()));
                assert_eq!(worker.dispatched_count(), 3);
                assert!(worker.has_pending_work());

                assert_eq!(worker.step_delivery(), 3);
                for expected_job in [1u64, 2, 3] {
                    assert_eq!(
                        worker.poll_report(),
                        Some(WorkerReport::Started {
                            job: JobId::try_new(expected_job).unwrap_or(JobId::const_new::<1>()),
                        })
                    );
                }

                assert_eq!(worker.step_delivery(), 3);
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Succeeded {
                        job: JobId::const_new::<1>(),
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec!["plan".to_owned()],
                        expansion: Some(ExpansionProposal::Inline(wf)),
                    })
                );
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Succeeded {
                        job: JobId::const_new::<2>(),
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec!["plan".to_owned()],
                        expansion: None,
                    })
                );
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Succeeded {
                        job: JobId::const_new::<3>(),
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec!["cap:2".to_owned()],
                        expansion: None,
                    })
                );
                assert_eq!(worker.poll_report(), None);
                assert!(!worker.has_pending_work());
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn injects_reorder_in_doubt_retry_late_notification_and_malformed_splice() {
            let profile = FaultProfile {
                reorder_pct: Percent::HUNDRED,
                in_doubt_pct: Percent::HUNDRED,
                malformed_splice_pct: Percent::HUNDRED,
                ..FaultProfile::clean()
            };
            let mut worker = SimWorker::new(SimSeed(7), profile);
            let _ = worker.register_capability(
                CapabilityId::const_new::<10>(),
                CapabilityBehavior::ok("audit").isolated(),
            );

            // Dispatch 4 jobs on the same transition so both retry and reconcile paths trigger.
            for idx in 1u64..=4 {
                assert_eq!(worker.dispatch(dispatched(idx, 10, 1)), Ok(()));
            }
            assert_eq!(worker.step_delivery(), 4);
            assert_eq!(worker.reorder_events(), 1);
            for _ in 0..4 {
                assert!(matches!(worker.poll_report(), Some(WorkerReport::InDoubt { .. })));
            }

            // Second wave emits either Reconciled or RetryEvidence; awaiting-retry stays staged.
            assert_eq!(worker.step_delivery(), 4);
            let mut retried_jobs = Vec::new();
            while let Some(report) = worker.poll_report() {
                if let WorkerReport::RetryEvidence { job, .. } = report {
                    retried_jobs.push(job);
                }
            }
            // Advance once while some jobs are still AwaitingRetry to exercise retention path.
            let _ = worker.step_delivery();
            while worker.poll_report().is_some() {}
            for job in retried_jobs {
                worker.notify_job_retried(job);
                assert!(matches!(
                    worker.poll_report(),
                    Some(WorkerReport::LateNotification { .. })
                ));
            }
            assert!(worker.malformed_splices_injected() >= 1);

            // Oversized inline expansion injection when malformed_splice_pct is 0.
            let oversized_profile =
                FaultProfile::clean().with_oversized_splice_pct(Percent::HUNDRED);
            let mut oversized_worker = SimWorker::new(SimSeed(9), oversized_profile);
            let _ = oversized_worker.register_capability(
                CapabilityId::const_new::<10>(),
                CapabilityBehavior::ok("audit").isolated(),
            );
            assert_eq!(oversized_worker.dispatch(dispatched(1, 10, 1)), Ok(()));
            assert_eq!(oversized_worker.step_delivery(), 1);
            drop(oversized_worker.poll_report());
            assert_eq!(oversized_worker.step_delivery(), 1);
            assert!(matches!(
                oversized_worker.poll_report(),
                Some(WorkerReport::Succeeded {
                    expansion: Some(ExpansionProposal::Inline(wf)),
                    ..
                }) if wf.net().places().len() == symbiote_petri::MAX_PLACES
            ));
            assert_eq!(oversized_worker.oversized_splices_injected(), 1);
        }

        #[test]
        fn resolves_cancel_races_under_all_three_modes() {
            let mut ack_worker = SimWorker::new(SimSeed(1), FaultProfile::clean())
                .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
            assert_eq!(ack_worker.dispatch(dispatched(1, 1, 1)), Ok(()));
            // send_cancel while Dispatched is honored once Started moves the job to Running.
            ack_worker.send_cancel(JobId::const_new::<1>());
            assert_eq!(ack_worker.step_delivery(), 1);
            assert!(matches!(ack_worker.poll_report(), Some(WorkerReport::Started { .. })));
            // Idempotent redelivery after Started does not disturb CancelRace state.
            ack_worker.send_cancel(JobId::const_new::<1>());
            assert_eq!(ack_worker.step_delivery(), 3);
            assert_eq!(ack_worker.observed_cancel_races(), 1);
            assert!(matches!(
                ack_worker.poll_report(),
                Some(WorkerReport::CancelAcknowledged { .. })
            ));
            assert!(matches!(ack_worker.poll_report(), Some(WorkerReport::Succeeded { .. })));
            assert_eq!(
                ack_worker.poll_report(),
                Some(WorkerReport::Failed {
                    job: JobId::const_new::<1>(),
                    reason: FailureKind::Cancelled,
                })
            );

            let mut succ_worker = SimWorker::new(SimSeed(2), FaultProfile::clean())
                .with_cancel_race_mode(CancelRaceMode::AlwaysSuccessFirst);
            assert_eq!(succ_worker.dispatch(dispatched(1, 1, 1)), Ok(()));
            assert_eq!(succ_worker.step_delivery(), 1);
            drop(succ_worker.poll_report());
            succ_worker.send_cancel(JobId::const_new::<1>());
            assert_eq!(succ_worker.step_delivery(), 2);
            assert_eq!(succ_worker.success_won_cancel_races(), 1);
            assert!(matches!(succ_worker.poll_report(), Some(WorkerReport::Succeeded { .. })));
            assert!(matches!(
                succ_worker.poll_report(),
                Some(WorkerReport::CancelAcknowledged { .. })
            ));

            // Randomized mode on isolated vs main-path jobs.
            let mut rand_worker = SimWorker::new(SimSeed(5), FaultProfile::clean());
            let _ = rand_worker.register_capability(
                CapabilityId::const_new::<10>(),
                CapabilityBehavior::ok("side").isolated(),
            );
            assert_eq!(rand_worker.dispatch(dispatched(1, 1, 1)), Ok(()));
            assert_eq!(rand_worker.dispatch(dispatched(2, 10, 2)), Ok(()));
            assert_eq!(rand_worker.step_delivery(), 2);
            while rand_worker.poll_report().is_some() {}
            rand_worker.send_cancel(JobId::const_new::<1>());
            rand_worker.send_cancel(JobId::const_new::<2>());
            assert!(rand_worker.step_delivery() >= 4);
            assert!(rand_worker.success_won_cancel_races() >= 1);
        }

        #[test]
        fn job_ownership_releases_only_after_awaiting_retry_report_is_acknowledged() {
            let profile = FaultProfile { in_doubt_pct: Percent::HUNDRED, ..FaultProfile::clean() };
            let mut saw_retry_release = false;
            let mut saw_reconcile_stay_owned = false;

            for seed in 1_u64..=32 {
                let mut worker = SimWorker::new(SimSeed(seed), profile);
                let j1 = JobId::const_new::<1>();
                assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Unknown);

                assert_eq!(worker.dispatch(dispatched(1, 1, 1)), Ok(()));
                assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);

                // Step 1: Dispatched -> InDoubt { will_retry }, emits WorkerReport::InDoubt.
                assert_eq!(worker.step_delivery(), 1);
                assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);
                assert!(matches!(worker.poll_durable_report(), Some(WorkerReport::InDoubt { .. })));
                worker.acknowledge_report(j1);
                // Still genuinely owned while in InDoubt phase.
                assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);

                // Step 2: either RetryEvidence (-> AwaitingRetry) or Reconciled (-> Running).
                assert_eq!(worker.step_delivery(), 1);
                assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);
                let report = worker.poll_durable_report();
                assert!(matches!(
                    report,
                    Some(WorkerReport::RetryEvidence { .. } | WorkerReport::Reconciled { .. })
                ));
                if matches!(report, Some(WorkerReport::RetryEvidence { .. })) {
                    // Still Owned while RetryEvidence is unacknowledged.
                    assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);
                    worker.acknowledge_report(j1);
                    // Once acknowledged and parked in AwaitingRetry, ownership is released.
                    assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Unknown);
                    saw_retry_release = true;
                } else {
                    assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);
                    worker.acknowledge_report(j1);
                    // Still Owned while Running.
                    assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);
                    saw_reconcile_stay_owned = true;
                }
                if saw_retry_release && saw_reconcile_stay_owned {
                    break;
                }
            }
            assert!(saw_retry_release);
            assert!(saw_reconcile_stay_owned);
        }

        mod register_context_outcome {
            use super::*;

            fn dispatched_with_ctx(job: u64, cap: u16, items: Vec<&str>) -> DispatchedJob<String> {
                let ctx = Context::try_new(items.into_iter().map(ToOwned::to_owned).collect())
                    .unwrap_or_default();
                DispatchedJob {
                    job_id: JobId::try_new(job).unwrap_or(JobId::const_new::<1>()),
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(
                        CapabilityId::try_new(cap).unwrap_or(CapabilityId::const_new::<1>()),
                        ctx,
                    ),
                    deadline_epoch_ms: None,
                }
            }

            #[test]
            fn routes_single_marker_falls_back_on_none_and_fails_closed_on_conflict() {
                let cap = CapabilityId::const_new::<5>();
                let mut worker = SimWorker::new(SimSeed(3), FaultProfile::clean());
                let _ = worker
                    .register_capability(
                        cap,
                        CapabilityBehavior::ok("done").with_outcome(GuardTag::const_new::<1>()),
                    )
                    .register_context_outcome(cap, "alpha", GuardTag::const_new::<2>())
                    .register_context_outcome(cap, "beta", GuardTag::const_new::<3>());

                assert_eq!(worker.dispatch(dispatched_with_ctx(1, 5, vec!["alpha"])), Ok(()));
                assert_eq!(worker.dispatch(dispatched_with_ctx(2, 5, vec!["beta"])), Ok(()));
                assert_eq!(worker.dispatch(dispatched_with_ctx(3, 5, vec!["other"])), Ok(()));
                assert_eq!(
                    worker.dispatch(dispatched_with_ctx(4, 5, vec!["alpha", "beta"])),
                    Ok(())
                );

                assert_eq!(worker.step_delivery(), 4);
                for _ in 0..4 {
                    assert!(matches!(worker.poll_report(), Some(WorkerReport::Started { .. })));
                }
                assert_eq!(worker.step_delivery(), 4);
                let expected = [
                    (JobId::const_new::<1>(), GuardTag::const_new::<2>()),
                    (JobId::const_new::<2>(), GuardTag::const_new::<3>()),
                    (JobId::const_new::<3>(), GuardTag::const_new::<1>()),
                    (JobId::const_new::<4>(), GuardTag::const_new::<1024>()),
                ];
                for (job, outcome) in expected {
                    assert_eq!(
                        worker.poll_report(),
                        Some(WorkerReport::Succeeded {
                            job,
                            outcome,
                            context_delta: vec!["done".to_owned()],
                            expansion: None,
                        })
                    );
                }
            }
        }

        mod register_scope_expansion {
            use symbiote_kernel::ScopeInstanceId;

            use super::*;

            #[test]
            fn expands_once_per_scope_instance_independently() {
                let wf = sequence(vec![CapabilityId::const_new::<9>()]).ok();
                let checked = wf.map(|wf| {
                    let cap = CapabilityId::const_new::<6>();
                    let mut worker = SimWorker::new(SimSeed(4), FaultProfile::clean());
                    let _ = worker
                        .register_capability(cap, CapabilityBehavior::ok("inner"))
                        .register_scope_expansion(cap, ExpansionProposal::Inline(wf.clone()));

                    let make = |job_id: JobId, scope: ScopeInstanceId| DispatchedJob {
                        job_id,
                        scope,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(cap, Context::empty()),
                        deadline_epoch_ms: None,
                    };

                    assert_eq!(
                        worker.dispatch(make(
                            JobId::const_new::<1>(),
                            ScopeInstanceId::const_new::<2>()
                        )),
                        Ok(())
                    );
                    assert_eq!(
                        worker.dispatch(make(
                            JobId::const_new::<2>(),
                            ScopeInstanceId::const_new::<2>()
                        )),
                        Ok(())
                    );
                    assert_eq!(
                        worker.dispatch(make(
                            JobId::const_new::<3>(),
                            ScopeInstanceId::const_new::<3>()
                        )),
                        Ok(())
                    );

                    assert_eq!(worker.step_delivery(), 3);
                    for _ in 0..3 {
                        drop(worker.poll_report());
                    }
                    assert_eq!(worker.step_delivery(), 3);

                    assert_eq!(
                        worker.poll_report(),
                        Some(WorkerReport::Succeeded {
                            job: JobId::const_new::<1>(),
                            outcome: GuardTag::const_new::<1>(),
                            context_delta: vec!["inner".to_owned()],
                            expansion: Some(ExpansionProposal::Inline(wf.clone())),
                        })
                    );
                    assert_eq!(
                        worker.poll_report(),
                        Some(WorkerReport::Succeeded {
                            job: JobId::const_new::<2>(),
                            outcome: GuardTag::const_new::<1>(),
                            context_delta: vec!["inner".to_owned()],
                            expansion: None,
                        })
                    );
                    assert_eq!(
                        worker.poll_report(),
                        Some(WorkerReport::Succeeded {
                            job: JobId::const_new::<3>(),
                            outcome: GuardTag::const_new::<1>(),
                            context_delta: vec!["inner".to_owned()],
                            expansion: Some(ExpansionProposal::Inline(wf)),
                        })
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod variable_latency_and_hostile_mode {
            use symbiote_atlas::{InMemoryPatternCatalog, fan_out_join, sequence};
            use symbiote_context::{Context, ContextStore};
            use symbiote_kernel::{CapabilityId, Fact, SessionId};
            use symbiote_petri::GuardTag;
            use symbiote_runtime::{
                Coordinator, DeterministicEnv, EventLogStore, InMemoryEventLogStore, TickOutcome,
            };
            use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

            use super::*;
            use crate::fault::Percent;
            use crate::oracle::{
                check_step_invariants, check_store_parity, verify_replay_confluence,
            };

            #[test]
            fn variable_latency_advances_proper_subset_and_eventually_drains_all_jobs() {
                let mut worker =
                    SimWorker::new(SimSeed(42), FaultProfile::clean()).with_variable_latency(true);
                for raw in 1u64..=6 {
                    let job = DispatchedJob {
                        job_id: JobId::try_new(raw).unwrap_or(JobId::const_new::<1>()),
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(
                            CapabilityId::const_new::<1>(),
                            Context::empty(),
                        ),
                        deadline_epoch_ms: None,
                    };
                    assert_eq!(worker.dispatch(job), Ok(()));
                }

                let mut saw_partial_wave = false;
                let mut completed = 0usize;
                for _ in 0..32 {
                    if !worker.has_pending_work() {
                        break;
                    }
                    let emitted = worker.step_delivery();
                    if emitted > 0 && emitted < 6 {
                        saw_partial_wave = true;
                    }
                    while let Some(rep) = worker.poll_report() {
                        if matches!(rep, WorkerReport::Succeeded { .. }) {
                            completed += 1;
                        }
                    }
                }
                assert!(saw_partial_wave, "expected at least one skewed partial-subset wave");
                assert_eq!(completed, 6);
                assert!(!worker.has_pending_work());
            }

            fn build_hostile_test_worker(seed: SimSeed) -> SimWorker {
                let mut worker = SimWorker::new(seed, FaultProfile::chaos())
                    .with_variable_latency(true)
                    .with_hostile_report_pct(Percent::HUNDRED);
                for (cap, label) in [
                    (CapabilityId::const_new::<1>(), "split"),
                    (CapabilityId::const_new::<2>(), "b1"),
                    (CapabilityId::const_new::<3>(), "b2"),
                    (CapabilityId::const_new::<4>(), "b3"),
                    (CapabilityId::const_new::<5>(), "join"),
                ] {
                    let _ = worker.register_capability(cap, CapabilityBehavior::ok(label));
                }
                worker
            }

            #[test]
            fn hostile_worker_reports_are_refused_without_corrupting_coordinator_or_confluence() {
                let wf = fan_out_join(
                    CapabilityId::const_new::<1>(),
                    vec![
                        CapabilityId::const_new::<2>(),
                        CapabilityId::const_new::<3>(),
                        CapabilityId::const_new::<4>(),
                    ],
                    CapabilityId::const_new::<5>(),
                )
                .ok();
                let init = Context::try_new(vec!["root".to_owned()]).ok();
                let checked = wf.zip(init).map(|(wf, init)| {
                    let capacity = Capacity::const_new::<4>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        build_hostile_test_worker(SimSeed(99)),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(capacity, CausalFifoRanker),
                        ContextStore::new(),
                    );
                    assert!(
                        coord
                            .start_session(
                                SessionId::const_new::<1>(),
                                wf,
                                init,
                                GuardTag::const_new::<1>(),
                            )
                            .is_ok()
                    );

                    let mut refused = 0usize;
                    let mut completed_ctx = Vec::new();
                    for _ in 0..512 {
                        match coord.tick() {
                            Ok(TickOutcome::Completed(tokens)) => {
                                completed_ctx = tokens
                                    .first()
                                    .and_then(|tok| coord.contexts().get(*tok.data()))
                                    .map_or_default(|c| c.items().to_vec());
                                break;
                            }
                            Ok(TickOutcome::Progressed(accepted)) => {
                                if let Fact::RetryEvidenceRecorded { job, .. } = accepted.payload()
                                    && let Ok(retried) = coord.retry_job(*job, accepted.id())
                                    && let Fact::JobRetried { superseded, .. } = retried.payload()
                                {
                                    coord.worker_mut().notify_job_retried(*superseded);
                                }
                            }
                            Ok(TickOutcome::ReportRefused { .. }) => {
                                refused += 1;
                            }
                            Ok(TickOutcome::Blocked { .. }) => {
                                let _ = coord.worker_mut().step_delivery();
                            }
                            other => {
                                assert!(other.is_ok(), "unexpected tick outcome: {other:?}");
                                break;
                            }
                        }
                        assert_eq!(check_step_invariants(&coord.view(), capacity), Ok(()));
                        assert_eq!(check_store_parity(&coord.view(), coord.store()), Ok(()));
                    }

                    assert_eq!(
                        completed_ctx,
                        vec![
                            "root".to_owned(),
                            "split".to_owned(),
                            "b1".to_owned(),
                            "b2".to_owned(),
                            "b3".to_owned(),
                            "join".to_owned(),
                        ]
                    );
                    assert!(refused > 0, "expected hostile probes to trigger ReportRefused");
                    assert!(coord.worker().hostile_reports_injected() > 0);
                    let snap = coord.store().load_snapshot();
                    assert!(snap.is_ok());
                    if let Ok(snapshot) = snap {
                        assert_eq!(snapshot.rejected.len(), refused);
                        assert!(verify_replay_confluence(&snapshot, 77, 16).is_ok());
                    }
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn in_doubt_retries_exercise_explicit_policy_evidence_across_seeds() {
                let mut explicit_total = 0usize;
                for seed in 1u64..=32 {
                    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
                    let init = Context::try_new(vec!["a".to_owned()]).ok();
                    if let (Some(wf), Some(init)) = (wf, init) {
                        let profile = FaultProfile::try_from_raw(0, 100, 0, 0, 0)
                            .unwrap_or_else(|_| FaultProfile::chaos());
                        let worker = SimWorker::new(SimSeed(seed), profile);
                        let mut coord = Coordinator::new(
                            InMemoryEventLogStore::new(),
                            InMemoryPatternCatalog::new(),
                            worker,
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                            ContextStore::new(),
                        );
                        drop(coord.start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            init,
                            GuardTag::const_new::<1>(),
                        ));
                        for _ in 0..32 {
                            match coord.tick() {
                                Ok(TickOutcome::Completed(_)) => break,
                                Ok(TickOutcome::Progressed(ev)) => {
                                    if let Fact::RetryEvidenceRecorded { job, .. } = ev.payload()
                                        && let Ok(r) = coord.retry_job(*job, ev.id())
                                        && let Fact::JobRetried { superseded, .. } = r.payload()
                                    {
                                        coord.worker_mut().notify_job_retried(*superseded);
                                    }
                                }
                                Ok(TickOutcome::Blocked { .. }) => {
                                    let _ = coord.worker_mut().step_delivery();
                                }
                                _ => {}
                            }
                        }
                        explicit_total += coord.worker().explicit_policy_retries();
                    }
                }
                assert!(explicit_total > 0, "expected explicit_policy retry evidence to fire");
            }

            #[test]
            fn durable_poll_retains_unacknowledged_report_and_tracks_ownership() {
                let mut worker = SimWorker::new(SimSeed(7), FaultProfile::clean());
                let j1 = JobId::const_new::<1>();
                let other = JobId::const_new::<99>();

                assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Unknown);
                assert_eq!(worker.poll_durable_report(), None);
                worker.acknowledge_report(j1);

                assert_eq!(worker.dispatch(dispatched(1, 1, 1)), Ok(()));
                assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);
                assert_eq!(worker.job_ownership(other), WorkerJobOwnership::Unknown);
                assert_eq!(worker.step_delivery(), 1);

                let started = WorkerReport::Started { job: j1 };
                assert_eq!(worker.poll_durable_report(), Some(started.clone()));
                assert_eq!(worker.poll_durable_report(), Some(started.clone()));
                worker.acknowledge_report(other);
                assert_eq!(worker.poll_durable_report(), Some(started));
                worker.acknowledge_report(j1);
                assert_eq!(worker.step_delivery(), 1);

                let succeeded = worker.poll_durable_report();
                assert!(
                    matches!(succeeded, Some(WorkerReport::Succeeded { job, .. }) if job == j1)
                );
                assert!(worker.has_pending_work());
                assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);
                assert_eq!(worker.poll_durable_report(), succeeded);
                assert_eq!(worker.poll_report(), succeeded);
                assert!(!worker.has_pending_work());
                assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Unknown);
                assert_eq!(worker.poll_durable_report(), None);
            }

            #[test]
            fn honors_single_send_cancel_on_dispatched_and_reconciled_in_doubt_jobs() {
                let j1 = JobId::const_new::<1>();

                // Direct SimWorker: one send_cancel while Dispatched cancels after Started.
                let mut direct = SimWorker::new(SimSeed(41), FaultProfile::clean())
                    .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
                assert_eq!(direct.dispatch(dispatched(1, 1, 1)), Ok(()));
                direct.send_cancel(j1);
                assert_eq!(direct.step_delivery(), 1);
                assert_eq!(direct.poll_report(), Some(WorkerReport::Started { job: j1 }));
                assert_eq!(direct.step_delivery(), 3);
                assert_eq!(direct.observed_cancel_races(), 1);
                assert_eq!(
                    direct.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: j1 })
                );
                assert!(
                    matches!(direct.poll_report(), Some(WorkerReport::Succeeded { job, .. }) if job == j1)
                );
                assert_eq!(
                    direct.poll_report(),
                    Some(WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled })
                );

                // InDoubt job that reconciles back to Running also honors earlier send_cancel.
                let mut profile = FaultProfile::clean();
                profile.in_doubt_pct = Percent::HUNDRED;
                let mut in_doubt_worker = None;
                for seed in 1u64..=32 {
                    let mut candidate = SimWorker::new(SimSeed(seed), profile)
                        .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
                    assert_eq!(candidate.dispatch(dispatched(1, 1, 1)), Ok(()));
                    candidate.send_cancel(j1);
                    assert_eq!(candidate.step_delivery(), 1);
                    assert_eq!(candidate.poll_report(), Some(WorkerReport::InDoubt { job: j1 }));
                    assert_eq!(candidate.step_delivery(), 1);
                    if candidate.poll_report() == Some(WorkerReport::Reconciled { job: j1 }) {
                        in_doubt_worker = Some(candidate);
                        break;
                    }
                }
                assert!(in_doubt_worker.is_some());
                if let Some(mut reconciled) = in_doubt_worker {
                    assert_eq!(reconciled.step_delivery(), 3);
                    assert_eq!(reconciled.observed_cancel_races(), 1);
                    assert_eq!(
                        reconciled.poll_report(),
                        Some(WorkerReport::CancelAcknowledged { job: j1 })
                    );
                }
            }

            #[test]
            fn honors_recovered_submitted_cancel_under_always_ack_first() {
                let j1 = JobId::const_new::<1>();
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
                let checked = wf.and_then(|wf| {
                    let tag = GuardTag::const_new::<1>();
                    let worker = SimWorker::new(SimSeed(42), FaultProfile::clean())
                        .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
                    let mut before = symbiote_runtime::Coordinator::new(
                        symbiote_runtime::InMemoryEventLogStore::new(),
                        symbiote_atlas::InMemoryPatternCatalog::new(),
                        worker,
                        symbiote_runtime::DeterministicEnv::new(),
                        symbiote_scheduler::SchedulerPolicy::new(
                            symbiote_scheduler::Capacity::const_new::<1>(),
                            symbiote_scheduler::CausalFifoRanker,
                        ),
                        symbiote_context::ContextStore::new(),
                    );
                    before
                        .start_session(
                            symbiote_kernel::SessionId::const_new::<42>(),
                            wf,
                            Context::empty(),
                            tag,
                        )
                        .ok()?;
                    assert_eq!(
                        before.tick().map(|o| o.kind()),
                        Ok(symbiote_runtime::TickKind::Progressed)
                    );
                    assert_eq!(
                        before.tick().map(|o| o.kind()),
                        Ok(symbiote_runtime::TickKind::Progressed)
                    );
                    assert_eq!(
                        before.view().job(j1).map(|r| r.phase),
                        Some(symbiote_kernel::JobPhase::Submitted)
                    );
                    let retained_before_cancel = before.worker().clone();
                    before.request_cancel(j1).ok()?;

                    let mut recovered = symbiote_runtime::Coordinator::recover(
                        before.store().clone(),
                        symbiote_atlas::InMemoryPatternCatalog::new(),
                        retained_before_cancel,
                        symbiote_runtime::DeterministicEnv::new(),
                        symbiote_scheduler::SchedulerPolicy::new(
                            symbiote_scheduler::Capacity::const_new::<1>(),
                            symbiote_scheduler::CausalFifoRanker,
                        ),
                        before.contexts().clone(),
                    )
                    .ok()?;

                    assert_eq!(recovered.worker_mut().step_delivery(), 1);
                    assert_eq!(
                        recovered.tick().map(|o| o.kind()),
                        Ok(symbiote_runtime::TickKind::Progressed)
                    );
                    assert_eq!(recovered.worker_mut().step_delivery(), 3);
                    assert_eq!(
                        recovered.tick().map(|o| o.kind()),
                        Ok(symbiote_runtime::TickKind::Progressed)
                    );
                    assert_eq!(
                        recovered.view().job(j1).map(|r| r.phase),
                        Some(symbiote_kernel::JobPhase::CancelObserved)
                    );
                    assert_eq!(
                        recovered.tick().map(|o| o.kind()),
                        Ok(symbiote_runtime::TickKind::ReportRefused)
                    );
                    assert_eq!(
                        recovered.tick().map(|o| o.kind()),
                        Ok(symbiote_runtime::TickKind::Progressed)
                    );
                    assert_eq!(
                        recovered.view().job(j1).map(|r| r.phase),
                        Some(symbiote_kernel::JobPhase::Cancelled)
                    );
                    Some(())
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn send_cancel_transitions_awaiting_retry_to_reconciled_cancel_race() {
                let cap = CapabilityId::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let mut worker = SimWorker::new(SimSeed(1), FaultProfile::clean())
                    .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
                worker.register_capability(cap, CapabilityBehavior::ok("r").isolated());
                let dispatched = DispatchedJob {
                    job_id: j1,
                    scope: symbiote_kernel::ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(cap, Context::empty()),
                    deadline_epoch_ms: None,
                };
                assert_eq!(worker.dispatch(dispatched), Ok(()));
                worker.in_flight[0].phase = crate::worker::InFlightPhase::AwaitingRetry;
                assert_eq!(worker.step_delivery(), 0);

                // Cancelling an AwaitingRetry job must reconcile and finish cancel instead of stranding.
                worker.send_cancel(j1);
                assert_eq!(worker.step_delivery(), 1);
                assert_eq!(worker.poll_report(), Some(WorkerReport::Reconciled { job: j1 }));
                assert_eq!(worker.step_delivery(), 3);
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: j1 })
                );
                let _stale_success = worker.poll_report();
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled })
                );
            }

            #[test]
            fn binds_session_once_and_rejects_mismatches() {
                let b_a = symbiote_runtime::SessionBinding::new(
                    symbiote_kernel::SessionId::const_new::<41>(),
                    symbiote_runtime::SessionOriginDigest::from_bytes(b"sim-a"),
                );
                let b_b = symbiote_runtime::SessionBinding::new(
                    symbiote_kernel::SessionId::const_new::<42>(),
                    symbiote_runtime::SessionOriginDigest::from_bytes(b"sim-b"),
                );
                let mut worker = SimWorker::new(SimSeed(7), FaultProfile::clean());
                assert_eq!(worker.session_binding(), None);
                assert_eq!(worker.bind_session(b_a), Ok(()));
                assert_eq!(worker.session_binding(), Some(b_a));
                assert_eq!(worker.bind_session(b_a), Ok(()));
                assert_eq!(
                    worker.bind_session(b_b),
                    Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
                );
                assert_eq!(worker.session_binding(), Some(b_a));

                // Dirty unbound worker holding dispatched work fails closed on bind_session.
                let mut dirty = SimWorker::new(SimSeed(8), FaultProfile::clean());
                assert_eq!(dirty.dispatch(dispatched(1, 1, 1)), Ok(()));
                assert_eq!(
                    dirty.bind_session(b_a),
                    Err(symbiote_runtime::WorkerSessionError::DirtyUnbound)
                );
                assert_eq!(dirty.session_binding(), None);
            }

            #[test]
            fn rejects_unsolicited_bare_cancel_ack_under_seed_zero_and_completes_genuine_success() {
                use symbiote_atlas::InMemoryPatternCatalog;
                use symbiote_kernel::{JobPhase, SessionId};
                use symbiote_runtime::{
                    Coordinator, DeterministicEnv, InMemoryEventLogStore, TickKind,
                };
                use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

                let checked = (|| -> Option<()> {
                    let cap = CapabilityId::const_new::<1>();
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let wf = sequence(vec![cap]).ok()?;
                    let worker = SimWorker::new(SimSeed(0), FaultProfile::clean())
                        .with_hostile_report_pct(Percent::HUNDRED);
                    assert!(worker.requires_cancel_token());

                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<String>::new(),
                    );
                    drop(
                        coord
                            .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                            .ok()?,
                    );
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    // First wave: hostile premature probe refused, then Started accepted.
                    let wave1 = coord.worker_mut().step_delivery();
                    assert!(wave1 >= 2);
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Running));

                    // Second wave queues an unsolicited bare CancelAcknowledged, genuine Succeeded,
                    // and a stale report; request_cancel BEFORE polling that wave.
                    let wave2 = coord.worker_mut().step_delivery();
                    assert!(wave2 >= 2);
                    drop(coord.request_cancel(j1).ok()?);

                    // Unsolicited bare CancelAcknowledged MUST be refused (never CancelObserved),
                    // allowing the genuine Succeeded report to win and complete the Session.
                    let mut saw_refusal = false;
                    let mut saw_succeeded = false;
                    for _ in 0..8 {
                        match coord.tick().ok()?.kind() {
                            TickKind::ReportRefused => saw_refusal = true,
                            TickKind::Progressed => {
                                if coord.view().job(j1).map(|r| r.phase)
                                    == Some(JobPhase::Succeeded)
                                {
                                    saw_succeeded = true;
                                }
                            }
                            TickKind::Completed => break,
                            _ => return None,
                        }
                    }
                    assert!(saw_refusal);
                    assert!(saw_succeeded);
                    assert_eq!(coord.view().job(j1).map(|r| r.phase), Some(JobPhase::Succeeded));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod worker_port {
            use symbiote_event_log::EventId;

            use super::*;

            mod requires_cancel_token {
                use super::*;

                #[test]
                fn always_requires_authentic_cancel_tokens() {
                    let worker = SimWorker::new(SimSeed(1), FaultProfile::clean());
                    assert!(worker.requires_cancel_token());
                }
            }

            mod send_cancel_with_token {
                use super::*;

                #[test]
                fn echoes_exact_cancel_event_token_in_ack_first_and_success_first_races() {
                    let checked = EventId::try_new(1, 77).ok().map(|cancel_event| {
                        let job_id = JobId::const_new::<1>();

                        // 1. AlwaysAckFirst emits CancelAcknowledgedWithToken before stale Succeeded.
                        let mut ack_first = SimWorker::new(SimSeed(5), FaultProfile::clean())
                            .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
                        assert_eq!(ack_first.dispatch(dispatched(1, 1, 1)), Ok(()));
                        ack_first.send_cancel_with_token(job_id, cancel_event);
                        assert_eq!(ack_first.step_delivery(), 1);
                        assert_eq!(
                            ack_first.poll_report(),
                            Some(WorkerReport::Started { job: job_id })
                        );
                        assert_eq!(ack_first.step_delivery(), 3);
                        assert_eq!(
                            ack_first.poll_report(),
                            Some(WorkerReport::CancelAcknowledgedWithToken {
                                job: job_id,
                                cancel_event,
                            })
                        );
                        assert!(matches!(
                            ack_first.poll_report(),
                            Some(WorkerReport::Succeeded { job, .. }) if job == job_id
                        ));
                        assert_eq!(
                            ack_first.poll_report(),
                            Some(WorkerReport::Failed {
                                job: job_id,
                                reason: FailureKind::Cancelled,
                            })
                        );

                        // 2. AlwaysSuccessFirst emits Succeeded then CancelAcknowledgedWithToken.
                        let mut succ_first = SimWorker::new(SimSeed(6), FaultProfile::clean())
                            .with_cancel_race_mode(CancelRaceMode::AlwaysSuccessFirst);
                        assert_eq!(succ_first.dispatch(dispatched(1, 1, 1)), Ok(()));
                        assert_eq!(succ_first.step_delivery(), 1);
                        assert_eq!(
                            succ_first.poll_report(),
                            Some(WorkerReport::Started { job: job_id })
                        );
                        succ_first.send_cancel_with_token(job_id, cancel_event);
                        assert_eq!(succ_first.step_delivery(), 2);
                        assert!(matches!(
                            succ_first.poll_report(),
                            Some(WorkerReport::Succeeded { job, .. }) if job == job_id
                        ));
                        assert_eq!(
                            succ_first.poll_report(),
                            Some(WorkerReport::CancelAcknowledgedWithToken {
                                job: job_id,
                                cancel_event,
                            })
                        );
                    });
                    assert_eq!(checked, Some(()));
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{CapabilityId, JobId, ROOT_SCOPE_ID};
    use symbiote_petri::{GuardTag, TransitionId};
    use symbiote_runtime::{DispatchedJob, WorkerJobOwnership, WorkerPort, WorkerReport};

    use super::{CancelRaceMode, CapabilityBehavior, SimWorker};
    use crate::fault::FaultProfile;
    use crate::rng::SimSeed;

    mod sim_worker {
        use super::*;

        mod register_context_outcome {
            use super::*;

            proptest! {
                #[test]
                fn selects_matching_marker_or_conflict_sentinel(
                    has_alpha in any::<bool>(),
                    has_beta in any::<bool>(),
                    tag_a_raw in 2u16..=500,
                    tag_b_raw in 501u16..=1000,
                ) {
                    if let (Ok(tag_a), Ok(tag_b)) = (
                        GuardTag::try_new(tag_a_raw),
                        GuardTag::try_new(tag_b_raw),
                    ) {
                        let cap = CapabilityId::const_new::<7>();
                        let mut worker = SimWorker::new(SimSeed(9), FaultProfile::clean());
                        let _ = worker
                            .register_capability(cap, CapabilityBehavior::ok("step"))
                            .register_context_outcome(cap, "alpha", tag_a)
                            .register_context_outcome(cap, "beta", tag_b);

                        let mut items = Vec::new();
                        if has_alpha {
                            items.push("alpha".to_owned());
                        }
                        if has_beta {
                            items.push("beta".to_owned());
                        }
                        let ctx = Context::try_new(items).unwrap_or_default();
                        let job = DispatchedJob {
                            job_id: JobId::const_new::<1>(),
                            scope: ROOT_SCOPE_ID,
                            transition: TransitionId::const_new::<1>(),
                            input: EffectiveInput::new(cap, ctx),
                            deadline_epoch_ms: None,
                        };
                        prop_assert_eq!(worker.dispatch(job), Ok(()));
                        let _ = worker.step_delivery();
                        drop(worker.poll_report());
                        let _ = worker.step_delivery();
                        let expected = match (has_alpha, has_beta) {
                            (true, true) => GuardTag::const_new::<1024>(),
                            (true, false) => tag_a,
                            (false, true) => tag_b,
                            (false, false) => GuardTag::const_new::<1>(),
                        };
                        prop_assert_eq!(
                            worker.poll_report(),
                            Some(WorkerReport::Succeeded {
                                job: JobId::const_new::<1>(),
                                outcome: expected,
                                context_delta: vec!["step".to_owned()],
                                expansion: None,
                            })
                        );
                    }
                }
            }
        }

        mod register_scope_expansion {
            use symbiote_atlas::sequence;
            use symbiote_kernel::ScopeInstanceId;
            use symbiote_runtime::ExpansionProposal;

            use super::*;

            proptest! {
                #[test]
                fn emits_expansion_for_each_distinct_scope_exactly_once(
                    scope_a_raw in 1u64..=100,
                    scope_b_raw in 1u64..=100,
                ) {
                    if let (Ok(scope_a), Ok(scope_b), Ok(wf)) = (
                        ScopeInstanceId::try_new(scope_a_raw),
                        ScopeInstanceId::try_new(scope_b_raw),
                        sequence(vec![CapabilityId::const_new::<9>()]),
                    ) {
                        let cap = CapabilityId::const_new::<6>();
                        let mut worker = SimWorker::new(SimSeed(5), FaultProfile::clean());
                        let _ = worker
                            .register_capability(cap, CapabilityBehavior::ok("inner"))
                            .register_scope_expansion(cap, ExpansionProposal::Inline(wf.clone()));

                        let first = DispatchedJob {
                            job_id: JobId::const_new::<1>(),
                            scope: scope_a,
                            transition: TransitionId::const_new::<1>(),
                            input: EffectiveInput::new(cap, Context::empty()),
                            deadline_epoch_ms: None,
                        };
                        let second = DispatchedJob {
                            job_id: JobId::const_new::<2>(),
                            scope: scope_b,
                            transition: TransitionId::const_new::<1>(),
                            input: EffectiveInput::new(cap, Context::empty()),
                            deadline_epoch_ms: None,
                        };
                        prop_assert_eq!(worker.dispatch(first), Ok(()));
                        prop_assert_eq!(worker.dispatch(second), Ok(()));
                        let _ = worker.step_delivery();
                        drop(worker.poll_report());
                        drop(worker.poll_report());
                        let _ = worker.step_delivery();

                        let first_rep = worker.poll_report();
                        let second_rep = worker.poll_report();
                        let first_expanded = matches!(
                            first_rep,
                            Some(WorkerReport::Succeeded { expansion: Some(_), .. })
                        );
                        let second_expanded = matches!(
                            second_rep,
                            Some(WorkerReport::Succeeded { expansion: Some(_), .. })
                        );
                        prop_assert!(first_expanded);
                        prop_assert_eq!(second_expanded, scope_a != scope_b);
                    }
                }
            }
        }

        proptest! {
            #[test]
            fn produces_identical_report_stream_for_identical_seed(
                seed in any::<u64>(),
                job_count in 1u64..=6,
                variable_latency in any::<bool>(),
                hostile_pct in crate::fault::arb_percent_bimodal(),
            ) {
                let run_once = |s: u64| {
                    let mut worker = SimWorker::new(SimSeed(s), FaultProfile::chaos())
                        .with_variable_latency(variable_latency)
                        .with_hostile_report_pct(hostile_pct);
                    for id in 1..=job_count {
                        let job = DispatchedJob {
                            job_id: JobId::try_new(id).unwrap_or(JobId::const_new::<1>()),
                            scope: ROOT_SCOPE_ID,
                            transition: TransitionId::const_new::<1>(),
                            input: EffectiveInput::new(
                                CapabilityId::const_new::<1>(),
                                Context::empty(),
                            ),
                            deadline_epoch_ms: None,
                        };
                        drop(worker.dispatch(job));
                    }
                    let mut reports = Vec::new();
                    for _ in 0..8 {
                        let _ = worker.step_delivery();
                        while let Some(rep) = worker.poll_report() {
                            reports.push(rep);
                        }
                    }
                    reports
                };
                prop_assert_eq!(run_once(seed), run_once(seed));
            }

            #[test]
            fn durable_poll_redelivers_until_acknowledged_for_any_job_id(raw_job in 1u64..=10_000) {
                if let Ok(job_id) = JobId::try_new(raw_job) {
                    let mut worker = SimWorker::new(SimSeed(raw_job), FaultProfile::clean());
                    let job = DispatchedJob {
                        job_id,
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(
                            CapabilityId::const_new::<1>(),
                            Context::empty(),
                        ),
                        deadline_epoch_ms: None,
                    };
                    prop_assert_eq!(worker.job_ownership(job_id), WorkerJobOwnership::Unknown);
                    prop_assert_eq!(worker.dispatch(job), Ok(()));
                    prop_assert_eq!(worker.job_ownership(job_id), WorkerJobOwnership::Owned);
                    let _ = worker.step_delivery();
                    let started = worker.poll_durable_report();
                    prop_assert_eq!(started.clone(), Some(WorkerReport::Started { job: job_id }));
                    prop_assert_eq!(worker.poll_durable_report(), started);
                    worker.acknowledge_report(job_id);
                    let _ = worker.step_delivery();
                    let terminal = worker.poll_durable_report();
                    prop_assert!(terminal.is_some());
                    prop_assert_eq!(worker.poll_durable_report(), terminal);
                    prop_assert!(worker.has_pending_work());
                    prop_assert_eq!(worker.job_ownership(job_id), WorkerJobOwnership::Owned);
                    worker.acknowledge_report(job_id);
                    prop_assert!(!worker.has_pending_work());
                    prop_assert_eq!(worker.job_ownership(job_id), WorkerJobOwnership::Unknown);
                }
            }

            #[test]
            fn dispatched_send_cancel_always_honors_ack_first_after_started(
                seed in any::<u64>(),
                raw_job in 1u64..=10_000,
            ) {
                if let Ok(job_id) = JobId::try_new(raw_job) {
                    let mut worker = SimWorker::new(SimSeed(seed), FaultProfile::clean())
                        .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
                    let job = DispatchedJob {
                        job_id,
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(
                            CapabilityId::const_new::<1>(),
                            Context::empty(),
                        ),
                        deadline_epoch_ms: None,
                    };
                    prop_assert_eq!(worker.dispatch(job), Ok(()));
                    worker.send_cancel(job_id);
                    prop_assert_eq!(worker.step_delivery(), 1);
                    prop_assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: job_id }));
                    prop_assert_eq!(worker.step_delivery(), 3);
                    prop_assert_eq!(worker.observed_cancel_races(), 1);
                    prop_assert_eq!(
                        worker.poll_report(),
                        Some(WorkerReport::CancelAcknowledged { job: job_id })
                    );
                    let saw_stale_success = matches!(
                        worker.poll_report(),
                        Some(WorkerReport::Succeeded { job, .. }) if job == job_id
                    );
                    prop_assert!(saw_stale_success);
                    prop_assert_eq!(
                        worker.poll_report(),
                        Some(WorkerReport::Failed {
                            job: job_id,
                            reason: symbiote_kernel::FailureKind::Cancelled,
                        })
                    );
                }
            }

            #[test]
            fn enforces_write_once_session_binding(
                seed in any::<u64>(),
                sid_a_raw in 1u64..=10_000,
                sid_b_raw in 1u64..=10_000,
                digest_a in any::<u128>(),
                digest_b in any::<u128>(),
            ) {
                if let (Ok(sid_a), Ok(sid_b)) = (
                    symbiote_kernel::SessionId::try_new(sid_a_raw),
                    symbiote_kernel::SessionId::try_new(sid_b_raw),
                ) {
                    let b_a = symbiote_runtime::SessionBinding::new(
                        sid_a,
                        symbiote_runtime::SessionOriginDigest::from_u128(digest_a),
                    );
                    let b_b = symbiote_runtime::SessionBinding::new(
                        sid_b,
                        symbiote_runtime::SessionOriginDigest::from_u128(digest_b),
                    );
                    let mut worker = SimWorker::new(SimSeed(seed), FaultProfile::clean());
                    prop_assert_eq!(worker.session_binding(), None);
                    prop_assert_eq!(worker.bind_session(b_a), Ok(()));
                    prop_assert_eq!(worker.session_binding(), Some(b_a));
                    prop_assert_eq!(worker.bind_session(b_a), Ok(()));
                    prop_assert_eq!(
                        worker.bind_session(b_b),
                        if b_a == b_b {
                            Ok(())
                        } else {
                            Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
                        }
                    );
                    prop_assert_eq!(worker.session_binding(), Some(b_a));
                }
            }
        }

        mod worker_port {
            use symbiote_event_log::EventId;

            use super::*;

            mod requires_cancel_token {
                use super::*;

                proptest! {
                    #[test]
                    fn always_returns_true_for_any_seed(seed in any::<u64>()) {
                        let worker = SimWorker::new(SimSeed(seed), FaultProfile::clean());
                        prop_assert!(worker.requires_cancel_token());
                    }
                }
            }

            mod send_cancel_with_token {
                use super::*;

                proptest! {
                    #[test]
                    fn echoes_exact_cancel_event_token_for_any_job_and_race_mode(
                        seed in any::<u64>(),
                        raw_job in 1u64..=10_000,
                        producer in 1u16..=64,
                        seq in 1u64..=10_000,
                        ack_first in any::<bool>(),
                    ) {
                        if let (Ok(job_id), Ok(cancel_event)) =
                            (JobId::try_new(raw_job), EventId::try_new(producer, seq))
                        {
                            let mode = if ack_first {
                                CancelRaceMode::AlwaysAckFirst
                            } else {
                                CancelRaceMode::AlwaysSuccessFirst
                            };
                            let mut worker = SimWorker::new(SimSeed(seed), FaultProfile::clean())
                                .with_cancel_race_mode(mode);
                            let job = DispatchedJob {
                                job_id,
                                scope: ROOT_SCOPE_ID,
                                transition: TransitionId::const_new::<1>(),
                                input: EffectiveInput::new(
                                    CapabilityId::const_new::<1>(),
                                    Context::empty(),
                                ),
                                deadline_epoch_ms: None,
                            };
                            prop_assert_eq!(worker.dispatch(job), Ok(()));
                            worker.send_cancel_with_token(job_id, cancel_event);
                            prop_assert_eq!(worker.step_delivery(), 1);
                            prop_assert_eq!(
                                worker.poll_report(),
                                Some(WorkerReport::Started { job: job_id })
                            );
                            let expected_ack = WorkerReport::CancelAcknowledgedWithToken {
                                job: job_id,
                                cancel_event,
                            };
                            if ack_first {
                                prop_assert_eq!(worker.step_delivery(), 3);
                                prop_assert_eq!(worker.poll_report(), Some(expected_ack));
                                let saw_stale = matches!(
                                    worker.poll_report(),
                                    Some(WorkerReport::Succeeded { job, .. }) if job == job_id
                                );
                                prop_assert!(saw_stale);
                                prop_assert_eq!(
                                    worker.poll_report(),
                                    Some(WorkerReport::Failed {
                                        job: job_id,
                                        reason: symbiote_kernel::FailureKind::Cancelled,
                                    })
                                );
                            } else {
                                prop_assert_eq!(worker.step_delivery(), 2);
                                let saw_succ = matches!(
                                    worker.poll_report(),
                                    Some(WorkerReport::Succeeded { job, .. }) if job == job_id
                                );
                                prop_assert!(saw_succ);
                                prop_assert_eq!(worker.poll_report(), Some(expected_ack));
                            }
                        }
                    }
                }
            }
        }
    }
}
