//! Coordinator execution loop, budget stop handling, and in-memory plan runner.

use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use symbiote_adapter_cli::{
    MAX_STOPPING_KILL_ATTEMPTS, POST_EXIT_STREAM_DRAIN_GRACE_MS, ProcessSpawner, UnconfirmedStop,
    WorkerProgressTelemetry,
};
use symbiote_context::{Context, ContextStore};
use symbiote_event_log::{Accepted, EventId};
use symbiote_kernel::{
    CapabilityId, ExecutionView, Fact, FailureKind, JobId, JobPhase, ROOT_SCOPE_ID,
    RetrySafetyEvidence, RetryWitnessId, SessionId,
};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_plan::{CompiledPlan, TaskBinding};
use symbiote_runtime::{
    ArtifactStore, ContextStoreSink, Coordinator, DeterministicEnv, DrainWaitKind, EventLogStore,
    InMemoryArtifactStore, InMemoryEventLogStore, NoopContextSink, RuntimeError, TempIdPort,
    TickMode, TickOutcome,
};
use symbiote_scheduler::{
    Capacity, CausalFifoRanker, SchedulerPolicy, SessionDisposition, plan_submissions,
};

use crate::cli::{
    CatalogMode, MaxBlockedPolls, MaxTicks, OutputFormat, PollIntervalMs, RunPlanOptions,
    TaskTimeout,
};
use crate::provenance::{
    DurableProvenanceIndex, GitCommitOid, WorktreeCommitProvenance, WorktreeCommitSpan,
    load_worktree_commit_span, probe_git_head_oid, record_worktree_commit_provenance,
};
use crate::session::{
    AppError, BudgetStopResumability, HaltKind, InterruptResumability, ScopeRollupList,
    build_starter_catalog, checked_context, checked_event_count, derive_final_context,
    starter_catalog_ids, store_err_to_app,
};

use super::gate_worker::{PlanGateWorkerPort, StopNotice};
use super::ndjson::{
    WorkerTelemetryEvent, format_completed_ndjson, format_fact_progress_ndjson,
    format_halted_ndjson, format_in_doubt_halted_ndjson, format_interrupted_ndjson,
    format_plan_fact_progress_ndjson, format_report_dropped_ndjson, format_report_refused_ndjson,
    format_steering_applied_ndjson, format_task_soft_limit_ndjson, format_worker_stop_unconfirmed,
    format_worker_telemetry_ndjson,
};
use super::retry::{FailedStep, RetryQueue};
use super::routing::compiled_binding_for_job;
use super::types::{
    BlockedPollCount, CompiledStepSummary, InDoubtJobList, InDoubtJobSummary,
    MAX_TOTAL_BLOCKED_POLLS, PlanRunSummary,
};

pub(super) struct PlanLoopParams<'a> {
    pub(super) options: &'a RunPlanOptions,
    pub(super) compiled: &'a CompiledPlan,
    pub(super) steps: &'a [CompiledStepSummary],
    pub(super) effective_capacity: Capacity,
    pub(super) max_ticks: MaxTicks,
    pub(super) poll_ms: PollIntervalMs,
    pub(super) max_blocked_polls: MaxBlockedPolls,
}

pub(super) struct WorktreeProvenanceTracker<'a> {
    state_dir: &'a Path,
    artifacts: &'a mut dyn ArtifactStore,
    workdirs_by_transition: BTreeMap<TransitionId, &'a Path>,
    active_starts: BTreeMap<JobId, GitCommitOid>,
    /// Jobs of an earlier run. Nothing confirms that their programs have stopped.
    reloaded: BTreeSet<JobId>,
    pending_start: Option<(JobId, GitCommitOid)>,
}

impl<'a> WorktreeProvenanceTracker<'a> {
    pub(super) fn new(
        state_dir: &'a Path,
        artifacts: &'a mut dyn ArtifactStore,
        steps: &'a [CompiledStepSummary],
        active_starts: BTreeMap<JobId, GitCommitOid>,
    ) -> Self {
        let mut workdirs_by_transition = BTreeMap::new();
        for step in steps {
            if let CompiledStepSummary::Task { transition_id, working_dir, .. } = step {
                let _ =
                    workdirs_by_transition.insert(*transition_id, Path::new(working_dir.as_str()));
            }
        }
        let reloaded = active_starts.keys().copied().collect();
        Self {
            state_dir,
            artifacts,
            workdirs_by_transition,
            active_starts,
            reloaded,
            pending_start: None,
        }
    }

