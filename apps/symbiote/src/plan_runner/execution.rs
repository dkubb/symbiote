//! Coordinator execution loop, budget stop handling, and in-memory plan runner.

use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use symbiote_adapter_cli::{
    ConcurrentCliWorkerPort, OrderedConcurrentCliWorkerPort, ProcessSpawner,
};
use symbiote_context::{Context, ContextStore};
use symbiote_event_log::{Accepted, EventId};
use symbiote_kernel::{
    CapabilityId, ExecutionView, Fact, JobId, JobPhase, ROOT_SCOPE_ID, RetrySafetyEvidence,
    RetryWitnessId, SessionId,
};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_plan::{CompiledPlan, PlanStepKind, TaskBinding};
use symbiote_runtime::{
    ArtifactStore, ContextStoreSink, Coordinator, DeterministicEnv, DrainWaitKind, EventLogStore,
    InMemoryArtifactStore, InMemoryEventLogStore, NoopContextSink, RuntimeError, TempIdPort,
    TickMode, TickOutcome,
};
use symbiote_scheduler::{
    Capacity, CausalFifoRanker, SchedulerPolicy, SessionDisposition, plan_submissions,
};

use crate::cli::{CatalogMode, MaxBlockedPolls, MaxTicks, PollIntervalMs, RunPlanOptions};
use crate::provenance::{
    DurableProvenanceIndex, GitCommitOid, WorktreeCommitProvenance, WorktreeCommitSpan,
    load_worktree_commit_span, probe_git_head_oid, record_worktree_commit_provenance,
};
use crate::session::{
    AppError, BudgetStopResumability, HaltKind, ScopeRollupList, build_starter_catalog,
    checked_context, checked_event_count, derive_final_context, starter_catalog_ids,
};

use super::ndjson::{
    WorkerTelemetryEvent, format_completed_ndjson, format_fact_progress_ndjson,
    format_fact_progress_ndjson_with_diagnostic, format_halted_ndjson,
    format_in_doubt_halted_ndjson, format_interrupted_ndjson, format_report_dropped_ndjson,
    format_report_refused_ndjson, format_steering_applied_ndjson, format_worker_telemetry_ndjson,
};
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
        Self { state_dir, artifacts, workdirs_by_transition, active_starts, pending_start: None }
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
            Fact::JobSucceeded { job, .. }
            | Fact::JobFailed { job, .. }
            | Fact::JobCancelled { job, .. } => {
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
    } else if view.is_root_exited() && view.is_all_scopes_drained() {
        Some(TerminalViewOutcome::Completed)
    } else {
        Some(TerminalViewOutcome::Halted(HaltKind::Idle))
    }
}

pub(super) struct AdmittedJobClassification {
    synthetic_in_doubt: Option<(JobId, Option<EventId>)>,
    external_in_doubt: Vec<InDoubtJobSummary>,
    in_flight_jobs: Vec<InDoubtJobSummary>,
    in_flight_cancel_requested: BTreeSet<JobId>,
}

pub(super) fn classify_admitted_jobs(
    view: symbiote_kernel::ExecutionView<'_>,
    compiled: &CompiledPlan,
) -> AdmittedJobClassification {
    let mut job_ids = BTreeSet::new();
    let mut evidence_by_job: BTreeMap<JobId, EventId> = BTreeMap::new();
    for event in view.event_log().accepted() {
        match event.payload() {
            Fact::JobCreated { job, .. } => {
                let _ = job_ids.insert(*job);
            }
            Fact::JobRetried { replacement, .. } => {
                let _ = job_ids.insert(*replacement);
            }
            Fact::RetryEvidenceRecorded { job, .. } => {
                let _ = evidence_by_job.insert(*job, event.id());
            }
            _ => {}
        }
    }

    let mut synthetic_in_doubt = None;
    let mut external_in_doubt = Vec::new();
    let mut in_flight_jobs = Vec::new();
    let mut in_flight_cancel_requested = BTreeSet::new();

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
            let is_synthetic = binding.is_some_and(|b| {
                matches!(b.kind(), PlanStepKind::PlanFork | PlanStepKind::PlanJoin)
            });
            if is_synthetic && !record.is_cancel_requested() {
                synthetic_in_doubt =
                    synthetic_in_doubt.or(Some((job_id, evidence_by_job.get(&job_id).copied())));
            } else {
                external_in_doubt.push(InDoubtJobSummary {
                    job_id,
                    scope_id: record.scope,
                    transition_id: record.transition,
                    task_id: binding.and_then(TaskBinding::task_id).cloned(),
                });
            }
        } else {
            if record.is_cancel_requested() {
                let _ = in_flight_cancel_requested.insert(job_id);
            }
            in_flight_jobs.push(InDoubtJobSummary {
                job_id,
                scope_id: record.scope,
                transition_id: record.transition,
                task_id: binding.and_then(TaskBinding::task_id).cloned(),
            });
        }
    }

    AdmittedJobClassification {
        synthetic_in_doubt,
        external_in_doubt,
        in_flight_jobs,
        in_flight_cancel_requested,
    }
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
    if admitted.synthetic_in_doubt.is_some() || !admitted.in_flight_jobs.is_empty() {
        return None;
    }
    Some(InDoubtJobList::from_proven_bounded(admitted.external_in_doubt))
}

