//! Precondition-aware kernel command fuzzer targeting every refusal class.
//!
//! Starts a session on a purpose-built workflow (fork, two-dependency composite,
//! single-dependency composite, guarded branch, exit) and drives `ExecutionState`
//! directly with valid progress commands and stratified near-valid mutants.
//! Verifies:
//! - `apply` vs `apply_with_contexts` differential parity,
//! - `apply_with_contexts_and_persist` failure atomicity,
//! - one matching fact per accepted command + step invariants + periodic replay parity,
//! - refusals leave accepted log and `StateFingerprint` bit-identical and consume
//!   fresh IDs (until rejected-ID cap),
//! - `restore_rejected` conflict/cap, capacity-limited replay, tampered causal-swap
//!   rejection, view query refusals, and end-of-episode replay confluence.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};

use symbiote_atlas::sequence;
use symbiote_context::{Context, ContextId, ContextStore};
use symbiote_event_log::{Accepted, CausalRecord, EventCapacity, EventId, Proposal, Refusal};
use symbiote_kernel::{
    CapabilityId, Command, CompositeEntryRejectionReason, ExecutionState, ExecutionView, Fact,
    FailureKind, JobId, JobPhase, KernelError, ROOT_SCOPE_ID, ReadyTransition, RetrySafetyEvidence,
    RetryWitnessId, RevisionId, ScopeInstanceId, SessionId, SpliceAdmissibility,
};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};
use symbiote_runtime::EventLogSnapshot;
use symbiote_scheduler::Capacity;
use symbiote_sim::{
    OracleError, SimError, SimRng, StateFingerprint, check_step_invariants_with_contexts,
    verify_replay_confluence_with_contexts,
};

use super::{any_deadline, any_producer_descriptor, any_rejection_reason, any_run_salt};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct KernelFuzzStats {
    pub(super) refusal_kinds: BTreeSet<String>,
    pub(super) state_classes: BTreeSet<u64>,
    pub(super) accepted: usize,
    pub(super) refused: usize,
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

pub(super) fn refusal_kind(r: &Refusal<KernelError>) -> String {
    let head = |s: String| -> String { s.split(['(', ' ', '{']).next().unwrap_or("").to_owned() };
    match r {
        Refusal::DomainRejected(e) => match e {
            KernelError::CompositeEntryContextMismatch { expected, .. } => {
                format!(
                    "CompositeEntryContextMismatch/{}",
                    if expected.is_some() { "Some" } else { "None" }
                )
            }
            KernelError::Petri(fe) => format!("Petri/{}", head(format!("{fe:?}"))),
            KernelError::SpliceRejected(se) => {
                format!("SpliceRejected/{}", head(format!("{se:?}")))
            }
            KernelError::Context(ce) => format!("Context/{ce:?}"),
            other @ (KernelError::SessionAlreadyStarted
            | KernelError::SessionNotStarted
            | KernelError::UnknownScope(_)
            | KernelError::ScopeAlreadyExists(_)
            | KernelError::CannotExitRootScope
            | KernelError::MissingExitToken { .. }
            | KernelError::UnknownJob(_)
            | KernelError::DuplicateJob(_)
            | KernelError::ExpectedAtomicTransition(_)
            | KernelError::ExpectedCompositeTransition(_)
            | KernelError::CompositeEntryStillAdmissible { .. }
            | KernelError::InvalidPhaseTransition { .. }
            | KernelError::CancelAlreadyRequested(_)
            | KernelError::CancelNotRequested(_)
            | KernelError::CancelRequestMismatch { .. }
            | KernelError::ObservedCancellationForbidsSuccess(_)
            | KernelError::InvalidObservedCancelFailure { .. }
            | KernelError::RetryEvidenceNotFound { .. }
            | KernelError::RetryEvidenceLimitExceeded { .. }
            | KernelError::CancelRequestedForbidsRetry(_)
            | KernelError::LateNotificationRequiresTerminalPredecessor { .. }
            | KernelError::LateNotificationLimitExceeded { .. }
            | KernelError::SessionLateNotificationLimitExceeded { .. }
            | KernelError::PendingExpansionNotFound { .. }
            | KernelError::RevisionNotStrictlyIncreasing { .. }
            | KernelError::SpliceStillAdmissible { .. }
            | KernelError::MissingContext(_)
            | KernelError::JobOutputNotMonotonic { .. }
            | KernelError::ReplayLogMismatch(_)
            | KernelError::EventIdConflict(_)
            | KernelError::EventLogCapacityExceeded
            | KernelError::AdmissionsPaused
            | KernelError::InvalidSteeringTransition { .. }
            | KernelError::SteeringGuidanceQueueFull { .. }
            | KernelError::UnknownSession(_)
            | KernelError::SessionWorkflowMismatch { .. }
            | KernelError::SessionNotActive { .. }
            | KernelError::InvalidSessionTransition { .. }
            | KernelError::SessionNotReadyToComplete(_)
            | KernelError::ContextOwnedByAnotherSession { .. }
            | KernelError::CrossSessionTokenMix { .. }
            | KernelError::SessionContextNotMonotonic { .. }) => head(format!("{other:?}")),
        },
        other @ (Refusal::RepeatedAcceptedId(_)
        | Refusal::RepeatedRejectedId(_)
        | Refusal::MissingCause(_)
        | Refusal::NonMonotonicProducerCause { .. }
        | Refusal::CapacityExceeded) => format!("Refusal/{}", head(format!("{other:?}"))),
    }
}

pub(super) fn state_class(view: ExecutionView<'_>) -> u64 {
    let mut scopes: Vec<String> = view
        .scope_rollup()
        .iter()
        .map(|r| {
            let marking: Vec<(u16, usize)> = view
                .scope_marking(r.scope_id)
                .map_or_default(|m| m.places().map(|(p, t)| (p.as_u16(), t.len())).collect());
            format!(
                "{}|{}|{:?}|{:?}|{}|{:?}",
                r.open_jobs,
                r.completed_jobs,
                r.output_state,
                r.drain_state,
                r.parent.is_some(),
                marking
            )
        })
        .collect();
    scopes.sort();
    let mut h = DefaultHasher::new();
    scopes.hash(&mut h);
    view.created_jobs().len().hash(&mut h);
    view.admission_count().hash(&mut h);
    view.pending_expansions().len().hash(&mut h);
    view.is_root_exited().hash(&mut h);
    view.unmatched_guarded_tokens().len().hash(&mut h);
    h.finish()
}

fn pid(n: u16) -> PlaceId {
    PlaceId::try_from_u16(n).unwrap_or(PlaceId::const_new::<1>())
}

fn tid(n: u16) -> TransitionId {
    TransitionId::try_from_u16(n).unwrap_or(TransitionId::const_new::<1>())
}

fn cap(n: u64) -> CapabilityId {
    CapabilityId::try_from_u16(u16::try_from(n).unwrap_or(1))
        .unwrap_or(CapabilityId::const_new::<1>())
}

fn gt(n: u16) -> GuardTag {
    GuardTag::try_from_u16(n).unwrap_or(GuardTag::const_new::<1>())
}

fn jid(n: u64) -> JobId {
    JobId::try_from_u64(n.max(1)).unwrap_or(JobId::const_new::<1>())
}

fn target_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let child = sequence(vec![cap(3)]).ok()?;
    let dep = |p: u16| InputPort::dependency(pid(p), None);
    let trs = vec![
        Transition::try_atomic(tid(1), vec![dep(1)], vec![pid(2), pid(3)], cap(1)).ok()?,
        Transition::try_atomic(tid(2), vec![dep(3)], vec![pid(4)], cap(2)).ok()?,
        Transition::try_atomic(tid(8), vec![dep(2)], vec![pid(9)], cap(8)).ok()?,
        Transition::try_composite(tid(3), vec![dep(9), dep(4)], vec![pid(5)], child.clone())
            .ok()?,
        Transition::try_composite(tid(4), vec![dep(5)], vec![pid(6)], child).ok()?,
        Transition::try_atomic(
            tid(5),
            vec![InputPort::dependency(pid(6), Some(gt(1)))],
            vec![pid(7)],
            cap(4),
        )
        .ok()?,
        Transition::try_atomic(
            tid(6),
            vec![InputPort::dependency(pid(6), Some(gt(2)))],
            vec![pid(7)],
            cap(5),
        )
        .ok()?,
        Transition::try_atomic(tid(7), vec![dep(7)], vec![pid(8)], cap(6)).ok()?,
    ];
    let net = PetriNet::try_new((1..=9).map(pid).collect(), trs).ok()?;
    WorkflowNet::try_new(net, pid(1), pid(8), vec![]).ok()
}