    fn workdir_for_job(&self, view: ExecutionView<'_>, job_id: JobId) -> Option<&'a Path> {
        let record = view.job(job_id)?;
        if record.scope != ROOT_SCOPE_ID {
            return None;
        }
        self.workdirs_by_transition.get(&record.transition).copied()
    }

    pub(super) fn prepare_for_tick(
        &mut self,
        view: ExecutionView<'_>,
        policy: SchedulerPolicy<CausalFifoRanker>,
        tick_mode: TickMode,
    ) {
        self.pending_start = None;
        if tick_mode != TickMode::Normal {
            return;
        }
        if let SessionDisposition::Selected(batch) = plan_submissions(&view, &policy) {
            let next_job = batch.as_slice()[0];
            if let Some(dir) = self.workdir_for_job(view, next_job)
                && let Some(oid) = probe_git_head_oid(dir)
            {
                self.pending_start = Some((next_job, oid));
            }
        }
    }

    pub(super) fn on_progressed_fact(
        &mut self,
        view: ExecutionView<'_>,
        fact: &Fact,
    ) -> Result<(), AppError> {
        match fact {
            Fact::JobSubmitted { job, .. } => {
                let start = self
                    .pending_start
                    .take()
                    .filter(|(pending_job, _)| *pending_job == *job)
                    .map(|(_, oid)| oid)
                    .or_else(|| self.workdir_for_job(view, *job).and_then(probe_git_head_oid));
                if let Some(start_commit) = start {
                    let span = WorktreeCommitSpan::started(start_commit.clone());
                    drop(record_worktree_commit_provenance(
                        self.state_dir,
                        self.artifacts,
                        *job,
                        &span,
                    )?);
                    drop(self.active_starts.insert(*job, start_commit));
                }
            }
            // An old program may still commit, so the span stays open.
            Fact::JobInDoubt { job, .. } if self.reloaded.contains(job) => {}
            Fact::JobSucceeded { job, .. }
            | Fact::JobFailed { job, .. }
            | Fact::JobCancelled { job, .. }
            | Fact::JobInDoubt { job, .. } => {
                if let Some((start_commit, end_commit)) = self
                    .active_starts
                    .remove(job)
                    .zip(self.workdir_for_job(view, *job).and_then(probe_git_head_oid))
                {
                    let span = WorktreeCommitSpan::completed(start_commit, end_commit);
                    drop(record_worktree_commit_provenance(
                        self.state_dir,
                        self.artifacts,
                        *job,
                        &span,
                    )?);
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn prepare_for_tick_opt(
        tracker: Option<&mut Self>,
        view: ExecutionView<'_>,
        policy: SchedulerPolicy<CausalFifoRanker>,
        tick_mode: TickMode,
    ) {
        if let Some(tracker) = tracker {
            tracker.prepare_for_tick(view, policy, tick_mode);
        }
    }

    pub(super) fn on_progressed_fact_opt(
        tracker: Option<&mut Self>,
        view: ExecutionView<'_>,
        fact: &Fact,
    ) -> Result<(), AppError> {
        if let Some(tracker) = tracker {
            tracker.on_progressed_fact(view, fact)?;
        }
        Ok(())
    }
}

pub(super) fn active_worktree_starts(
    provenance: &DurableProvenanceIndex,
    artifacts: &dyn ArtifactStore,
) -> BTreeMap<JobId, GitCommitOid> {
    let mut starts = BTreeMap::new();
    for (&job_id, digest) in provenance.index().worktree_commits() {
        if let WorktreeCommitProvenance::Resolved { span, .. } =
            load_worktree_commit_span(artifacts, digest)
            && !span.is_complete()
        {
            drop(starts.insert(job_id, span.start_commit));
        }
    }
    starts
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TerminalViewOutcome {
    Completed,
    Halted(HaltKind),
}

pub(super) fn classify_terminal_view(
    view: symbiote_kernel::ExecutionView<'_>,
) -> Option<TerminalViewOutcome> {
    let has_active_or_pending = view.admission_count() > 0
        || !view.created_jobs().is_empty()
        || !view.ready_atomic_transitions().is_empty()
        || !view.ready_composite_entries().is_empty()
        || !view.ready_composite_exits().is_empty()
        || !view.pending_expansions().is_empty();
    if has_active_or_pending {
        return None;
    }
    if !view.unmatched_guarded_tokens().is_empty() {
        Some(TerminalViewOutcome::Halted(HaltKind::Stuck))
    } else if view.is_root_exited() {
        // Every open-job, ready-transition, pending-expansion, and unmatched-guard
        // check above is empty, which implies `view.is_all_scopes_drained()`.
        Some(TerminalViewOutcome::Completed)
    } else {
        Some(TerminalViewOutcome::Halted(HaltKind::Idle))
    }
}

pub(super) struct AdmittedJobClassification {
    recoverable_in_doubt: Option<(JobId, Option<EventId>)>,
    external_in_doubt: Vec<InDoubtJobSummary>,
    in_flight_jobs: Vec<InDoubtJobSummary>,
}

/// A policy witness belongs to a reconciliation that must finish under operator control.
pub(crate) fn can_retry_automatically(
    view: ExecutionView<'_>,
    job: JobId,
    synthetic: bool,
) -> bool {
    view.current_retry_evidence(job).last().map_or(synthetic, |&id| {
        view.retry_evidence(job, id).is_some_and(|evidence| {
            evidence.kind() == symbiote_kernel::RetrySafetyKind::TypedSemantics
        })
    })
}

pub(super) fn classify_admitted_jobs(
    view: symbiote_kernel::ExecutionView<'_>,
    compiled: &CompiledPlan,
) -> AdmittedJobClassification {
    let mut job_ids = BTreeSet::new();
    for event in view.event_log().accepted() {
        match event.payload() {
            Fact::JobCreated { job, .. } => {
                let _ = job_ids.insert(*job);
            }
            Fact::JobRetried { replacement, .. } => {
                let _ = job_ids.insert(*replacement);
            }
            _ => {}
        }
    }

    let mut recoverable_in_doubt = None;
    let mut external_in_doubt = Vec::new();
    let mut in_flight_jobs = Vec::new();

    for (job_id, record) in job_ids.into_iter().filter_map(|id| view.job(id).map(|rec| (id, rec))) {
        if !record.phase().is_admitted() {
            continue;
        }
        let binding = compiled_binding_for_job(
            compiled,
            record.scope,
            record.transition,
            Some(record.capability),
        );
        if record.phase() == JobPhase::InDoubt {
            let is_synthetic = binding.is_some_and(|b| b.kind().is_synthetic());
            if !record.is_cancel_requested() && can_retry_automatically(view, job_id, is_synthetic)
            {
                let evidence = view.current_retry_evidence(job_id).last().copied();
                recoverable_in_doubt = recoverable_in_doubt.or(Some((job_id, evidence)));
            } else {
                external_in_doubt.push(InDoubtJobSummary {
                    job_id,
                    scope_id: record.scope,
                    transition_id: record.transition,
                    task_id: binding.and_then(TaskBinding::task_id).cloned(),
                });
            }
        } else {
            in_flight_jobs.push(InDoubtJobSummary {
                job_id,
                scope_id: record.scope,
                transition_id: record.transition,
                task_id: binding.and_then(TaskBinding::task_id).cloned(),
            });
        }
    }

    AdmittedJobClassification { recoverable_in_doubt, external_in_doubt, in_flight_jobs }
}

pub(super) fn unrecoverable_in_doubt_at_budget(
    view: symbiote_kernel::ExecutionView<'_>,
    compiled: &CompiledPlan,
    policy: SchedulerPolicy<CausalFifoRanker>,
) -> Option<InDoubtJobList> {
    if crate::status::classify_capacity_progress(view, policy)
        != crate::status::CapacityProgressState::BlockedByAdmitted
    {
        return None;
    }
    let admitted = classify_admitted_jobs(view, compiled);
    if admitted.recoverable_in_doubt.is_some() || !admitted.in_flight_jobs.is_empty() {
        return None;
    }
    Some(InDoubtJobList::from_proven_bounded(admitted.external_in_doubt))
}

pub(super) fn step_synthetic_in_doubt_recovery_dyn(
    coord: &mut dyn SyntheticInDoubtRecoveryOps,
    compiled: &CompiledPlan,
) -> Result<Option<Accepted<Fact>>, AppError> {
    let admitted = classify_admitted_jobs(coord.view(), compiled);
    let Some((job_id, existing_evidence)) = admitted.recoverable_in_doubt else {
        return Ok(None);
    };
    let res = if let Some(evidence_event) = existing_evidence {
        coord.retry_job(job_id, evidence_event)
    } else {
        let witness_id = RetryWitnessId::from(job_id);
        coord.record_retry_evidence(job_id, RetrySafetyEvidence::typed_semantics(witness_id))
    };
    res.map(Some).map_err(AppError::from)
}

#[derive(Clone, Copy)]
pub(super) enum BudgetTrigger {
    Tick(MaxTicks),
    BlockedPoll(MaxBlockedPolls),
}

impl BudgetTrigger {
    const fn into_error(self, resumability: BudgetStopResumability) -> AppError {
        match self {
            Self::Tick(limit) => AppError::TickBudgetExceeded { limit, resumability },
            Self::BlockedPoll(limit) => AppError::BlockedPollBudgetExceeded { limit, resumability },
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum LoopMode {
    Normal,
    Draining(BudgetTrigger),
}

mod budget_quiescence {
    use crate::session::BudgetStopResumability;

    verin::verus! {
        /// Sealed quiescence proof witness certifying durable persistence,
        /// zero in-flight `Job`s (`Submitted`, `Running`, `CancelObserved`),
        /// and zero `InDoubt` `Job`s that need reconciliation before admitting a
        /// resumable budget stop (`exit 3`).
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) struct QuiescenceProofWitness {
            _sealed: (),
        }

        /// Proof-carrying budget stop resumability carrying a sealed
        /// [`QuiescenceProofWitness`] on [`Self::Resumable`].
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum VerifiedBudgetStop {
            /// Transient in-memory stop (`exit 1`).
            Transient,
            /// Durable, quiescence-proven resumable stop (`exit 3`).
            Resumable(QuiescenceProofWitness),
        }

        impl VerifiedBudgetStop {
            /// Classify a non-terminal budget stop into a proof-carrying
            /// [`VerifiedBudgetStop`], returning `None` whenever durable
            /// execution still has in-flight or unrecoverable `InDoubt`
            /// `Job`s that must halt with `exit 4` instead of `exit 3`.
            #[inline]
            #[must_use]
            pub(super) const fn classify(
                is_durable: bool,
                in_flight_count: usize,
                external_in_doubt_count: usize,
            ) -> (out: Option<Self>)
                ensures
                    !is_durable ==> out == Some(Self::Transient),
                    is_durable && in_flight_count == 0 && external_in_doubt_count == 0
                        ==> match out {
                            Some(Self::Resumable(_)) => true,
                            _ => false,
                        },
                    is_durable && (in_flight_count > 0 || external_in_doubt_count > 0)
                        ==> out.is_none(),
            {
                if !is_durable {
                    Some(Self::Transient)
                } else if in_flight_count == 0 && external_in_doubt_count == 0 {
                    Some(Self::Resumable(QuiescenceProofWitness { _sealed: () }))
                } else {
                    None
                }
            }

            /// Project this proof-carrying stop classification into the
            /// public [`BudgetStopResumability`] wire enum.
            #[inline]
            #[must_use]
            pub(crate) const fn resumability(self) -> (out: BudgetStopResumability)
                ensures
                    out == BudgetStopResumability::Transient
                        <==> match self {
                            Self::Transient => true,
                            Self::Resumable(_) => false,
                        },
                    out == BudgetStopResumability::Resumable
                        <==> match self {
                            Self::Resumable(_) => true,
                            Self::Transient => false,
                        },
            {
                match self {
                    Self::Transient => BudgetStopResumability::Transient,
                    Self::Resumable(_) => BudgetStopResumability::Resumable,
                }
            }
        }
    }
}

pub(super) use self::budget_quiescence::VerifiedBudgetStop;

/// Proof-carrying closed disposition at a tick or blocked-poll budget boundary.
///
/// [`VerifiedBudgetStop::Resumable`] carries a sealed [`QuiescenceProofWitness`]
/// constructible only when durable `--state-dir` persistence is configured,
/// zero `Submitted`, `Running`, or `CancelObserved` `Job`s remain in flight,
/// and no `InDoubt` `Job` needs operator reconciliation.
pub(super) enum BudgetStopDisposition {
    Completed,
    Halted(HaltKind),
    Stranded(InDoubtJobList),
    Stopped(VerifiedBudgetStop),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StatePersistenceMode {
    Transient,
    Durable,
}

impl StatePersistenceMode {
    const fn from_state_dir(state_dir: Option<&crate::cli::StateDirPath>) -> Self {
        match state_dir {
            Some(_) => Self::Durable,
            None => Self::Transient,
        }
    }
}

pub(super) fn classify_budget_stop(
    view: symbiote_kernel::ExecutionView<'_>,
    compiled: &CompiledPlan,
    policy: SchedulerPolicy<CausalFifoRanker>,
    persistence: StatePersistenceMode,
    progress: &LoopProgress<'_>,
) -> BudgetStopDisposition {
    if progress.retry_at_rest(view, compiled).is_none() {
        match classify_terminal_view(view) {
            Some(TerminalViewOutcome::Completed) => return BudgetStopDisposition::Completed,
            Some(TerminalViewOutcome::Halted(kind)) => return BudgetStopDisposition::Halted(kind),
            None => {}
        }
    }
    if let Some(in_doubt) = unrecoverable_in_doubt_at_budget(view, compiled, policy) {
        return BudgetStopDisposition::Stranded(in_doubt);
    }
    let admitted = classify_admitted_jobs(view, compiled);
    if let Some(verified_stop) = VerifiedBudgetStop::classify(
        persistence == StatePersistenceMode::Durable,
        admitted.in_flight_jobs.len(),
        admitted.external_in_doubt.len(),
    ) {
        return BudgetStopDisposition::Stopped(verified_stop);
    }
    let mut stranded = admitted.in_flight_jobs;
    stranded.extend(admitted.external_in_doubt);
    stranded.sort_by_key(|job| job.job_id);
    BudgetStopDisposition::Stranded(InDoubtJobList::from_proven_bounded(stranded))
}

pub(super) fn has_drain_work(
    view: symbiote_kernel::ExecutionView<'_>,
    compiled: &CompiledPlan,
) -> bool {
    !classify_admitted_jobs(view, compiled).in_flight_jobs.is_empty()
        || !view.ready_composite_exits().is_empty()
}

#[derive(Default)]
pub(super) struct LoopProgress<'a> {
    ticks: usize,
    pub(super) blocked_polls: BlockedPollCount,
    retries: RetryQueue<'a>,
}

impl LoopProgress<'_> {
    /// A failure freed a slot. Once workers drain, even a run blocked on
    /// unowned jobs can use that slot for the next try. At the budget the
    /// same work is left for resume.
    fn retry_at_rest(
        &self,
        view: ExecutionView<'_>,
        compiled: &CompiledPlan,
    ) -> Option<symbiote_runtime::MonotonicInstant> {
        self.retries.deadline().filter(|_| !has_drain_work(view, compiled))
    }
}

pub(super) type PlanCoordinator<S, C, SP, Clk, T, A = InMemoryArtifactStore> = Coordinator<
    String,
    S,
    symbiote_atlas::InMemoryPatternCatalog<CapabilityId, GuardTag>,
    PlanGateWorkerPort<SP, Clk, T>,
    DeterministicEnv,
    CausalFifoRanker,
    C,
    A,
>;

pub(super) trait PlanSummaryCoordinatorOps {
    fn view(&self) -> ExecutionView<'_>;
    fn contexts(&self) -> &ContextStore<String>;
    fn load_snapshot(
        &self,
    ) -> Result<symbiote_runtime::EventLogSnapshot, symbiote_runtime::StoreError>;
    fn max_stored_refusals_of_job(&self) -> usize;
}

impl<S, C, W, A> PlanSummaryCoordinatorOps
    for Coordinator<
        String,
        S,
        symbiote_atlas::InMemoryPatternCatalog<CapabilityId, GuardTag>,
        W,
        DeterministicEnv,
        CausalFifoRanker,
        C,
        A,
    >
where
    S: EventLogStore,
{
    fn view(&self) -> ExecutionView<'_> {
        Self::view(self)
    }

    fn contexts(&self) -> &ContextStore<String> {
        Self::contexts(self)
    }

    fn load_snapshot(
        &self,
    ) -> Result<symbiote_runtime::EventLogSnapshot, symbiote_runtime::StoreError> {
        self.store().load_snapshot()
    }

    fn max_stored_refusals_of_job(&self) -> usize {
        Self::max_stored_refusals_of_job(self)
    }
}

pub(super) trait SyntheticInDoubtRecoveryOps: PlanSummaryCoordinatorOps {
    fn retry_job(
        &mut self,
        job_id: JobId,
        evidence_event: EventId,
    ) -> Result<Accepted<Fact>, RuntimeError>;
    fn record_retry_evidence(
        &mut self,
        job_id: JobId,
        evidence: RetrySafetyEvidence,
    ) -> Result<Accepted<Fact>, RuntimeError>;
}

impl<S, C, W, A> SyntheticInDoubtRecoveryOps
    for Coordinator<
        String,
        S,
        symbiote_atlas::InMemoryPatternCatalog<CapabilityId, GuardTag>,
        W,
        DeterministicEnv,
        CausalFifoRanker,
        C,
        A,
    >
where
    S: EventLogStore,
    C: ContextStoreSink<String>,
    W: symbiote_runtime::WorkerPort<String>,
{
    fn retry_job(
        &mut self,
        job_id: JobId,
        evidence_event: EventId,
    ) -> Result<Accepted<Fact>, RuntimeError> {
        Self::retry_job(self, job_id, evidence_event)
    }

    fn record_retry_evidence(
        &mut self,
        job_id: JobId,
        evidence: RetrySafetyEvidence,
    ) -> Result<Accepted<Fact>, RuntimeError> {
        Self::record_retry_evidence(self, job_id, evidence)
    }
}

trait PlanCoordinatorOps: SyntheticInDoubtRecoveryOps {
    fn schedule_retry<'a>(
        &self,
        retries: &mut RetryQueue<'a>,
        session: SessionId,
        steps: &'a [CompiledStepSummary],
        job: JobId,
        mode: LoopMode,
    ) -> Option<String>;
    fn retry_step(
        &mut self,
        failure: &FailedStep<'_>,
        params: &PlanLoopParams<'_>,
        telemetry: &mut TelemetryEmissionTracker,
    ) -> Result<String, AppError>;
    fn policy(&self) -> SchedulerPolicy<CausalFifoRanker>;
    fn steering_state(&self) -> symbiote_kernel::CoordinatorSteeringState;
    fn pending_guidance_len(&self) -> usize;
    fn tick_with_mode(&mut self, tick_mode: TickMode) -> Result<TickOutcome, RuntimeError>;
    fn send_cancel(&mut self, job_id: JobId, signal: symbiote_runtime::CancelSignal);
    fn task_timeout(&self) -> TaskTimeout;
    fn next_gate_wait(&self) -> Duration;
    fn unconfirmed_gate_stops(&self) -> Vec<StopNotice<'static>>;
    fn active_job_telemetry(&self) -> Vec<symbiote_adapter_cli::WorkerProgressTelemetry>;
    fn unconfirmed_stop(&self, job: JobId) -> Option<UnconfirmedStop<'_>>;
    fn failure_diagnostic(
        &self,
        job_id: JobId,
    ) -> Option<&symbiote_adapter_cli::CliFailureDiagnostic>;
    fn completed_job_telemetry(
        &self,
        job_id: JobId,
    ) -> Option<symbiote_adapter_cli::WorkerProgressTelemetry>;
    fn clock_now(&self) -> symbiote_runtime::MonotonicInstant;
}

impl<S, C, SP, Clk, T, A> PlanCoordinatorOps for PlanCoordinator<S, C, SP, Clk, T, A>
where
    S: EventLogStore,
    C: ContextStoreSink<String>,
    SP: ProcessSpawner,
    Clk: symbiote_runtime::ClockPort + Clone,
    T: TempIdPort,
    A: ArtifactStore,
{
    fn schedule_retry<'a>(
        &self,
        retries: &mut RetryQueue<'a>,
        session: SessionId,
        steps: &'a [CompiledStepSummary],
        job: JobId,
        mode: LoopMode,
    ) -> Option<String> {
        retries.schedule(self, session, steps, job, mode)
    }

    fn retry_step(
        &mut self,
        failure: &FailedStep<'_>,
        params: &PlanLoopParams<'_>,
        telemetry: &mut TelemetryEmissionTracker,
    ) -> Result<String, AppError> {
        super::retry::retry_step(self, failure, params, telemetry)
    }

    fn policy(&self) -> SchedulerPolicy<CausalFifoRanker> {
        *Self::policy(self)
    }

    fn steering_state(&self) -> symbiote_kernel::CoordinatorSteeringState {
        Self::steering_state(self)
    }

    fn pending_guidance_len(&self) -> usize {
        Self::pending_guidance(self).len()
    }

    fn tick_with_mode(&mut self, tick_mode: TickMode) -> Result<TickOutcome, RuntimeError> {
        Self::tick_with_mode(self, tick_mode)
    }

    fn send_cancel(&mut self, job_id: JobId, signal: symbiote_runtime::CancelSignal) {
        use symbiote_runtime::WorkerPort as _;
        self.worker_mut().send_cancel(job_id, signal);
    }

    fn task_timeout(&self) -> TaskTimeout {
        self.worker().cli_inner().config().timeout_secs.into()
    }

    fn next_gate_wait(&self) -> Duration {
        self.worker().next_gate_wait()
    }

    fn unconfirmed_gate_stops(&self) -> Vec<StopNotice<'static>> {
        self.worker().unconfirmed_gate_stops()
    }

    fn active_job_telemetry(&self) -> Vec<symbiote_adapter_cli::WorkerProgressTelemetry> {
        self.worker().cli_inner().active_job_telemetry()
    }

    fn unconfirmed_stop(&self, job: JobId) -> Option<UnconfirmedStop<'_>> {
        self.worker().cli_inner().unconfirmed_stop(job)
    }

    fn failure_diagnostic(
        &self,
        job_id: JobId,
    ) -> Option<&symbiote_adapter_cli::CliFailureDiagnostic> {
        self.worker().cli_inner().failure_diagnostic(job_id)
    }

    fn completed_job_telemetry(
        &self,
        job_id: JobId,
    ) -> Option<symbiote_adapter_cli::WorkerProgressTelemetry> {
        self.worker().cli_inner().completed_job_telemetry(job_id)
    }

    fn clock_now(&self) -> symbiote_runtime::MonotonicInstant {
        self.worker().clock().now()
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper coordinates budget-stop finalization with telemetry warning sink"
)]
fn finish_budget_stop_dyn(
    coord: &mut dyn PlanCoordinatorOps,
    session_id: SessionId,
    params: &PlanLoopParams<'_>,
    trigger: BudgetTrigger,
    counts: &LoopProgress<'_>,
    telemetry: &mut TelemetryEmissionTracker,
    progress: &mut dyn FnMut(&str),
    warning_sink: &mut dyn std::io::Write,
) -> Result<PlanRunSummary, AppError> {
    telemetry.release_signal_emitter(warning_sink);
    let view = coord.view();
    match classify_budget_stop(
        view,
        params.compiled,
        coord.policy(),
        StatePersistenceMode::from_state_dir(params.options.state_dir.as_ref()),
        counts,
    ) {
        BudgetStopDisposition::Completed => {
            let exit_tokens = view.root_exit_tokens();
            finalize_plan_summary_dyn(
                params,
                session_id,
                coord,
                counts.ticks,
                counts.blocked_polls,
                &exit_tokens,
                progress,
                warning_sink,
            )
        }
        BudgetStopDisposition::Halted(kind) => {
            progress(&format_halted_ndjson(kind));
            Err(AppError::SessionHalted(kind))
        }
        BudgetStopDisposition::Stranded(stranded) => {
            for job in stranded.iter() {
                let signal = coord.view().cancel_requested_event(job.job_id).map_or(
                    symbiote_runtime::CancelSignal::FenceRetired,
                    symbiote_runtime::CancelSignal::Requested,
                );
                coord.send_cancel(job.job_id, signal);
            }
            progress(&format_in_doubt_halted_ndjson(&stranded));
            Err(AppError::JobsInDoubt(stranded))
        }
        BudgetStopDisposition::Stopped(verified_stop) => {
            Err(trigger.into_error(verified_stop.resumability()))
        }
    }
}

struct StopWait {
    since_ms: u64,
    next_notice_ms: u64,
}

#[derive(Default)]
pub(super) struct TelemetryEmissionTracker {
    last_emitted: BTreeMap<JobId, (u64, u64)>,
    stops: BTreeMap<JobId, StopWait>,
    signal_emitter: Option<crate::telemetry::RunPlanTelemetryEmitter>,
}

impl TelemetryEmissionTracker {
    pub(super) fn for_state_dir(state_dir: Option<&Path>) -> Self {
        let signal_emitter = crate::telemetry::resolve_telemetry_commit_oid(state_dir).map(|oid| {
            crate::telemetry::for_state_dir_telemetry_emitter(
                state_dir,
                oid,
                crate::telemetry::TelemetryBudget::default(),
            )
        });
        Self { signal_emitter, ..Self::default() }
    }

    pub(super) fn release_signal_emitter(&mut self, warning_sink: &mut dyn std::io::Write) {
        if let Some(mut emitter) = self.signal_emitter.take() {
            emitter.finish_and_warn(warning_sink);
        }
    }

    pub(super) fn observe_fact(
        &mut self,
        now: symbiote_runtime::MonotonicInstant,
        fact: &Fact,
        failure_diagnostic: Option<&symbiote_adapter_cli::CliFailureDiagnostic>,
        completed_telemetry: Option<symbiote_adapter_cli::WorkerProgressTelemetry>,
    ) {
        let _ = self.signal_emitter.as_mut().map(|emitter| {
            emitter.observe_fact_at(now, fact, failure_diagnostic, completed_telemetry);
        });
    }

    /// On the first crossing, warn for a plan task and return the length of
    /// the poll that crossed the limit. The last sample can be the result.
    fn observe_soft_limit(
        &self,
        snapshot: &symbiote_adapter_cli::WorkerProgressTelemetry,
        coord: &dyn PlanCoordinatorOps,
        compiled: &CompiledPlan,
        progress: &mut dyn FnMut(&str),
    ) -> Option<u64> {
        let timeout = coord.task_timeout();
        let soft = timeout.soft_limit_ms();
        let job = snapshot.job_id;
        let previous = self.last_emitted.get(&job).map_or(0, |&(elapsed, _)| elapsed);
        if snapshot.elapsed_ms < soft || previous >= soft {
            return None;
        }
        if let Some(task) = coord
            .view()
            .job(job)
            .and_then(|record| {
                compiled_binding_for_job(
                    compiled,
                    record.scope,
                    record.transition,
                    Some(record.capability),
                )
            })
            .and_then(TaskBinding::task)
        {
            progress(&format_task_soft_limit_ndjson(job, task, timeout));
        }
        Some(snapshot.elapsed_ms - previous)
    }

    fn emit_worker_progress(
        &mut self,
        active: &[WorkerProgressTelemetry],
        coord: &dyn PlanCoordinatorOps,
        params: &PlanLoopParams<'_>,
        polls_left: usize,
        progress: &mut dyn FnMut(&str),
        warning_sink: &mut dyn std::io::Write,
    ) {
        for snapshot in active {
            let job = snapshot.job_id;
            let Some(stop) = coord.unconfirmed_stop(job) else {
                self.emit_active(core::slice::from_ref(snapshot), progress);
                continue;
            };
            // Keep the previous poll for soft-limit accounting without emitting a heartbeat.
            let elapsed_ms = snapshot.elapsed_ms;
            let _ = self.last_emitted.insert(job, (elapsed_ms, snapshot.bytes_observed));
            let notice = StopNotice {
                job,
                now_ms: elapsed_ms,
                elapsed_ms,
                timeout: coord.task_timeout(),
                reason: stop.reason.class(),
                diagnostic: stop.reason.summary(),
                last_error: stop.last_error,
                answer_held: stop.answer_held,
                can_confirm: true,
            };
            self.emit_stop_notice(&notice, coord, params, polls_left, progress, warning_sink);
        }
        for gate in coord.unconfirmed_gate_stops() {
            self.emit_stop_notice(&gate, coord, params, polls_left, progress, warning_sink);
        }
    }

    fn emit_stop_notice(
        &mut self,
        notice: &StopNotice<'_>,
        coord: &dyn PlanCoordinatorOps,
        params: &PlanLoopParams<'_>,
        polls_left: usize,
        progress: &mut dyn FnMut(&str),
        warning_sink: &mut dyn std::io::Write,
    ) {
        // Workers have a final elapsed sample. Gates use the run clock through confirmation.
        let now = notice.now_ms;
        let job = notice.job;
        let wait = self.stops.entry(job).or_insert(StopWait { since_ms: now, next_notice_ms: now });
        if now < wait.next_notice_ms {
            return;
        }
        // At 0, 10, 30, 70, ... seconds. A late poll skips missed reminders.
        let waited_ms = now.saturating_sub(wait.since_ms);
        wait.next_notice_ms = now.saturating_add(waited_ms).saturating_add(10_000);
        let record = coord.view().job(job);
        let binding = record.and_then(|record| {
            compiled_binding_for_job(
                params.compiled,
                record.scope,
                record.transition,
                Some(record.capability),
            )
        });
        let (event, line) = format_worker_stop_unconfirmed(
            notice,
            binding,
            record.and_then(|record| record.deadline_epoch_ms),
            waited_ms,
            polls_left,
        );
        progress(&event);
        if params.options.format == OutputFormat::Text {
            drop(writeln!(warning_sink, "{line}"));
        }
    }

    pub(super) fn emit_active(
        &mut self,
        snapshots: &[symbiote_adapter_cli::WorkerProgressTelemetry],
        progress: &mut dyn FnMut(&str),
    ) {
        for &snapshot in snapshots {
            let current = (snapshot.elapsed_ms, snapshot.bytes_observed);
            if (snapshot.elapsed_ms > 0 || snapshot.bytes_observed > 0)
                && self.last_emitted.get(&snapshot.job_id).copied() != Some(current)
            {
                let _ = self.last_emitted.insert(snapshot.job_id, current);
                let event = WorkerTelemetryEvent::from_worker_progress(snapshot);
                let _ = self.signal_emitter.as_mut().map(|emitter| {
                    emitter.observe_job_telemetry(crate::telemetry::worker_telemetry_to_sample(
                        &event,
                    ));
                });
                progress(&format_worker_telemetry_ndjson(&event));
            }
        }
    }

    pub(super) fn emit_completed(
        &mut self,
        job_id: JobId,
        snapshot: Option<symbiote_adapter_cli::WorkerProgressTelemetry>,
        progress: &mut dyn FnMut(&str),
    ) {
        let prior = self.last_emitted.remove(&job_id);
        if let Some(snapshot) = snapshot {
            let current = (snapshot.elapsed_ms, snapshot.bytes_observed);
            if (snapshot.elapsed_ms > 0 || prior.is_some()) && prior != Some(current) {
                let event = WorkerTelemetryEvent::from_worker_progress(snapshot);
                progress(&format_worker_telemetry_ndjson(&event));
            }
        }
    }
}

fn emit_progressed_fact_dyn(
    accepted: &Accepted<Fact>,
    compiled: &CompiledPlan,
    coord: &dyn PlanCoordinatorOps,
    telemetry: &mut TelemetryEmissionTracker,
    retry_notice: Option<&str>,
    progress: &mut dyn FnMut(&str),
) {
    let (failure_diagnostic, timeout) = match accepted.payload() {
        Fact::JobFailed { job, .. } => {
            // A trial uses the command's own deadline, independent of --task-timeout.
            let trial = coord
                .view()
                .job(*job)
                .and_then(|record| {
                    compiled_binding_for_job(
                        compiled,
                        record.scope,
                        record.transition,
                        Some(record.capability),
                    )
                })
                .is_some_and(|binding| binding.kind() == symbiote_plan::PlanStepKind::GateTrial);
            (coord.failure_diagnostic(*job), (!trial).then_some(coord.task_timeout()))
        }
        Fact::JobSucceeded { job, .. } => {
            (coord.failure_diagnostic(*job), Some(coord.task_timeout()))
        }
        _ => (None, None),
    };
    let completed_job = match accepted.payload() {
        Fact::JobSucceeded { job, .. }
        | Fact::JobFailed { job, .. }
        | Fact::JobCancelled { job, .. }
        | Fact::JobInDoubt { job, .. } => Some(*job),
        _ => None,
    };
    let completed_telemetry = completed_job.and_then(|job| coord.completed_job_telemetry(job));
    if let Some(snapshot) = &completed_telemetry {
        let _ = telemetry.observe_soft_limit(snapshot, coord, compiled, progress);
    }
    telemetry.observe_fact(
        coord.clock_now(),
        accepted.payload(),
        failure_diagnostic,
        completed_telemetry,
    );
    let stop_wait = completed_job.and_then(|job| telemetry.stops.remove(&job)).map(|wait| {
        let (name, now) = match completed_telemetry {
            Some(snapshot) => ("Worker", snapshot.elapsed_ms),
            None => ("Gate", coord.clock_now().as_millis()),
        };
        (name, now.saturating_sub(wait.since_ms))
    });
    progress(&format_plan_fact_progress_ndjson(
        accepted,
        compiled,
        failure_diagnostic,
        timeout,
        stop_wait,
    ));
    if let Some(line) = retry_notice {
        progress(line);
    }
    if let Some(job) = completed_job {
        telemetry.emit_completed(job, completed_telemetry, progress);
    }
}

fn finish_interrupt_emission(
    persistence: StatePersistenceMode,
    admitted: AdmittedJobClassification,
    signalled: &[JobId],
    progress: &mut dyn FnMut(&str),
) -> AppError {
    let resumability = if !admitted.in_flight_jobs.is_empty() {
        let jobs = InDoubtJobList::from_proven_bounded(admitted.in_flight_jobs);
        match persistence {
            StatePersistenceMode::Durable => InterruptResumability::StopUnconfirmed(jobs),
            StatePersistenceMode::Transient => {
                InterruptResumability::TransientStopUnconfirmed(jobs)
            }
        }
    } else if !admitted.external_in_doubt.is_empty() {
        match persistence {
            StatePersistenceMode::Durable => InterruptResumability::ReconcileRequired,
            StatePersistenceMode::Transient => InterruptResumability::TransientInDoubt,
        }
    } else {
        InterruptResumability::Clean(match persistence {
            StatePersistenceMode::Durable => BudgetStopResumability::Resumable,
            StatePersistenceMode::Transient => BudgetStopResumability::Transient,
        })
    };
    progress(&format_interrupted_ndjson(&resumability, signalled));
    AppError::Interrupted { resumability }
}

pub(super) enum InterruptPoll {
    Advanced,
    Blocked,
    Settled,
}

/// Stop attempts can take longer than a wait. Count only blocked waits,
/// with a separate guard against a continuous stream of reports.
pub(super) fn drain_interrupt(
    mut poll: impl FnMut() -> Result<InterruptPoll, AppError>,
    wait: &mut dyn FnMut(DrainWaitKind, Duration),
) -> Result<(), AppError> {
    let interval = u64::from(crate::cli::DEFAULT_POLL_INTERVAL_MS);
    let mut waits =
        u64::from(MAX_STOPPING_KILL_ATTEMPTS) + POST_EXIT_STREAM_DRAIN_GRACE_MS.div_ceil(interval);
    let mut advances = 0;
    while advances < crate::cli::MAX_SESSION_TICKS {
        match poll()? {
            InterruptPoll::Advanced => advances += 1,
            InterruptPoll::Blocked if waits > 0 => {
                wait(DrainWaitKind::WorkerDrain, Duration::from_millis(interval));
                waits -= 1;
            }
            InterruptPoll::Blocked | InterruptPoll::Settled => break,
        }
    }
    Ok(())
}

fn handle_interrupt_dyn(
    coord: &mut dyn PlanCoordinatorOps,
    params: &PlanLoopParams<'_>,
    persistence: StatePersistenceMode,
    mut worktree_tracker: Option<&mut WorktreeProvenanceTracker<'_>>,
    telemetry: &mut TelemetryEmissionTracker,
    wait: &mut dyn FnMut(DrainWaitKind, Duration),
    progress: &mut dyn FnMut(&str),
) -> Result<AppError, AppError> {
    // DrainOnly blocks submissions until this run exits. A saved pause would
    // also block the next run on --resume.
    progress(&format_steering_applied_ndjson(
        coord.steering_state(),
        coord.pending_guidance_len(),
        None,
    ));
    let admitted = classify_admitted_jobs(coord.view(), params.compiled);
    let mut signalled = Vec::with_capacity(admitted.in_flight_jobs.len());
    for job in admitted.in_flight_jobs {
        let signal = coord.view().cancel_requested_event(job.job_id).map_or(
            symbiote_runtime::CancelSignal::Interrupted,
            symbiote_runtime::CancelSignal::Requested,
        );
        coord.send_cancel(job.job_id, signal);
        signalled.push(job.job_id);
    }

    let poll = || {
        let outcome = coord.tick_with_mode(TickMode::DrainOnly)?;
        if let TickOutcome::Progressed(accepted) = &outcome {
            WorktreeProvenanceTracker::on_progressed_fact_opt(
                worktree_tracker.as_deref_mut(),
                coord.view(),
                accepted.payload(),
            )?;
            emit_progressed_fact_dyn(accepted, params.compiled, coord, telemetry, None, progress);
        }
        // Evidence can follow InDoubt, even after the last wait.
        if tick_advanced(&outcome, progress) {
            return Ok(InterruptPoll::Advanced);
        }
        let pending = signalled.iter().any(|&job| {
            coord.view().job(job).is_some_and(|record| {
                record.phase().is_admitted() && record.phase() != JobPhase::InDoubt
            })
        });
        Ok(if pending { InterruptPoll::Blocked } else { InterruptPoll::Settled })
    };
    drain_interrupt(poll, wait)?;
    let remaining = classify_admitted_jobs(coord.view(), params.compiled);
    Ok(finish_interrupt_emission(persistence, remaining, &signalled, progress))
}

/// A refused or dropped report also advances the queue. Emit its notice
/// and keep polling so that later reports can settle.
fn tick_advanced(outcome: &TickOutcome, progress: &mut dyn FnMut(&str)) -> bool {
    match outcome {
        TickOutcome::Progressed(_) => {}
        TickOutcome::ReportRefused { id, reason } => {
            progress(&format_report_refused_ndjson(*id, &reason.to_string()));
        }
        TickOutcome::ReportDropped { job, cause } => {
            progress(&format_report_dropped_ndjson(*job, cause));
        }
        _ => return false,
    }
    true
}

pub(super) fn check_normal_in_doubt_halt(
    view: symbiote_kernel::ExecutionView<'_>,
    compiled: &CompiledPlan,
    progress: &mut dyn FnMut(&str),
) -> Result<(), AppError> {
    let admitted = classify_admitted_jobs(view, compiled);
    if admitted.recoverable_in_doubt.is_none()
        && admitted.in_flight_jobs.is_empty()
        && !admitted.external_in_doubt.is_empty()
    {
        let in_doubt = InDoubtJobList::from_proven_bounded(admitted.external_in_doubt);
        progress(&format_in_doubt_halted_ndjson(&in_doubt));
        return Err(AppError::JobsInDoubt(in_doubt));
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper handles non-generic tick outcome transitions without extra declarations"
)]
pub(super) fn apply_tick_outcome(
    outcome: TickOutcome,
    view: symbiote_kernel::ExecutionView<'_>,
    params: &PlanLoopParams<'_>,
    mode: LoopMode,
    counts: &mut LoopProgress<'_>,
    consecutive_blocked: &mut usize,
    wait: &mut dyn FnMut(DrainWaitKind, Duration) -> Result<(), AppError>,
    progress: &mut dyn FnMut(&str),
) -> Result<Option<Result<Vec<symbiote_kernel::KernelToken>, BudgetTrigger>>, AppError> {
    let blocked_limit = params.max_blocked_polls.as_usize();
    let poll_duration = Duration::from_millis(params.poll_ms.as_u64());
    match outcome {
        TickOutcome::Progressed(_)
        | TickOutcome::ReportRefused { .. }
        | TickOutcome::ReportDropped { .. } => {
            tick_advanced(&outcome, progress);
            counts.ticks += 1;
            *consecutive_blocked = 0;
            Ok(None)
        }
        TickOutcome::Blocked(_) => {
            if matches!(mode, LoopMode::Normal) {
                check_normal_in_doubt_halt(view, params.compiled, progress)?;
            }
            *consecutive_blocked += 1;
            counts.blocked_polls = counts.blocked_polls.checked_increment().ok_or_else(|| {
                AppError::InvalidConfig {
                    field: "blocked_polls",
                    detail: format!(
                        "total blocked poll count exceeds maximum {MAX_TOTAL_BLOCKED_POLLS}"
                    ),
                }
            })?;
            if *consecutive_blocked >= blocked_limit {
                let trigger = match mode {
                    LoopMode::Normal => BudgetTrigger::BlockedPoll(params.max_blocked_polls),
                    LoopMode::Draining(trigger) => trigger,
                };
                return Ok(Some(Err(trigger)));
            }
            let wait_kind = match mode {
                LoopMode::Normal => DrainWaitKind::BlockedPoll,
                LoopMode::Draining(_) => DrainWaitKind::WorkerDrain,
            };
            wait(wait_kind, poll_duration)?;
            Ok(None)
        }
        TickOutcome::Completed(exit_tokens) => Ok(Some(Ok(exit_tokens))),
        TickOutcome::Stuck(_) => {
            progress(&format_halted_ndjson(HaltKind::Stuck));
            Err(AppError::SessionHalted(HaltKind::Stuck))
        }
        TickOutcome::Idle => {
            progress(&format_halted_ndjson(HaltKind::Idle));
            Err(AppError::SessionHalted(HaltKind::Idle))
        }
    }
}

/// Wake for the first limit that applies. Once a stop is pending, poll for
/// confirmation at the normal cadence even if the user set a long interval.
fn next_worker_wait(
    snapshot: &symbiote_adapter_cli::WorkerProgressTelemetry,
    timeout: TaskTimeout,
    liveness: Option<symbiote_adapter_cli::LivenessTimeoutSecs>,
) -> Duration {
    let soft = timeout.soft_limit_ms();
    let next = if snapshot.elapsed_ms < soft { soft } else { timeout.seconds().as_millis() };
    let remaining = next.saturating_sub(snapshot.elapsed_ms);
    let wait = liveness
        .map_or(remaining, |idle| remaining.min(idle.as_millis().saturating_sub(snapshot.idle_ms)));
    Duration::from_millis(if wait == 0 {
        u64::from(crate::cli::DEFAULT_POLL_INTERVAL_MS)
    } else {
        wait
    })
}

fn worker_poll_delay(
    coord: &dyn PlanCoordinatorOps,
    params: &PlanLoopParams<'_>,
    consecutive_blocked: &mut usize,
    telemetry: &mut TelemetryEmissionTracker,
    progress: &mut dyn FnMut(&str),
    warning_sink: &mut dyn std::io::Write,
) -> Duration {
    let active = coord.active_job_telemetry();
    let mut task_wait = coord.next_gate_wait();
    let timeout = coord.task_timeout();
    let mut early_wake = false;
    for snapshot in &active {
        early_wake |= telemetry
            .observe_soft_limit(snapshot, coord, params.compiled, progress)
            .is_some_and(|elapsed| elapsed < params.poll_ms.as_u64());
        task_wait = task_wait.min(next_worker_wait(
            snapshot,
            timeout,
            params.options.liveness_timeout_secs,
        ));
    }
    // An extra wake for the soft limit must not consume a full poll
    // from the budget, even when several workers cross together.
    if early_wake {
        *consecutive_blocked = consecutive_blocked.saturating_sub(1);
    }
    let polls_left = params.max_blocked_polls.as_usize().saturating_sub(*consecutive_blocked + 1);
    telemetry.emit_worker_progress(&active, coord, params, polls_left, progress, warning_sink);
    task_wait
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper threads coordinator, trackers, and callbacks for one tick"
)]
fn step_plan_tick_dyn<'a>(
    coord: &mut dyn PlanCoordinatorOps,
    session_id: SessionId,
    params: &PlanLoopParams<'a>,
    mode: LoopMode,
    interrupt: &AtomicBool,
    counts: &mut LoopProgress<'a>,
    consecutive_blocked: &mut usize,
    worktree_tracker: Option<&mut WorktreeProvenanceTracker<'_>>,
    telemetry: &mut TelemetryEmissionTracker,
    wait: &mut dyn FnMut(DrainWaitKind, Duration),
    progress: &mut dyn FnMut(&str),
    warning_sink: &mut dyn std::io::Write,
) -> Result<Option<PlanRunSummary>, AppError> {
    let tick_mode =
        if matches!(mode, LoopMode::Normal) { TickMode::Normal } else { TickMode::DrainOnly };
    let mut tracker = worktree_tracker;
    WorktreeProvenanceTracker::prepare_for_tick_opt(
        tracker.as_deref_mut(),
        coord.view(),
        coord.policy(),
        tick_mode,
    );
    coord.tick_with_mode(tick_mode).map_err(AppError::from).and_then(|outcome| {
        // A waiting step owns no worker slot. Only wait when the scheduler
        // has no other work, and never charge an idle timer to a poll budget.
        if matches!(outcome, TickOutcome::Idle | TickOutcome::Stuck(_) | TickOutcome::Blocked(_))
            && let Some(deadline) = counts.retry_at_rest(coord.view(), params.compiled)
        {
            wait_for_retry(coord, interrupt, deadline, Duration::MAX, wait)?;
            return Ok(None);
        }
        let task_wait = if matches!(outcome, TickOutcome::Blocked(_)) {
            worker_poll_delay(coord, params, consecutive_blocked, telemetry, progress, warning_sink)
        } else {
            Duration::MAX
        };
        let track_res = if let TickOutcome::Progressed(ref accepted) = outcome {
            // Start the timer before provenance or progress output can delay the next tick.
            let notice = if let Fact::JobFailed { job, .. } = *accepted.payload() {
                coord.schedule_retry(&mut counts.retries, session_id, params.steps, job, mode)
            } else {
                None
            };
            WorktreeProvenanceTracker::on_progressed_fact_opt(
                tracker,
                coord.view(),
                accepted.payload(),
            )
            .map(|()| {
                emit_progressed_fact_dyn(
                    accepted,
                    params.compiled,
                    coord,
                    telemetry,
                    notice.as_deref(),
                    progress,
                );
            })
        } else {
            Ok(())
        };
        track_res.and_then(|()| {
            let wake = match mode {
                LoopMode::Normal => counts.retries.deadline(),
                LoopMode::Draining(_) => None,
            };
            apply_tick_outcome(
                outcome,
                coord.view(),
                params,
                mode,
                counts,
                consecutive_blocked,
                &mut |kind, duration| {
                    let delay = duration.min(task_wait);
                    if let Some(deadline) = wake {
                        wait_for_retry(coord, interrupt, deadline, delay, wait)
                    } else {
                        wait(kind, delay);
                        Ok(())
                    }
                },
                progress,
            )
            .and_then(|step| match step {
                None => Ok(None),
                Some(Err(trigger)) => finish_budget_stop_dyn(
                    coord,
                    session_id,
                    params,
                    trigger,
                    counts,
                    telemetry,
                    progress,
                    warning_sink,
                )
                .map(Some),
                Some(Ok(exit_tokens)) => {
                    telemetry.release_signal_emitter(warning_sink);
                    finalize_plan_summary_dyn(
                        params,
                        session_id,
                        coord,
                        counts.ticks,
                        counts.blocked_polls,
                        &exit_tokens,
                        progress,
                        warning_sink,
                    )
                    .map(Some)
                }
            })
        })
    })
}