pub(super) fn step_synthetic_in_doubt_recovery<S, C, W, A>(
    coord: &mut Coordinator<
        String,
        S,
        symbiote_atlas::InMemoryPatternCatalog<CapabilityId, GuardTag>,
        W,
        DeterministicEnv,
        CausalFifoRanker,
        C,
        A,
    >,
    compiled: &CompiledPlan,
) -> Result<Option<Accepted<Fact>>, AppError>
where
    S: EventLogStore,
    C: ContextStoreSink<String>,
    W: symbiote_runtime::WorkerPort<String>,
{
    let admitted = classify_admitted_jobs(coord.view(), compiled);
    let Some((job_id, existing_evidence)) = admitted.synthetic_in_doubt else {
        return Ok(None);
    };
    let accepted = if let Some(evidence_event) = existing_evidence {
        coord.retry_job(job_id, evidence_event)?
    } else {
        let witness_id = RetryWitnessId::from(job_id);
        coord.record_retry_evidence(job_id, RetrySafetyEvidence::typed_semantics(witness_id))?
    };
    Ok(Some(accepted))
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
        /// and zero unowned external `InDoubt` `Job`s before admitting a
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
            /// execution still has in-flight or unowned external `InDoubt`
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
/// and zero unowned external `InDoubt` `Job`s remain admitted.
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
) -> BudgetStopDisposition {
    match classify_terminal_view(view) {
        Some(TerminalViewOutcome::Completed) => return BudgetStopDisposition::Completed,
        Some(TerminalViewOutcome::Halted(kind)) => return BudgetStopDisposition::Halted(kind),
        None => {}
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

#[derive(Clone, Copy, Default)]
pub(super) struct LoopProgress {
    ticks: usize,
    pub(super) blocked_polls: BlockedPollCount,
}

pub(super) type PlanCoordinator<S, C, SP, Clk, T, A = InMemoryArtifactStore> = Coordinator<
    String,
    S,
    symbiote_atlas::InMemoryPatternCatalog<CapabilityId, GuardTag>,
    OrderedConcurrentCliWorkerPort<SP, Clk, T>,
    DeterministicEnv,
    CausalFifoRanker,
    C,
    A,
>;

pub(super) fn finish_budget_stop<S, C, SP, Clk, T, A>(
    coord: &mut PlanCoordinator<S, C, SP, Clk, T, A>,
    session_id: SessionId,
    params: &PlanLoopParams<'_>,
    trigger: BudgetTrigger,
    counts: LoopProgress,
    progress: &mut dyn FnMut(&str),
) -> Result<PlanRunSummary, AppError>
where
    S: EventLogStore,
    SP: ProcessSpawner,
    Clk: symbiote_runtime::ClockPort,
    T: TempIdPort,
{
    use symbiote_runtime::WorkerPort as _;

    let view = coord.view();
    match classify_budget_stop(
        view,
        params.compiled,
        *coord.policy(),
        StatePersistenceMode::from_state_dir(params.options.state_dir.as_ref()),
    ) {
        BudgetStopDisposition::Completed => {
            let exit_tokens = view.root_exit_tokens();
            finalize_plan_summary(
                params,
                session_id,
                coord,
                counts.ticks,
                counts.blocked_polls,
                &exit_tokens,
                progress,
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
                coord.worker_mut().send_cancel(job.job_id, signal);
            }
            progress(&format_in_doubt_halted_ndjson(&stranded));
            Err(AppError::JobsInDoubt(stranded))
        }
        BudgetStopDisposition::Stopped(verified_stop) => {
            Err(trigger.into_error(verified_stop.resumability()))
        }
    }
}

#[derive(Default)]
pub(super) struct TelemetryEmissionTracker {
    last_emitted: BTreeMap<JobId, (u64, u64)>,
}

impl TelemetryEmissionTracker {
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

fn emit_progressed_fact_inner(
    accepted: &Accepted<Fact>,
    compiled: &CompiledPlan,
    failure_diagnostic: Option<&symbiote_adapter_cli::CliFailureDiagnostic>,
    completed_telemetry: Option<symbiote_adapter_cli::WorkerProgressTelemetry>,
    telemetry: &mut TelemetryEmissionTracker,
    progress: &mut dyn FnMut(&str),
) {
    progress(&format_fact_progress_ndjson_with_diagnostic(accepted, compiled, failure_diagnostic));
    if let Fact::JobSucceeded { job, .. }
    | Fact::JobFailed { job, .. }
    | Fact::JobCancelled { job, .. } = accepted.payload()
    {
        telemetry.emit_completed(*job, completed_telemetry, progress);
    }
}

pub(super) fn emit_progressed_fact<SP, Clk, T>(
    accepted: &Accepted<Fact>,
    compiled: &CompiledPlan,
    worker: &ConcurrentCliWorkerPort<SP, Clk, T>,
    telemetry: &mut TelemetryEmissionTracker,
    progress: &mut dyn FnMut(&str),
) where
    SP: ProcessSpawner,
    Clk: symbiote_runtime::ClockPort,
    T: TempIdPort,
{
    let failure_diagnostic = match accepted.payload() {
        Fact::JobFailed { job, .. } => worker.failure_diagnostic(*job),
        _ => None,
    };
    let completed_telemetry = match accepted.payload() {
        Fact::JobSucceeded { job, .. }
        | Fact::JobFailed { job, .. }
        | Fact::JobCancelled { job, .. } => worker.completed_job_telemetry(*job),
        _ => None,
    };
    emit_progressed_fact_inner(
        accepted,
        compiled,
        failure_diagnostic,
        completed_telemetry,
        telemetry,
        progress,
    );
}

fn plan_interrupt_cancellations(admitted: &AdmittedJobClassification) -> Vec<(JobId, bool)> {
    admitted
        .in_flight_jobs
        .iter()
        .map(|job| (job.job_id, admitted.in_flight_cancel_requested.contains(&job.job_id)))
        .collect()
}

fn finish_interrupt_emission(
    persistence: StatePersistenceMode,
    cancelled_job_ids: &[JobId],
    progress: &mut dyn FnMut(&str),
) -> AppError {
    let resumability = match persistence {
        StatePersistenceMode::Durable => BudgetStopResumability::Resumable,
        StatePersistenceMode::Transient => BudgetStopResumability::Transient,
    };
    progress(&format_interrupted_ndjson(resumability, cancelled_job_ids));
    AppError::Interrupted { resumability }
}

fn handle_interrupt<S, C, SP, Clk, T, A>(
    coord: &mut PlanCoordinator<S, C, SP, Clk, T, A>,
    params: &PlanLoopParams<'_>,
    persistence: StatePersistenceMode,
    mut worktree_tracker: Option<&mut WorktreeProvenanceTracker<'_>>,
    telemetry: &mut TelemetryEmissionTracker,
    progress: &mut dyn FnMut(&str),
) -> Result<AppError, AppError>
where
    S: EventLogStore,
    C: ContextStoreSink<String>,
    SP: ProcessSpawner,
    Clk: symbiote_runtime::ClockPort,
    T: TempIdPort,
    A: ArtifactStore,
{
    use symbiote_runtime::WorkerPort as _;

    if !coord.steering_state().is_paused() {
        let paused = coord.pause_admissions()?;
        progress(&format_fact_progress_ndjson(&paused, params.compiled));
    }
    progress(&format_steering_applied_ndjson(
        coord.steering_state(),
        coord.pending_guidance().len(),
        None,
    ));
    let admitted = classify_admitted_jobs(coord.view(), params.compiled);
    let actions = plan_interrupt_cancellations(&admitted);
    let mut cancelled_job_ids = Vec::with_capacity(actions.len());
    for (job_id, already_requested) in actions {
        cancelled_job_ids.push(job_id);
        if already_requested {
            let signal = coord.view().cancel_requested_event(job_id).map_or(
                symbiote_runtime::CancelSignal::FenceRetired,
                symbiote_runtime::CancelSignal::Requested,
            );
            coord.worker_mut().send_cancel(job_id, signal);
        } else {
            let accepted = coord.request_cancel(job_id)?;
            progress(&format_fact_progress_ndjson(&accepted, params.compiled));
        }
    }
    let drain_cap = cancelled_job_ids.len().saturating_mul(3).saturating_add(4);
    for _ in 0..drain_cap {
        let TickOutcome::Progressed(accepted) = coord.tick_with_mode(TickMode::DrainOnly)? else {
            break;
        };
        WorktreeProvenanceTracker::on_progressed_fact_opt(
            worktree_tracker.as_deref_mut(),
            coord.view(),
            accepted.payload(),
        )?;
        emit_progressed_fact(
            &accepted,
            params.compiled,
            coord.worker().inner(),
            telemetry,
            progress,
        );
    }
    Ok(finish_interrupt_emission(persistence, &cancelled_job_ids, progress))
}

pub(super) fn check_normal_in_doubt_halt(
    view: symbiote_kernel::ExecutionView<'_>,
    compiled: &CompiledPlan,
    progress: &mut dyn FnMut(&str),
) -> Result<(), AppError> {
    let admitted = classify_admitted_jobs(view, compiled);
    if admitted.synthetic_in_doubt.is_none()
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
    clippy::type_complexity,
    reason = "internal helper handles non-generic tick outcome transitions without extra declarations"
)]
pub(super) fn apply_tick_outcome(
    outcome: TickOutcome,
    view: symbiote_kernel::ExecutionView<'_>,
    params: &PlanLoopParams<'_>,
    mode: LoopMode,
    counts: &mut LoopProgress,
    consecutive_blocked: &mut usize,
    emit_progressed: &mut dyn FnMut(&Accepted<Fact>, &mut dyn FnMut(&str)),
    wait: &mut dyn FnMut(DrainWaitKind, Duration),
    progress: &mut dyn FnMut(&str),
) -> Result<Option<Result<Vec<symbiote_kernel::KernelToken>, BudgetTrigger>>, AppError> {
    let blocked_limit = params.max_blocked_polls.as_usize();
    let poll_duration = Duration::from_millis(params.poll_ms.as_u64());
    match outcome {
        TickOutcome::Progressed(accepted) => {
            counts.ticks += 1;
            *consecutive_blocked = 0;
            emit_progressed(&accepted, progress);
            Ok(None)
        }
        TickOutcome::ReportRefused { id, reason } => {
            counts.ticks += 1;
            *consecutive_blocked = 0;
            progress(&format_report_refused_ndjson(id, &reason.to_string()));
            Ok(None)
        }
        TickOutcome::ReportDropped { job, cause } => {
            counts.ticks += 1;
            *consecutive_blocked = 0;
            progress(&format_report_dropped_ndjson(job, &cause));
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
            wait(wait_kind, poll_duration);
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

pub(super) fn drive_plan_coordinator<S, C, SP, Clk, T, A>(
    coord: &mut PlanCoordinator<S, C, SP, Clk, T, A>,
    session_id: SessionId,
    params: &PlanLoopParams<'_>,
    mut worktree_tracker: Option<&mut WorktreeProvenanceTracker<'_>>,
    interrupt: &AtomicBool,
    wait: &mut dyn FnMut(DrainWaitKind, Duration),
    progress: &mut dyn FnMut(&str),
) -> Result<PlanRunSummary, AppError>
where
    S: EventLogStore,
    C: ContextStoreSink<String>,
    SP: ProcessSpawner,
    Clk: symbiote_runtime::ClockPort,
    T: TempIdPort,
    A: ArtifactStore,
{
    let tick_limit = params.max_ticks.as_usize();
    let persistence = StatePersistenceMode::from_state_dir(params.options.state_dir.as_ref());
    let mut mode = LoopMode::Normal;
    let mut counts = LoopProgress::default();
    let mut consecutive_blocked: usize = 0;
    let mut telemetry = TelemetryEmissionTracker::default();

    loop {
        if interrupt.load(Ordering::Acquire) {
            return Err(handle_interrupt(
                coord,
                params,
                persistence,
                worktree_tracker,
                &mut telemetry,
                progress,
            )?);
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
                return finish_budget_stop(coord, session_id, params, trigger, counts, progress);
            }
            LoopMode::Normal => {
                if let Some(accepted) = step_synthetic_in_doubt_recovery(coord, params.compiled)? {
                    counts.ticks += 1;
                    consecutive_blocked = 0;
                    progress(&format_fact_progress_ndjson(&accepted, params.compiled));
                    continue;
                }
            }
            LoopMode::Draining(trigger) if !has_drain_work(coord.view(), params.compiled) => {
                return finish_budget_stop(coord, session_id, params, trigger, counts, progress);
            }
            LoopMode::Draining(_) => {}
        }

        let tick_mode =
            if matches!(mode, LoopMode::Normal) { TickMode::Normal } else { TickMode::DrainOnly };
        WorktreeProvenanceTracker::prepare_for_tick_opt(
            worktree_tracker.as_deref_mut(),
            coord.view(),
            *coord.policy(),
            tick_mode,
        );
        let outcome = coord.tick_with_mode(tick_mode)?;
        if matches!(outcome, TickOutcome::Blocked(_)) {
            let active = coord.worker().inner().active_job_telemetry();
            telemetry.emit_active(&active, progress);
        }
        if let TickOutcome::Progressed(ref accepted) = outcome {
            WorktreeProvenanceTracker::on_progressed_fact_opt(
                worktree_tracker.as_deref_mut(),
                coord.view(),
                accepted.payload(),
            )?;
        }
        match apply_tick_outcome(
            outcome,
            coord.view(),
            params,
            mode,
            &mut counts,
            &mut consecutive_blocked,
            &mut |accepted, progress_out| {
                emit_progressed_fact(
                    accepted,
                    params.compiled,
                    coord.worker().inner(),
                    &mut telemetry,
                    progress_out,
                );
            },
            wait,
            progress,
        )? {
            None => {}
            Some(Err(trigger)) => {
                return finish_budget_stop(coord, session_id, params, trigger, counts, progress);
            }
            Some(Ok(exit_tokens)) => {
                return finalize_plan_summary(
                    params,
                    session_id,
                    coord,
                    counts.ticks,
                    counts.blocked_polls,
                    &exit_tokens,
                    progress,
                );
            }
        }
    }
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
) -> Result<PlanRunSummary, AppError> {
    let splices_admitted = snapshot
        .accepted
        .iter()
        .filter(|accepted| matches!(accepted.payload(), Fact::SpliceAdmitted { .. }))
        .count();

    crate::session::log_execution_soft_limits(view, contexts, &mut std::io::stderr());
    let final_context = derive_final_context(contexts, exit_tokens)?;
    let scope_rollup = ScopeRollupList::from_proven_bounded(view.scope_rollup());
    let ticks = checked_event_count("ticks", progress_ticks)?;
    let accepted_events = checked_event_count("accepted_events", snapshot.accepted.len())?;
    let rejected_events = checked_event_count("rejected_events", snapshot.rejected.len())?;
    let splices_admitted = checked_event_count("splices_admitted", splices_admitted)?;
    let task_count = checked_event_count("task_count", params.compiled.task_order().len())?;

    progress(&format_completed_ndjson(
        session_id,
        progress_ticks,
        blocked_polls.as_u64(),
        snapshot.accepted.len(),
    ));

    Ok(PlanRunSummary {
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
    })
}

pub(super) fn finalize_plan_summary<S, C, W, A>(
    params: &PlanLoopParams<'_>,
    session_id: SessionId,
    coord: &Coordinator<
        String,
        S,
        symbiote_atlas::InMemoryPatternCatalog<CapabilityId, GuardTag>,
        W,
        DeterministicEnv,
        CausalFifoRanker,
        C,
        A,
    >,
    progress_ticks: usize,
    blocked_polls: BlockedPollCount,
    exit_tokens: &[symbiote_kernel::KernelToken],
    progress: &mut dyn FnMut(&str),
) -> Result<PlanRunSummary, AppError>
where
    S: EventLogStore,
{
    let snapshot = coord.store().load_snapshot().map_err(RuntimeError::Store)?;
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
    )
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
    Clk: symbiote_runtime::ClockPort,
    T: TempIdPort,
>(
    params: &PlanLoopParams<'_>,
    worker: OrderedConcurrentCliWorkerPort<S, Clk, T>,
    interrupt: &AtomicBool,
    wait: &mut dyn FnMut(DrainWaitKind, Duration),
    progress: &mut dyn FnMut(&str),
) -> Result<PlanRunSummary, AppError> {
    let initial_context = initial_plan_context(params.options)?;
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
    let started = coord.start_session(
        session_id,
        params.compiled.workflow().clone(),
        initial_context,
        GuardTag::const_new::<1>(),
    )?;
    progress(&format_fact_progress_ndjson(&started, params.compiled));
    drive_plan_coordinator(&mut coord, session_id, params, None, interrupt, wait, progress)
}