fn fact_matches(c: &Command, f: &Fact) -> bool {
    matches!(
        (c, f),
        (Command::StartSession { .. }, Fact::SessionStarted { .. })
            | (Command::CreateJob { .. }, Fact::JobCreated { .. })
            | (Command::EnterComposite { .. }, Fact::CompositeEntered { .. })
            | (Command::RejectCompositeEntry { .. }, Fact::CompositeEntryRejected { .. })
            | (Command::ExitComposite { .. }, Fact::CompositeExited { .. })
            | (Command::SubmitJob { .. }, Fact::JobSubmitted { .. })
            | (
                Command::MarkRunning { .. } | Command::ReconcileRunning { .. },
                Fact::JobRunning { .. }
            )
            | (Command::MarkInDoubt { .. }, Fact::JobInDoubt { .. })
            | (Command::RecordRetryEvidence { .. }, Fact::RetryEvidenceRecorded { .. })
            | (Command::RetryJob { .. }, Fact::JobRetried { .. })
            | (Command::RequestCancel { .. }, Fact::CancelRequested { .. })
            | (Command::AcknowledgeCancel { .. }, Fact::CancelAcknowledged { .. })
            | (Command::ReportSuccess { .. }, Fact::JobSucceeded { .. })
            | (Command::ReportFailure { .. }, Fact::JobFailed { .. } | Fact::JobCancelled { .. })
            | (Command::RecordLateNotification { .. }, Fact::LateNotificationRecorded { .. })
            | (Command::AdmitSplice { .. }, Fact::SpliceAdmitted { .. })
            | (Command::RejectSplice { .. }, Fact::SpliceRejected { .. })
            | (
                Command::PauseAdmissions | Command::PauseSessionAdmissions { .. },
                Fact::AdmissionsPaused { .. }
            )
            | (
                Command::ResumeAdmissions | Command::ResumeSessionAdmissions { .. },
                Fact::AdmissionsResumed { .. }
            )
            | (
                Command::QueueSteeringGuidance { .. }
                    | Command::QueueSessionSteeringGuidance { .. },
                Fact::SteeringGuidanceQueued { .. }
            )
            | (Command::CompleteSession { .. }, Fact::SessionCompleted { .. })
            | (Command::CancelSession { .. }, Fact::SessionCancelled { .. })
            | (Command::UpdateSessionContext { .. }, Fact::ContextUpdated { .. })
    )
}

fn is_context_only_refusal(cmd: &Command, rejected_full: bool, err: &Refusal<KernelError>) -> bool {
    let checks_context = matches!(
        cmd,
        Command::StartSession { .. }
            | Command::EnterComposite { .. }
            | Command::RejectCompositeEntry { .. }
            | Command::ReportSuccess { .. }
            | Command::UpdateSessionContext { .. }
    );
    let refused = matches!(
        err,
        Refusal::DomainRejected(
            KernelError::MissingContext(_)
                | KernelError::JobOutputNotMonotonic { .. }
                | KernelError::Context(_)
                | KernelError::CompositeEntryContextMismatch { .. }
                | KernelError::CompositeEntryStillAdmissible { .. }
                | KernelError::SessionContextNotMonotonic { .. }
        )
    );
    checks_context && (refused || (rejected_full && matches!(err, Refusal::CapacityExceeded)))
}