/// A long poll must still notice an interrupt during backoff. Recheck
/// monotonic time after each wait, since the host can wake us late. Bound
/// the number of waits independently of the injected clock.
fn wait_for_retry(
    coord: &dyn PlanCoordinatorOps,
    interrupt: &AtomicBool,
    deadline: symbiote_runtime::MonotonicInstant,
    poll: Duration,
    wait: &mut dyn FnMut(DrainWaitKind, Duration),
) -> Result<(), AppError> {
    let start = coord.clock_now();
    let interval = Duration::from_millis(u64::from(crate::cli::DEFAULT_POLL_INTERVAL_MS));
    let delay = poll.min(Duration::from_millis(deadline.saturating_duration_since(start)));
    let mut left = delay;
    for _ in 0..delay.as_millis().div_ceil(interval.as_millis()) {
        if interrupt.load(Ordering::Acquire) {
            return Ok(());
        }
        wait(DrainWaitKind::BlockedPoll, left.min(interval));
        let elapsed = coord.clock_now().saturating_duration_since(start);
        left = delay.saturating_sub(Duration::from_millis(elapsed));
        if left.is_zero() {
            break;
        }
    }
    // A signal during the last wait goes first, also if the clock stands still.
    if !left.is_zero() && left == delay && !interrupt.load(Ordering::Acquire) {
        return Err(AppError::InvalidConfig {
            field: "clock",
            detail: "monotonic clock did not advance during retry wait".to_owned(),
        });
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper drives plan loop with borrowed telemetry tracker and warning sink"
)]
fn drive_plan_coordinator_loop_dyn(
    coord: &mut dyn PlanCoordinatorOps,
    session_id: SessionId,
    params: &PlanLoopParams<'_>,
    mut worktree_tracker: Option<&mut WorktreeProvenanceTracker<'_>>,
    telemetry: &mut TelemetryEmissionTracker,
    interrupt: &AtomicBool,
    wait: &mut dyn FnMut(DrainWaitKind, Duration),
    progress: &mut dyn FnMut(&str),
    warning_sink: &mut dyn std::io::Write,
) -> Result<PlanRunSummary, AppError> {
    let tick_limit = params.max_ticks.as_usize();
    let persistence = StatePersistenceMode::from_state_dir(params.options.state_dir.as_ref());
    let mut mode = LoopMode::Normal;
    let mut counts = LoopProgress::default();
    let mut consecutive_blocked: usize = 0;

    loop {
        if interrupt.load(Ordering::Acquire) {
            return handle_interrupt_dyn(
                coord,
                params,
                persistence,
                worktree_tracker,
                telemetry,
                wait,
                progress,
            )
            .and_then(Err);
        }

        match mode {
            LoopMode::Normal if counts.ticks >= tick_limit => {
                let trigger = BudgetTrigger::Tick(params.max_ticks);
                if persistence == StatePersistenceMode::Durable
                    && has_drain_work(coord.view(), params.compiled)
                {
                    mode = LoopMode::Draining(trigger);
                    consecutive_blocked = 0;
                    continue;
                }
                return finish_budget_stop_dyn(
                    coord,
                    session_id,
                    params,
                    trigger,
                    &counts,
                    telemetry,
                    progress,
                    warning_sink,
                );
            }
            LoopMode::Normal => {
                let recovery = match counts.retries.pop_due(coord.clock_now()) {
                    Some(failure) => coord.retry_step(&failure, params, telemetry).map(Some),
                    None => {
                        step_synthetic_in_doubt_recovery_dyn(coord, params.compiled).map(|event| {
                            event.map(|accepted| {
                                telemetry.observe_fact(
                                    coord.clock_now(),
                                    accepted.payload(),
                                    None,
                                    None,
                                );
                                format_fact_progress_ndjson(&accepted, params.compiled)
                            })
                        })
                    }
                }?;
                if let Some(line) = recovery {
                    counts.ticks += 1;
                    consecutive_blocked = 0;
                    progress(&line);
                    continue;
                }
            }
            LoopMode::Draining(trigger) if !has_drain_work(coord.view(), params.compiled) => {
                return finish_budget_stop_dyn(
                    coord,
                    session_id,
                    params,
                    trigger,
                    &counts,
                    telemetry,
                    progress,
                    warning_sink,
                );
            }
            LoopMode::Draining(_) => {}
        }
        let step = step_plan_tick_dyn(
            coord,
            session_id,
            params,
            mode,
            interrupt,
            &mut counts,
            &mut consecutive_blocked,
            worktree_tracker.as_deref_mut(),
            telemetry,
            wait,
            progress,
            warning_sink,
        )?;
        if let Some(summary) = step {
            return Ok(summary);
        }
    }
}

fn succeeded(event: &Accepted<Fact>) -> Option<(JobId, GuardTag)> {
    match event.payload() {
        Fact::JobSucceeded { job, outcome, .. } => Some((*job, *outcome)),
        _ => None,
    }
}

/// Follow the final gate's input back to this try's work event. Earlier
/// timeouts can still be in the context, including on a resumed run.
fn refused_after_timeout(
    view: ExecutionView<'_>,
    contexts: &ContextStore<String>,
    steps: &[CompiledStepSummary],
    limit: TaskTimeout,
) -> Option<AppError> {
    let mut refusals = view
        .event_log()
        .accepted()
        .iter()
        .filter_map(succeeded)
        .filter(|(_, outcome)| *outcome == symbiote_plan::GATE_FAIL_GUARD)
        .filter_map(|(job, _)| view.job(job));
    refusals.find_map(|record| {
        let Some(CompiledStepSummary::Gate { gate, .. }) = super::retry::plan_step(record, steps) else {
            return None;
        };
        if !gate.attempt().is_final_try() {
            return None;
        }
        let timed_out = record.input_tokens.first().is_some_and(|(_, input)| {
            let work = view.event_log().get(*input.origin()).and_then(succeeded);
            let last = contexts.get(*input.data()).and_then(|context| context.items().last());
            work.zip(last).is_some_and(|((worker, _), item)| {
                item == &super::gate_worker::timeout_notice(worker, limit)
            })
        });
        timed_out.then(|| AppError::InvalidConfig {
            field: "max_task_tries",
            detail: format!(
                "Task `{}` reached its last try ({}). The worker timed out (--task-timeout {limit}) and the gate rejected the work.",
                gate.task_id().as_str(),
                gate.attempt().try_number().as_u8(),
            ),
        })
    })
}