struct World {
    state: ExecutionState,
    contexts: ContextStore<String>,
    rng: SimRng,
    seq: BTreeMap<u16, u64>,
    jobs: Vec<JobId>,
    next_job: u64,
    next_scope: u64,
    marker: u64,
    max_events: EventCapacity,
    stats: KernelFuzzStats,
    accepted_since_replay: usize,
}

impl World {
    fn fresh_id(&mut self) -> Result<EventId, SimError> {
        let p = if self.rng.chance_percent(20) { 2 } else { 1 };
        let s = self.seq.entry(p).or_insert(0);
        *s += 2;
        EventId::try_new(p, *s).or(Err(fail("ktarget_event_id")))
    }

    fn intern(&mut self, items: Vec<String>) -> ContextId {
        let ctx = Context::try_new(items).unwrap_or_default();
        self.contexts.intern(ctx).unwrap_or(ContextId::const_new::<1>())
    }

    fn mark(&mut self) -> String {
        self.marker += 1;
        format!("m{}", self.marker)
    }

    fn probe_persist_atomicity(
        &self,
        id: EventId,
        cmd: &Command,
        before_rej: usize,
    ) -> Result<(), SimError> {
        let mut probe = self.state.clone();
        let mut called = false;
        let r = probe.apply_with_contexts_and_persist(
            Proposal::new(id, cmd.clone()),
            &self.contexts,
            |_| {
                called = true;
                Err::<(), &str>("io")
            },
        );
        let repeat_ok =
            matches!(r, Ok(Err(Refusal::RepeatedAcceptedId(_) | Refusal::RepeatedRejectedId(_))));
        let capped_ok = !called
            && before_rej >= self.state.event_log().max_rejected().as_usize()
            && matches!(r, Ok(Err(Refusal::CapacityExceeded)));
        if probe != self.state || !(r.is_err() || repeat_ok || capped_ok) || (r.is_err() != called)
        {
            return Err(fail("ktarget_persist_failure_mutated"));
        }
        Ok(())
    }

    fn verify_accepted(
        &mut self,
        id: EventId,
        cmd_copy: &Command,
        before_len: usize,
        before_rej: usize,
        acc: &Accepted<Fact>,
    ) -> Result<(), SimError> {
        self.stats.accepted += 1;
        if self.state.event_log().len() != before_len + 1
            || acc.id() != id
            || !fact_matches(cmd_copy, acc.payload())
            || self.state.event_log().rejected().len() != before_rej
        {
            return Err(fail("ktarget_one_fact_per_transition"));
        }
        match acc.payload() {
            Fact::JobCreated { job, .. } => self.jobs.push(*job),
            Fact::JobRetried { replacement, .. } => self.jobs.push(*replacement),
            Fact::SpliceRejected { reason, .. } => {
                let _new =
                    self.stats.refusal_kinds.insert(format!("Fact/SpliceRejected/{reason:?}"));
            }
            Fact::SessionStarted { .. }
            | Fact::CompositeEntered { .. }
            | Fact::CompositeEntryRejected { .. }
            | Fact::CompositeExited { .. }
            | Fact::JobSubmitted { .. }
            | Fact::JobRunning { .. }
            | Fact::JobInDoubt { .. }
            | Fact::RetryEvidenceRecorded { .. }
            | Fact::CancelRequested { .. }
            | Fact::CancelAcknowledged { .. }
            | Fact::JobSucceeded { .. }
            | Fact::JobFailed { .. }
            | Fact::JobCancelled { .. }
            | Fact::LateNotificationRecorded { .. }
            | Fact::SpliceAdmitted { .. }
            | Fact::AdmissionsPaused { .. }
            | Fact::AdmissionsResumed { .. }
            | Fact::SteeringGuidanceQueued { .. }
            | Fact::SessionCompleted { .. }
            | Fact::SessionCancelled { .. }
            | Fact::ContextUpdated { .. } => {}
        }
        check_step_invariants_with_contexts(
            &self.state.view(),
            &self.contexts,
            Capacity::const_new::<1024>(),
        )
        .map_err(SimError::Oracle)?;
        self.accepted_since_replay += 1;
        if self.accepted_since_replay >= 8 {
            self.accepted_since_replay = 0;
            self.replay_parity()?;
        }
        let _new = self.stats.state_classes.insert(state_class(self.state.view()));
        if self.rng.chance_percent(10) {
            self.probe_view_queries()?;
        }
        Ok(())
    }

    fn verify_refused(
        &mut self,
        id: EventId,
        cmd_copy: Command,
        before: (&StateFingerprint, usize, usize, bool),
        refusal: &Refusal<KernelError>,
    ) -> Result<(), SimError> {
        let (before_fp, before_len, before_rej, was_fresh) = before;
        self.stats.refused += 1;
        let _new = self.stats.refusal_kinds.insert(refusal_kind(refusal));
        if refusal.to_string().is_empty() {
            return Err(fail("ktarget_display"));
        }
        let after_fp = StateFingerprint::from_view(&self.state.view());
        if &after_fp != before_fp || self.state.event_log().len() != before_len {
            return Err(fail("ktarget_refusal_mutated_state"));
        }
        let repeat =
            matches!(refusal, Refusal::RepeatedAcceptedId(_) | Refusal::RepeatedRejectedId(_));
        if repeat == was_fresh {
            return Err(fail("ktarget_repeat_classification"));
        }
        let cap_full = !repeat && before_rej >= self.state.event_log().max_rejected().as_usize();
        let want_rej = if repeat || cap_full { before_rej } else { before_rej + 1 };
        if self.state.event_log().rejected().len() != want_rej
            || (!repeat && !cap_full && !self.state.event_log().contains_rejected(id))
            || (cap_full
                && (*refusal != Refusal::CapacityExceeded
                    || self.state.event_log().contains_rejected(id)))
        {
            return Err(fail("ktarget_refused_id_not_consumed"));
        }
        if !repeat && !cap_full && self.rng.chance_percent(15) {
            let again = self.state.apply_with_contexts(Proposal::new(id, cmd_copy), &self.contexts);
            if again != Err(Refusal::RepeatedRejectedId(id))
                || StateFingerprint::from_view(&self.state.view()) != *before_fp
            {
                return Err(fail("ktarget_reproposal"));
            }
            let _new = self.stats.refusal_kinds.insert("Refusal/RepeatedRejectedId".to_owned());
        }
        Ok(())
    }

    fn propose(&mut self, id: EventId, cmd: Command) -> Result<bool, SimError> {
        let before_fp = StateFingerprint::from_view(&self.state.view());
        let before_len = self.state.event_log().len();
        let before_rej = self.state.event_log().rejected().len();
        let was_fresh = !self.state.event_log().contains_accepted(id)
            && !self.state.event_log().contains_rejected(id);
        let cmd_copy = cmd.clone();
        if self.rng.chance_percent(10) {
            self.probe_persist_atomicity(id, &cmd, before_rej)?;
        }
        let plain = self.state.clone().apply(Proposal::new(id, cmd.clone()));
        let out = self.state.apply_with_contexts(Proposal::new(id, cmd), &self.contexts);
        let rejected_full = before_rej >= self.state.event_log().max_rejected().as_usize();
        let agree = match (&plain, &out) {
            (Ok(a), Ok(b)) => a == b,
            (Err(a), Err(b)) => {
                a == b
                    || (is_context_only_refusal(&cmd_copy, rejected_full, b)
                        && !matches!(a, Refusal::DomainRejected(_)))
            }
            (Ok(_), Err(b)) => is_context_only_refusal(&cmd_copy, rejected_full, b),
            (Err(_), Ok(_)) => false,
        };
        if !agree {
            return Err(fail("ktarget_apply_vs_contexts"));
        }
        match out {
            Ok(acc) => {
                self.verify_accepted(id, &cmd_copy, before_len, before_rej, &acc)?;
                Ok(true)
            }
            Err(refusal) => {
                self.verify_refused(
                    id,
                    cmd_copy,
                    (&before_fp, before_len, before_rej, was_fresh),
                    &refusal,
                )?;
                Ok(false)
            }
        }
    }

    fn replay_parity(&self) -> Result<(), SimError> {
        let accepted = self.state.event_log().accepted();
        let replayed = ExecutionState::replay_with_contexts_and_max_events(
            accepted,
            &self.contexts,
            self.max_events,
        )
        .map_err(|e| SimError::Oracle(OracleError::ReplayFailed(e)))?;
        if StateFingerprint::from_view(&replayed.view())
            != StateFingerprint::from_view(&self.state.view())
        {
            return Err(fail("ktarget_replay_parity"));
        }
        Ok(())
    }

    fn collect_job_stages(&self) -> (Vec<(JobId, u8)>, BTreeMap<JobId, EventId>) {
        let view = self.state.view();
        let mut job_cmds = Vec::new();
        for &j in &self.jobs {
            let Some(rec) = view.job(j) else { continue };
            match rec.phase() {
                JobPhase::Created => job_cmds.push((j, 0)),
                JobPhase::Submitted => job_cmds.push((j, 1)),
                JobPhase::Running if rec.is_cancel_requested() => job_cmds.push((j, 3)),
                JobPhase::Running => job_cmds.push((j, 2)),
                JobPhase::InDoubt => job_cmds.push((j, 4)),
                JobPhase::CancelObserved => job_cmds.push((j, 5)),
                JobPhase::Succeeded
                | JobPhase::Failed
                | JobPhase::Cancelled
                | JobPhase::Retried => {}
            }
        }
        let evidence_by_job = view
            .event_log()
            .accepted()
            .iter()
            .filter_map(|a| match a.payload() {
                Fact::RetryEvidenceRecorded { job, .. } => Some((*job, a.id())),
                Fact::SessionStarted { .. }
                | Fact::JobCreated { .. }
                | Fact::CompositeEntered { .. }
                | Fact::CompositeEntryRejected { .. }
                | Fact::CompositeExited { .. }
                | Fact::JobSubmitted { .. }
                | Fact::JobRunning { .. }
                | Fact::JobInDoubt { .. }
                | Fact::JobRetried { .. }
                | Fact::CancelRequested { .. }
                | Fact::CancelAcknowledged { .. }
                | Fact::JobSucceeded { .. }
                | Fact::JobFailed { .. }
                | Fact::JobCancelled { .. }
                | Fact::LateNotificationRecorded { .. }
                | Fact::SpliceAdmitted { .. }
                | Fact::SpliceRejected { .. }
                | Fact::AdmissionsPaused { .. }
                | Fact::AdmissionsResumed { .. }
                | Fact::SteeringGuidanceQueued { .. }
                | Fact::SessionCompleted { .. }
                | Fact::SessionCancelled { .. }
                | Fact::ContextUpdated { .. } => None,
            })
            .collect();
        (job_cmds, evidence_by_job)
    }