/// Recover the same diagnostic on resume, even if the trial finished before the stop.
fn gate_trial_halt(view: ExecutionView<'_>, steps: &[CompiledStepSummary]) -> Option<AppError> {
    view.event_log().accepted().iter().find_map(|event| {
        let (job, reason) = match event.payload() {
            Fact::JobSucceeded { job, outcome, .. }
                if *outcome == symbiote_plan::GATE_PASS_GUARD =>
            {
                (job, "passes without any work")
            }
            Fact::JobFailed { job, reason: FailureKind::TimedOut, .. } => {
                (job, "timed out before work started")
            }
            Fact::JobFailed { job, reason: FailureKind::CapabilityError, .. } => {
                (job, "could not start or finish before work")
            }
            Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. } => {
                (job, "ended without an exit code before work")
            }
            _ => return None,
        };
        // Every replacement leaves its predecessor Retried, even if it too was replaced.
        let record = view.job(*job).filter(|record| record.phase() != JobPhase::Retried)?;
        let step = super::retry::plan_step(record, steps);
        let Some(CompiledStepSummary::GateTrial { command, task_id, .. }) = step else {
            return None;
        };
        // Arguments can span lines. Keep the refusal on one line.
        let command = command.replace(['\r', '\n', '\u{85}', '\u{2028}', '\u{2029}'], " ");
        Some(AppError::InvalidConfig {
            field: "gate_spec",
            detail: format!("Gate `{command}` for task `{}` {reason}.", task_id.as_str()),
        })
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal generic adapter forwards coordinator, callbacks, and warning sink"
)]
pub(super) fn drive_plan_coordinator<S, C, SP, Clk, T, A>(
    coord: &mut PlanCoordinator<S, C, SP, Clk, T, A>,
    session_id: SessionId,
    params: &PlanLoopParams<'_>,
    worktree_tracker: Option<&mut WorktreeProvenanceTracker<'_>>,
    interrupt: &AtomicBool,
    wait: &mut dyn FnMut(DrainWaitKind, Duration),
    progress: &mut dyn FnMut(&str),
    warning_sink: &mut dyn std::io::Write,
) -> Result<PlanRunSummary, AppError>
where
    S: EventLogStore,
    C: ContextStoreSink<String>,
    SP: ProcessSpawner,
    Clk: symbiote_runtime::ClockPort + Clone,
    T: TempIdPort,
    A: ArtifactStore,
{
    let mut telemetry = TelemetryEmissionTracker::for_state_dir(
        params.options.state_dir.as_ref().map(|s| Path::new(s.as_str())),
    );
    let result = (|| {
        if params.options.resume == crate::cli::ResumeMode::Resume {
            super::retry::retry_failed_steps(coord, session_id, params, &mut telemetry, progress)?;
        }
        drive_plan_coordinator_loop_dyn(
            coord,
            session_id,
            params,
            worktree_tracker,
            &mut telemetry,
            interrupt,
            wait,
            progress,
            warning_sink,
        )
    })();
    telemetry.release_signal_emitter(warning_sink);
    if matches!(result, Err(AppError::SessionHalted(_)))
        && let Some(error) = gate_trial_halt(coord.view(), params.steps)
            .or_else(|| {
                super::retry::limit_error(coord.view(), coord.store(), session_id, params.steps)
            })
            .or_else(|| {
                refused_after_timeout(
                    coord.view(),
                    coord.contexts(),
                    params.steps,
                    coord.task_timeout(),
                )
            })
    {
        return Err(error);
    }
    result
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper consolidates non-generic plan run summary construction"
)]
fn build_plan_run_summary(
    params: &PlanLoopParams<'_>,
    session_id: SessionId,
    view: symbiote_kernel::ExecutionView<'_>,
    contexts: &ContextStore<String>,
    snapshot: &symbiote_runtime::EventLogSnapshot,
    progress_ticks: usize,
    blocked_polls: BlockedPollCount,
    exit_tokens: &[symbiote_kernel::KernelToken],
    progress: &mut dyn FnMut(&str),
    warning_sink: &mut dyn std::io::Write,
) -> Result<PlanRunSummary, AppError> {
    let splices_admitted = snapshot
        .accepted
        .iter()
        .filter(|accepted| matches!(accepted.payload(), Fact::SpliceAdmitted { .. }))
        .count();

    crate::telemetry::observe_execution_soft_limits_with_log(
        params.options.state_dir.as_ref().map(|s| Path::new(s.as_str())),
        view,
        contexts,
        warning_sink,
    );
    let scope_rollup = ScopeRollupList::from_proven_bounded(view.scope_rollup());
    derive_final_context(contexts, exit_tokens).and_then(|final_context| {
        checked_event_count("ticks", progress_ticks).and_then(|ticks| {
            checked_event_count("accepted_events", snapshot.accepted.len()).and_then(
                |accepted_events| {
                    checked_event_count("rejected_events", snapshot.rejected.len()).and_then(
                        |rejected_events| {
                            checked_event_count("splices_admitted", splices_admitted).and_then(
                                |splices_admitted| {
                                    checked_event_count(
                                        "task_count",
                                        params.compiled.task_order().len(),
                                    )
                                    .map(|task_count| {
                                        progress(&format_completed_ndjson(
                                            session_id,
                                            progress_ticks,
                                            blocked_polls.as_u64(),
                                            snapshot.accepted.len(),
                                        ));
                                        PlanRunSummary {
                                            plan_path: params.options.plan_path.clone(),
                                            provider: params.options.provider,
                                            worker_mode: params.options.worker_mode,
                                            filter: params.options.filter,
                                            capacity: params.effective_capacity,
                                            resume: params.options.resume,
                                            state_dir: params.options.state_dir.clone(),
                                            session_id,
                                            ticks,
                                            blocked_polls,
                                            accepted_events,
                                            rejected_events,
                                            splices_admitted,
                                            task_count,
                                            final_context,
                                            scope_rollup,
                                        }
                                    })
                                },
                            )
                        },
                    )
                },
            )
        })
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper finalizes plan summary and emits soft-limit warnings to sink"
)]
pub(super) fn finalize_plan_summary_dyn(
    params: &PlanLoopParams<'_>,
    session_id: SessionId,
    coord: &dyn PlanSummaryCoordinatorOps,
    progress_ticks: usize,
    blocked_polls: BlockedPollCount,
    exit_tokens: &[symbiote_kernel::KernelToken],
    progress: &mut dyn FnMut(&str),
    warning_sink: &mut dyn std::io::Write,
) -> Result<PlanRunSummary, AppError> {
    crate::telemetry::observe_refusal_soft_limit_with_log(
        params.options.state_dir.as_ref().map(|s| Path::new(s.as_str())),
        coord.max_stored_refusals_of_job(),
        warning_sink,
    );
    coord.load_snapshot().map_err(store_err_to_app).and_then(|snapshot| {
        build_plan_run_summary(
            params,
            session_id,
            coord.view(),
            coord.contexts(),
            &snapshot,
            progress_ticks,
            blocked_polls,
            exit_tokens,
            progress,
            warning_sink,
        )
    })
}

pub(super) fn initial_plan_context(options: &RunPlanOptions) -> Result<Context<String>, AppError> {
    checked_context(vec![format!(
        "plan:{} filter:{}",
        options.plan_path.as_str(),
        options.filter.as_str()
    )])
}

pub(super) fn catalog_for_mode(
    mode: CatalogMode,
) -> symbiote_atlas::InMemoryPatternCatalog<CapabilityId, GuardTag> {
    match mode {
        CatalogMode::None => symbiote_atlas::InMemoryPatternCatalog::new(),
        CatalogMode::Starter => build_starter_catalog(),
    }
}

pub(super) fn catalog_ids_for_mode(mode: CatalogMode) -> Vec<symbiote_atlas::PatternId> {
    match mode {
        CatalogMode::None => Vec::new(),
        CatalogMode::Starter => starter_catalog_ids(),
    }
}

pub(super) fn execute_fresh_in_memory<
    S: ProcessSpawner,
    Clk: symbiote_runtime::ClockPort + Clone,
    T: TempIdPort,
>(
    params: &PlanLoopParams<'_>,
    worker: PlanGateWorkerPort<S, Clk, T>,
    interrupt: &AtomicBool,
    wait: &mut dyn FnMut(DrainWaitKind, Duration),
    progress: &mut dyn FnMut(&str),
    warning_sink: &mut dyn std::io::Write,
) -> Result<PlanRunSummary, AppError> {
    initial_plan_context(params.options).and_then(|initial_context| {
        let mut coord = Coordinator::with_context_sink(
            InMemoryEventLogStore::new(),
            catalog_for_mode(params.options.catalog),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(params.effective_capacity, CausalFifoRanker),
            ContextStore::new(),
            NoopContextSink,
        );
        let session_id = SessionId::const_new::<1>();
        coord
            .start_session(
                session_id,
                params.compiled.workflow().clone(),
                initial_context,
                GuardTag::const_new::<1>(),
            )
            .map_err(AppError::from)
            .and_then(|started| {
                progress(&format_fact_progress_ndjson(&started, params.compiled));
                drive_plan_coordinator(
                    &mut coord,
                    session_id,
                    params,
                    None,
                    interrupt,
                    wait,
                    progress,
                    warning_sink,
                )
            })
    })
}