    fn progress_candidates(&mut self) -> Vec<Command> {
        let view = self.state.view();
        let mut out = Vec::new();
        for r in view.ready_atomic_transitions() {
            out.push(Command::CreateJob {
                scope: r.scope,
                job: jid(self.next_job),
                transition: r.transition,
                selected_indices: r.selected_indices.clone(),
            });
        }
        let mut entry_cmds = Vec::new();
        for r in view.ready_composite_entries() {
            match view.derive_composite_entry_input(&r, &self.contexts) {
                Ok(input) => entry_cmds.push((r, Some(input.context.items().to_vec()))),
                Err(KernelError::Context(_)) => entry_cmds.push((r, None)),
                Err(_) => {}
            }
        }
        for &(scope, idx) in &view.ready_composite_exits() {
            out.push(Command::ExitComposite { child_scope: scope, exit_token_index: idx });
        }
        for (scope, ev) in view.pending_expansions() {
            if let Some(SpliceAdmissibility::Admissible) =
                view.pending_splice_admissibility(scope, ev)
            {
                match view.highest_revision().next() {
                    None => out.push(Command::RejectSplice { scope, source_result_event: ev }),
                    Some(next) => {
                        let jump = match self.rng.next_usize_below(40) {
                            0 => RevisionId::try_from_u64(9_223_372_036_854_775_807),
                            1 => RevisionId::try_from_u64(9_223_372_036_854_775_806),
                            _ => None,
                        };
                        out.push(Command::AdmitSplice {
                            scope,
                            source_result_event: ev,
                            new_revision: jump.filter(|j| *j > next).unwrap_or(next),
                        });
                    }
                }
            } else {
                out.push(Command::RejectSplice { scope, source_result_event: ev });
                out.push(Command::AdmitSplice {
                    scope,
                    source_result_event: ev,
                    new_revision: view
                        .highest_revision()
                        .next()
                        .unwrap_or(RevisionId::const_new::<1>()),
                });
            }
        }
        let (job_cmds, evidence_by_job) = self.collect_job_stages();
        for (r, ctx) in entry_cmds {
            match ctx {
                Some(items) => {
                    let id = self.intern(items);
                    out.push(Command::EnterComposite {
                        parent_scope: r.scope,
                        child_scope: ScopeInstanceId::try_from_u64(self.next_scope)
                            .unwrap_or(ROOT_SCOPE_ID),
                        transition: r.transition,
                        selected_indices: r.selected_indices.clone(),
                        entry_context_id: id,
                    });
                }
                None => out.push(Command::RejectCompositeEntry {
                    parent_scope: r.scope,
                    transition: r.transition,
                    selected_indices: r.selected_indices.clone(),
                    reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                }),
            }
        }
        self.push_job_progress_commands(&mut out, &job_cmds, &evidence_by_job);
        out
    }

    fn push_job_progress_commands(
        &mut self,
        out: &mut Vec<Command>,
        job_cmds: &[(JobId, u8)],
        evidence_by_job: &BTreeMap<JobId, EventId>,
    ) {
        for &(j, stage) in job_cmds {
            let cmd = match stage {
                0 if self.rng.chance_percent(2) => {
                    Command::ReportFailure { job: j, reason: FailureKind::Cancelled }
                }
                0 => Command::SubmitJob {
                    job: j,
                    deadline_epoch_ms: any_deadline(&mut self.rng),
                    producer_descriptor_id: any_producer_descriptor(&mut self.rng),
                },
                1 if self.rng.chance_percent(4) => Command::RequestCancel { job: j },
                1 => Command::MarkRunning { job: j },
                2 => match self.rng.next_usize_below(30) {
                    0 => Command::MarkInDoubt { job: j },
                    1 => Command::RequestCancel { job: j },
                    2 => Command::ReportFailure { job: j, reason: FailureKind::CapabilityError },
                    _ => self.success(j, false),
                },
                3 => {
                    let request = self.state.view().cancel_requested_event(j);
                    let named = request.filter(|_| self.rng.chance_percent(80));
                    let Some(cancel_event) = named.or_else(|| EventId::try_new(1, 1).ok()) else {
                        continue;
                    };
                    Command::AcknowledgeCancel { job: j, cancel_event }
                }
                4 => match evidence_by_job.get(&j) {
                    Some(&ev) if self.rng.chance_percent(70) => Command::RetryJob {
                        superseded: j,
                        replacement: jid(self.next_job),
                        evidence_event: ev,
                    },
                    _ if self.rng.chance_percent(30) => Command::ReconcileRunning { job: j },
                    _ => Command::RecordRetryEvidence {
                        job: j,
                        evidence: RetrySafetyEvidence::typed_semantics(
                            RetryWitnessId::const_new::<7>(),
                        ),
                    },
                },
                _ => Command::ReportFailure {
                    job: j,
                    reason: if self.rng.chance_percent(50) {
                        FailureKind::Cancelled
                    } else {
                        FailureKind::TimedOut
                    },
                },
            };
            out.push(cmd);
        }
    }

    fn success(&mut self, j: JobId, force_expansion: bool) -> Command {
        let input = self
            .state
            .derive_effective_input(j, &self.contexts)
            .map_or_default(|e| e.context().items().to_vec());
        let extra = match self.rng.next_usize_below(10) {
            0 | 1 => 0,
            2..=4 => 120 + self.rng.next_usize_below(20),
            _ => 1,
        };
        let mut items = input;
        for _ in 0..extra {
            let m = self.mark();
            if items.len() < 256 {
                items.push(m);
            }
        }
        let ctx = self.intern(items);
        let expansion = if force_expansion || self.rng.chance_percent(15) {
            let n =
                if self.rng.chance_percent(40) { 250 } else { 1 + self.rng.next_usize_below(2) };
            sequence(vec![cap(7); n]).ok()
        } else {
            None
        };
        let tag = match self.rng.next_usize_below(10) {
            0 => gt(3),
            1..=4 => gt(2),
            _ => gt(1),
        };
        Command::ReportSuccess {
            job: j,
            outcome: tag,
            output_context_id: ctx,
            proposed_expansion: expansion,
        }
    }

    fn jobs_in(&self, pred: impl Fn(JobPhase, bool) -> bool) -> Vec<JobId> {
        let view = self.state.view();
        self.jobs
            .iter()
            .copied()
            .filter(|j| view.job(*j).is_some_and(|r| pred(r.phase(), r.is_cancel_requested())))
            .collect()
    }

    fn pick<T: Clone>(&mut self, v: &[T]) -> Option<T> {
        (!v.is_empty()).then(|| v[self.rng.next_usize_below(v.len())].clone())
    }

    #[allow(
        clippy::too_many_lines,
        reason = "stratified structural mutant dispatch across 15 error classes"
    )]
    fn mutant_structural(
        &mut self,
        k: usize,
        atomics: &[ReadyTransition],
        composites: &[ReadyTransition],
        child_scopes: &[ScopeInstanceId],
        existing_ctx: ContextId,
    ) -> Option<Command> {
        match k {
            0 => Some(Command::StartSession {
                session: SessionId::const_new::<2>(),
                workflow: target_workflow()?,
                initial_context_id: existing_ctx,
                entry_outcome: gt(1),
                run_salt: any_run_salt(&mut self.rng),
            }),
            1 => Some(Command::CreateJob {
                scope: ScopeInstanceId::try_from_u64(9_999).unwrap_or(ROOT_SCOPE_ID),
                job: jid(self.next_job),
                transition: tid(1),
                selected_indices: vec![0],
            }),
            2 => {
                let r = self.pick(composites)?;
                let existing = *child_scopes.first().unwrap_or(&ROOT_SCOPE_ID);
                Some(Command::EnterComposite {
                    parent_scope: r.scope,
                    child_scope: existing,
                    transition: r.transition,
                    selected_indices: r.selected_indices,
                    entry_context_id: existing_ctx,
                })
            }
            3 => Some(Command::ExitComposite { child_scope: ROOT_SCOPE_ID, exit_token_index: 0 }),
            4 => {
                let s = self.pick(child_scopes)?;
                Some(Command::ExitComposite { child_scope: s, exit_token_index: 7 })
            }
            5 => Some(Command::SubmitJob {
                job: jid(888_888),
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
            }),
            6 => {
                let r = self.pick(atomics)?;
                let j = self.pick(&self.jobs.clone())?;
                Some(Command::CreateJob {
                    scope: r.scope,
                    job: j,
                    transition: r.transition,
                    selected_indices: r.selected_indices,
                })
            }
            7 => {
                let r = self.pick(composites)?;
                Some(Command::CreateJob {
                    scope: r.scope,
                    job: jid(self.next_job),
                    transition: r.transition,
                    selected_indices: r.selected_indices,
                })
            }
            8 => {
                let r = self.pick(atomics)?;
                Some(Command::EnterComposite {
                    parent_scope: r.scope,
                    child_scope: ScopeInstanceId::try_from_u64(self.next_scope)
                        .unwrap_or(ROOT_SCOPE_ID),
                    transition: r.transition,
                    selected_indices: r.selected_indices,
                    entry_context_id: existing_ctx,
                })
            }
            9 | 10 => {
                let r = self.pick(composites)?;
                let wrong = if k == 9 {
                    existing_ctx
                } else {
                    self.intern(vec![self.marker.to_string(), "wrong".to_owned()])
                };
                Some(Command::EnterComposite {
                    parent_scope: r.scope,
                    child_scope: ScopeInstanceId::try_from_u64(self.next_scope)
                        .unwrap_or(ROOT_SCOPE_ID),
                    transition: r.transition,
                    selected_indices: r.selected_indices,
                    entry_context_id: wrong,
                })
            }
            11 => {
                let r = self.pick(composites)?;
                Some(Command::RejectCompositeEntry {
                    parent_scope: r.scope,
                    transition: r.transition,
                    selected_indices: r.selected_indices,
                    reason: any_rejection_reason(&mut self.rng),
                })
            }
            12 => {
                let r = self.pick(atomics)?;
                Some(Command::RejectCompositeEntry {
                    parent_scope: r.scope,
                    transition: r.transition,
                    selected_indices: r.selected_indices,
                    reason: any_rejection_reason(&mut self.rng),
                })
            }
            13 => {
                let all: Vec<ReadyTransition> =
                    atomics.iter().chain(composites.iter()).cloned().collect();
                let r = self.pick(&all)?;
                let mut idx = r.selected_indices;
                match self.rng.next_usize_below(4) {
                    0 => idx.push(0),
                    1 => idx[0] = 50,
                    2 if idx.len() >= 2 => idx[1] = idx[0],
                    _ => {
                        return Some(Command::CreateJob {
                            scope: r.scope,
                            job: jid(self.next_job),
                            transition: tid(4_000),
                            selected_indices: idx,
                        });
                    }
                }
                Some(Command::CreateJob {
                    scope: r.scope,
                    job: jid(self.next_job),
                    transition: r.transition,
                    selected_indices: idx,
                })
            }
            _ => {
                let guarded: Vec<ReadyTransition> = atomics
                    .iter()
                    .filter(|r| r.transition == tid(5) || r.transition == tid(6))
                    .cloned()
                    .collect();
                let r = self.pick(&guarded)?;
                let other = if r.transition == tid(5) { tid(6) } else { tid(5) };
                Some(Command::CreateJob {
                    scope: r.scope,
                    job: jid(self.next_job),
                    transition: other,
                    selected_indices: r.selected_indices,
                })
            }
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "stratified lifecycle mutant dispatch across 20 error classes"
    )]
    fn mutant_lifecycle(
        &mut self,
        k: usize,
        composites: &[ReadyTransition],
        exits: &[(ScopeInstanceId, usize)],
        pending: &[(ScopeInstanceId, EventId)],
        scope_meta: (RevisionId, &[ScopeInstanceId], &[EventId], ContextId),
    ) -> Option<Command> {
        let (rev, child_scopes, accepted_ids, existing_ctx) = scope_meta;
        match k {
            15 => Some(Command::MarkRunning {
                job: self.pick(&self.jobs_in(|p, _| p == JobPhase::Created))?,
            }),
            16 => Some(Command::RequestCancel {
                job: self.pick(
                    &self.jobs_in(|p, c| c && matches!(p, JobPhase::Submitted | JobPhase::Running)),
                )?,
            }),
            17 => Some(Command::AcknowledgeCancel {
                job: self.pick(&self.jobs_in(|p, c| p == JobPhase::Running && !c))?,
                cancel_event: EventId::try_new(1, 1).ok()?,
            }),
            18 => {
                let j = self.pick(&self.jobs_in(|p, _| p == JobPhase::CancelObserved))?;
                Some(self.success(j, false))
            }
            19 => Some(Command::ReportFailure {
                job: self.pick(&self.jobs_in(|p, _| p == JobPhase::CancelObserved))?,
                reason: FailureKind::CapabilityError,
            }),
            20 => Some(Command::RetryJob {
                superseded: self.pick(&self.jobs_in(|p, _| p == JobPhase::InDoubt))?,
                replacement: jid(self.next_job),
                evidence_event: self.pick(accepted_ids)?,
            }),
            21 => Some(Command::RecordLateNotification {
                job: self.pick(&self.jobs_in(|p, _| {
                    !matches!(p, JobPhase::Retried | JobPhase::Failed | JobPhase::Cancelled)
                }))?,
                detail: "early".to_owned(),
            }),
            22 => Some(Command::AdmitSplice {
                scope: ROOT_SCOPE_ID,
                source_result_event: self.pick(accepted_ids)?,
                new_revision: rev.next()?,
            }),
            23 => {
                let (scope, ev) = self.pick(pending)?;
                Some(Command::AdmitSplice { scope, source_result_event: ev, new_revision: rev })
            }
            24 => {
                let (scope, ev) = self.pick(pending)?;
                Some(Command::AdmitSplice {
                    scope,
                    source_result_event: ev,
                    new_revision: rev.next()?,
                })
            }
            25 => {
                let (scope, ev) = self.pick(pending)?;
                Some(Command::RejectSplice { scope, source_result_event: ev })
            }
            26 => Some(Command::ReportSuccess {
                job: self.pick(&self.jobs_in(|p, _| p == JobPhase::Running))?,
                outcome: gt(1),
                output_context_id: ContextId::try_from_u64(9_000_000)
                    .unwrap_or(ContextId::const_new::<1>()),
                proposed_expansion: None,
            }),
            27 => {
                let j = self.pick(&self.jobs_in(|p, _| p == JobPhase::Running))?;
                let bad = self.intern(vec!["not-a-prefix".to_owned()]);
                Some(Command::ReportSuccess {
                    job: j,
                    outcome: gt(1),
                    output_context_id: bad,
                    proposed_expansion: None,
                })
            }
            28 => {
                let j = self.pick(&self.jobs_in(|p, _| p == JobPhase::Running))?;
                Some(self.success(j, true))
            }
            29 => Some(Command::ReportFailure {
                job: self.pick(&self.jobs_in(|p, _| p == JobPhase::Submitted))?,
                reason: FailureKind::ValidationRejected,
            }),
            30 => Some(Command::RetryJob {
                superseded: self.pick(&self.jobs.clone())?,
                replacement: self.pick(&self.jobs.clone())?,
                evidence_event: self.pick(accepted_ids)?,
            }),
            32 => {
                let (scope, ev) = self.pick(pending)?;
                let other =
                    child_scopes.iter().copied().chain([ROOT_SCOPE_ID]).find(|s| *s != scope)?;
                Some(if self.rng.chance_percent(50) {
                    Command::AdmitSplice {
                        scope: other,
                        source_result_event: ev,
                        new_revision: rev.next()?,
                    }
                } else {
                    Command::RejectSplice { scope: other, source_result_event: ev }
                })
            }
            33 => {
                let r = self.pick(composites)?;
                Some(Command::EnterComposite {
                    parent_scope: r.scope,
                    child_scope: ScopeInstanceId::try_from_u64(self.next_scope)
                        .unwrap_or(ROOT_SCOPE_ID),
                    transition: r.transition,
                    selected_indices: r.selected_indices,
                    entry_context_id: ContextId::try_from_u64(9_000_001).unwrap_or(existing_ctx),
                })
            }
            34 => Some(Command::ExitComposite {
                child_scope: ScopeInstanceId::try_from_u64(9_998).unwrap_or(ROOT_SCOPE_ID),
                exit_token_index: 0,
            }),
            _ => {
                let s = self.pick(exits)?;
                Some(Command::ExitComposite { child_scope: s.0, exit_token_index: s.1 })
            }
        }
    }

    fn mutant(&mut self, k: usize) -> Option<Command> {
        let view = self.state.view();
        let atomics = view.ready_atomic_transitions();
        let composites = view.ready_composite_entries();
        let exits = view.ready_composite_exits();
        let pending = view.pending_expansions();
        let rev = view.highest_revision();
        let child_scopes: Vec<ScopeInstanceId> =
            view.scope_rollup().iter().filter(|r| r.parent.is_some()).map(|r| r.scope_id).collect();
        let accepted_ids: Vec<EventId> =
            view.event_log().accepted().iter().map(Accepted::id).collect();
        let existing_ctx =
            self.contexts.entries().first().map_or(ContextId::const_new::<1>(), |(i, _)| *i);
        if k <= 14 {
            self.mutant_structural(k, &atomics, &composites, &child_scopes, existing_ctx)
        } else {
            self.mutant_lifecycle(
                k,
                &composites,
                &exits,
                &pending,
                (rev, &child_scopes, &accepted_ids, existing_ctx),
            )
        }
    }

    fn probe_view_queries(&self) -> Result<(), SimError> {
        let view = self.state.view();
        let ghost = jid(777_777);
        if self.state.derive_effective_input(ghost, &self.contexts)
            != Err(KernelError::UnknownJob(ghost))
        {
            return Err(fail("ktarget_effective_input_unknown_job"));
        }
        for r in view.ready_atomic_transitions() {
            if view.derive_composite_entry_input(&r, &self.contexts)
                != Err(KernelError::ExpectedCompositeTransition(r.transition))
            {
                return Err(fail("ktarget_entry_input_on_atomic"));
            }
        }
        for (scope, ev) in view.pending_expansions() {
            for other in view.scope_rollup().iter().map(|r| r.scope_id).filter(|s| *s != scope) {
                if view.pending_splice_admissibility(other, ev).is_some() {
                    return Err(fail("ktarget_splice_admissibility_wrong_scope"));
                }
            }
        }
        Ok(())
    }
}

const MUTANT_KINDS: usize = 35;

fn check_episode_recovery_oracles(w: &mut World, seed: u64) -> Result<(), SimError> {
    let accepted: Vec<_> = w.state.event_log().accepted().to_vec();
    if let Some(last) = accepted.last() {
        let mut probe = w.state.clone();
        match probe.restore_rejected(last.id()) {
            Err(e @ KernelError::EventIdConflict(i))
                if i == last.id() && !e.to_string().is_empty() =>
            {
                let _new = w.stats.refusal_kinds.insert("EventIdConflict".to_owned());
            }
            _ => return Err(fail("ktarget_event_id_conflict")),
        }
        let fresh = EventId::try_new(7, seed % 1_000_000 + 1).unwrap_or(last.id());
        let rejected_full = !probe.event_log().contains_rejected(fresh)
            && probe.event_log().rejected().len() >= probe.event_log().max_rejected().as_usize();
        if rejected_full {
            if probe.restore_rejected(fresh) != Err(KernelError::EventLogCapacityExceeded)
                || probe.event_log().contains_rejected(fresh)
            {
                return Err(fail("ktarget_restore_rejected_cap"));
            }
        } else if probe.restore_rejected(fresh).is_err()
            || probe.restore_rejected(fresh).is_err()
            || probe.apply(Proposal::new(
                fresh,
                Command::SubmitJob {
                    job: jid(1),
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                },
            )) != Err(Refusal::RepeatedRejectedId(fresh))
        {
            return Err(fail("ktarget_restore_rejected"));
        }
        if let Some(short_cap) = EventCapacity::try_from_usize(accepted.len() - 1) {
            match ExecutionState::replay_with_contexts_and_max_events(
                &accepted,
                &w.contexts,
                short_cap,
            ) {
                Err(e @ KernelError::ReplayLogMismatch(i))
                    if i == last.id() && !e.to_string().is_empty() =>
                {
                    let _new = w.stats.refusal_kinds.insert("ReplayLogMismatch".to_owned());
                }
                _ => return Err(fail("ktarget_replay_capacity")),
            }
        }
    }
    let dependent: Vec<usize> = (0..accepted.len().saturating_sub(1))
        .filter(|&i| accepted[i + 1].payload().causes().contains(&accepted[i].id()))
        .collect();
    if let Some(i) = w.pick(&dependent) {
        let mut tampered = accepted.clone();
        tampered.swap(i, i + 1);
        match ExecutionState::replay_with_contexts(&tampered, &w.contexts) {
            Err(e) => {
                let _new = w
                    .stats
                    .refusal_kinds
                    .insert(format!("Replay/{}", refusal_kind(&Refusal::DomainRejected(e))));
            }
            Ok(_) => return Err(fail("ktarget_tampered_replay_accepted")),
        }
    }
    w.replay_parity()?;
    let snapshot = EventLogSnapshot {
        accepted,
        rejected: w.state.event_log().rejected().iter().copied().collect(),
    };
    let _conf = verify_replay_confluence_with_contexts(&snapshot, &w.contexts, seed, 3)
        .map_err(SimError::Oracle)?;
    Ok(())
}

fn run_episode(w: &mut World, seed: u64, budget: &mut usize) -> Result<(), SimError> {
    let Some(workflow) = target_workflow() else {
        return Err(fail("ktarget_workflow"));
    };
    if w.rng.chance_percent(30) {
        let id = w.fresh_id()?;
        let _ok = w.propose(
            id,
            Command::SubmitJob {
                job: jid(1),
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
            },
        )?;
    }
    let init = w.intern(vec!["root".to_owned()]);
    let id = w.fresh_id()?;
    if !w.propose(
        id,
        Command::StartSession {
            session: SessionId::const_new::<1>(),
            workflow,
            initial_context_id: init,
            entry_outcome: gt(1),
            run_salt: None,
        },
    )? {
        return Err(fail("ktarget_start"));
    }
    let mut stalled = 0usize;
    let cap = 80 + w.rng.next_usize_below(80);
    for _ in 0..cap {
        if *budget == 0 || stalled >= 3 {
            break;
        }
        *budget -= 1;
        let id = w.fresh_id()?;
        let cmd = if w.rng.chance_percent(60) {
            let c = w.progress_candidates();
            if c.is_empty() {
                stalled += 1;
                None
            } else {
                stalled = 0;
                Some(c[w.rng.next_usize_below(c.len())].clone())
            }
        } else {
            let mut order: Vec<usize> = (0..MUTANT_KINDS).collect();
            w.rng.shuffle(&mut order);
            order.into_iter().find_map(|k| w.mutant(k))
        };
        let Some(cmd) = cmd else { continue };
        let is_create = matches!(cmd, Command::CreateJob { job, .. } if job == jid(w.next_job))
            || matches!(cmd, Command::RetryJob { replacement, .. } if replacement == jid(w.next_job));
        let is_enter = matches!(cmd, Command::EnterComposite { .. });
        let id = match w.rng.next_usize_below(40) {
            0 => EventId::try_new(1, 1 + 2 * (w.rng.next_u64() % 3)).unwrap_or(id),
            1 => w.state.event_log().accepted().last().map_or(id, Accepted::id),
            _ => id,
        };
        let ok = w.propose(id, cmd)?;
        if ok && is_create {
            w.next_job += 1;
        }
        if ok && is_enter {
            w.next_scope += 1;
        }
    }
    check_episode_recovery_oracles(w, seed)
}

pub(super) fn run_kernel_targeted_fuzz(seed: u64) -> Result<KernelFuzzStats, SimError> {
    let mut w = World {
        state: ExecutionState::new(),
        contexts: ContextStore::new(),
        rng: SimRng::from_u64(seed ^ 0x4b7a_76e7_0000_0001),
        seq: BTreeMap::new(),
        jobs: Vec::new(),
        next_job: 1,
        next_scope: 2,
        marker: 0,
        max_events: EventCapacity::MAX,
        stats: KernelFuzzStats::default(),
        accepted_since_replay: 0,
    };
    let mut budget: usize = 320;
    let mut episode = 0u64;
    while budget > 0 {
        episode += 1;
        w.max_events = if w.rng.chance_percent(12) {
            EventCapacity::try_from_usize(12 + w.rng.next_usize_below(30))
                .unwrap_or(EventCapacity::MAX)
        } else {
            EventCapacity::MAX
        };
        w.state = ExecutionState::with_max_events(w.max_events);
        w.jobs.clear();
        w.accepted_since_replay = 0;
        run_episode(&mut w, seed.wrapping_add(episode), &mut budget)?;
    }
    Ok(w.stats)
}
