//! A worker that sends many reports which the kernel refuses, with good ones behind them.
//!
//! Refusals are stored, but only so many of one job, and only so many, and so much text, in one
//! log. After that the coordinator drops them. Each session sends its reports with or without
//! numbers, and its log has room for few or for many refusals. The coordinator dies now and
//! then, also before the worker knows that its report was settled.
//!
//! Oracles:
//! - every report is settled exactly once and in order, and no good one is dropped;
//! - a refusal is stored while there is room for it, and each limit is kept;
//! - a dropped report is told with its job, its reason, and the limit that it met;
//! - the last stored refusal of a job says that later ones are not stored;
//! - the store agrees with the state of the coordinator after each report.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use symbiote_atlas::{InMemoryPatternCatalog, sequence};
use symbiote_context::{Context, ContextStore};
use symbiote_event_log::{EventCapacity, EventId};
use symbiote_kernel::{CapabilityId, EpochMillis, JobId, SessionId};
use symbiote_petri::GuardTag;
use symbiote_runtime::{
    CancelSignal, Coordinator, DeterministicEnv, DispatchedJob, InMemoryEventLogStore,
    JobDeadlineTarget, JobReportCursor, JobReportSeq, MAX_STORED_REFUSALS_PER_JOB,
    OrderedWorkerPort, ProducerProvenance, RefusalLimit, ReportDropCause, ReportOrderError,
    SequencedWorkerReport, SessionBinding, SteeringGuidance, TickOutcome, WORKER_PRODUCER,
    WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport, WorkerRetentionState,
    WorkerSessionContextSlot, WorkerSessionError, verify_worker_session_binding,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use symbiote_sim::{OracleError, SimError, SimRng, check_store_parity};

const SESSIONS: usize = 4;
const MAX_TICKS: usize = 1_000;
/// More than the text that the coordinator puts before the reason of a stored refusal.
const NOTE_BYTES: usize = 160;

/// Counters returned by [`run_noisy_report_chaos`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct NoisyReportReport {
    jobs: usize,
    stored: usize,
    over_job_limit: usize,
    over_log_count: usize,
    over_log_bytes: usize,
    crashes: usize,
    lost_acknowledgements: usize,
}

pub(crate) const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

pub(crate) fn check(holds: bool, field: &'static str) -> Result<(), SimError> {
    if holds { Ok(()) } else { Err(fail(field)) }
}

/// The jobs and the session of a worker, without any reports.
#[derive(Debug, Clone)]
struct Jobs {
    session: WorkerSessionContextSlot<String>,
    owned: BTreeSet<JobId>,
    dispatched: Vec<JobId>,
    cancels: Vec<(JobId, CancelSignal)>,
    now: Option<EpochMillis>,
    /// The deadline of the job that is dispatched next.
    next_deadline: Option<EpochMillis>,
}

impl WorkerPort<String> for Jobs {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        let _new = self.owned.insert(job.job_id);
        self.dispatched.push(job.job_id);
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId, signal: CancelSignal) {
        self.cancels.push((job, signal));
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        None
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        None
    }

    fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<String>> {
        None
    }

    fn acknowledge_report(&mut self, _job: JobId) {}

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        None
    }

    fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
        None
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.owned.contains(&job) {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    fn next_job_deadline(&self, _target: JobDeadlineTarget) -> Option<EpochMillis> {
        self.next_deadline
    }

    fn producer_provenance(&self, _job: &DispatchedJob<String>) -> ProducerProvenance {
        ProducerProvenance::Synthetic
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        self.now
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn retention_state(&self) -> WorkerRetentionState {
        if self.owned.is_empty() {
            WorkerRetentionState::Clean
        } else {
            WorkerRetentionState::RetainingWork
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
        self.session.bind_or_verify_with_state(binding, initial_context, self.retention_state())
    }

    fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: JobReportCursor) {}

    fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[SteeringGuidance]) {}
}

/// A worker that sends the reports in `plain` without numbers, and all others with them.
#[derive(Debug, Clone)]
pub(crate) struct Noisy {
    numbered: OrderedWorkerPort<Jobs, String>,
    plain: VecDeque<WorkerReport<String>>,
    /// If the front of `plain` was given out and not settled yet.
    is_held: bool,
}

impl Noisy {
    pub(crate) fn new() -> Self {
        let jobs = Jobs {
            session: WorkerSessionContextSlot::new(),
            owned: BTreeSet::new(),
            dispatched: Vec::new(),
            cancels: Vec::new(),
            now: None,
            next_deadline: None,
        };
        Self { numbered: OrderedWorkerPort::new(jobs), plain: VecDeque::new(), is_held: false }
    }

    /// Jobs that were dispatched, in order.
    pub(crate) fn dispatched(&self) -> &[JobId] {
        &self.numbered.inner().dispatched
    }

    /// Cancel signals that the worker got, in order.
    pub(crate) fn cancels(&self) -> &[(JobId, CancelSignal)] {
        &self.numbered.inner().cancels
    }

    pub(crate) const fn set_time(&mut self, now: Option<EpochMillis>) {
        self.numbered.inner_mut().now = now;
    }

    pub(crate) const fn set_next_deadline(&mut self, deadline: Option<EpochMillis>) {
        self.numbered.inner_mut().next_deadline = deadline;
    }

    /// Another worker that owns the same jobs and holds no reports yet.
    pub(crate) fn successor(&self) -> Result<Self, SimError> {
        let mut next = Self::new();
        if let (Some(binding), Some(context)) =
            (self.session_binding(), self.session_initial_context())
        {
            let bound = next.numbered.bind_session_with_context(binding, context);
            check(bound.is_ok(), "noisy_successor_not_bound")?;
        }
        let jobs = self.numbered.inner();
        next.numbered.inner_mut().owned.clone_from(&jobs.owned);
        next.numbered.inner_mut().dispatched.clone_from(&jobs.dispatched);
        Ok(next)
    }

    pub(crate) fn enqueue_numbered(
        &mut self,
        sent: SequencedWorkerReport<String>,
    ) -> Result<(), ReportOrderError> {
        self.numbered.enqueue_sequenced_report(sent)
    }

    pub(crate) fn send(
        &mut self,
        report: WorkerReport<String>,
        number: Option<JobReportSeq>,
    ) -> Result<(), SimError> {
        let Some(seq) = number else {
            self.plain.push_back(report);
            return Ok(());
        };
        let taken = self.enqueue_numbered(SequencedWorkerReport { seq, report });
        check(taken.is_ok(), "noisy_number_not_taken")
    }
}

impl WorkerPort<String> for Noisy {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.numbered.dispatch(job)
    }

    fn send_cancel(&mut self, job: JobId, signal: CancelSignal) {
        self.numbered.send_cancel(job, signal);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        let report = self.poll_durable_report()?;
        self.acknowledge_report(report.job_id());
        Some(report)
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        let Some(report) = self.plain.front() else {
            return self.numbered.poll_durable_report();
        };
        self.is_held = true;
        Some(report.clone())
    }

    fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<String>> {
        self.numbered.poll_sequenced_report()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        if !self.is_held {
            self.numbered.acknowledge_report(job);
        } else if self.plain.front().is_some_and(|held| held.job_id() == job) {
            self.is_held = false;
            drop(self.plain.pop_front());
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        if self.is_held {
            self.plain.front().cloned()
        } else {
            self.numbered.unacknowledged_report()
        }
    }

    fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
        if self.is_held { None } else { self.numbered.unacknowledged_report_seq() }
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        self.numbered.job_ownership(job)
    }

    fn next_job_deadline(&self, target: JobDeadlineTarget) -> Option<EpochMillis> {
        self.numbered.next_job_deadline(target)
    }

    fn producer_provenance(&self, job: &DispatchedJob<String>) -> ProducerProvenance {
        self.numbered.producer_provenance(job)
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        self.numbered.current_epoch_millis()
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.numbered.session_binding()
    }

    fn retention_state(&self) -> WorkerRetentionState {
        self.numbered.retention_state()
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        self.numbered.verify_session_binding(expected)
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        self.numbered.bind_session(binding)
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        self.numbered.session_initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.numbered.verify_session_binding_with_context(expected, initial_context)
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.numbered.bind_session_with_context(binding, initial_context)
    }

    fn restore_job_report_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
        self.numbered.restore_job_report_cursor(job, cursor);
    }

    fn deliver_steering_guidance(&mut self, job: JobId, guidance: &[SteeringGuidance]) {
        self.numbered.deliver_steering_guidance(job, guidance);
    }
}

pub(crate) type NoisyCoordinator = Coordinator<
    String,
    InMemoryEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    Noisy,
    DeterministicEnv,
    CausalFifoRanker,
>;

pub(crate) const fn policy() -> SchedulerPolicy<CausalFifoRanker> {
    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker)
}

/// What the limits allow, and what is stored.
#[derive(Debug)]
struct Refusals {
    /// Stored for each job since the coordinator was made.
    of_job: BTreeMap<JobId, u32>,
    stored: usize,
    bytes: usize,
    room: usize,
    room_bytes: usize,
}

impl Refusals {
    /// Check that the refused report of `job` had the outcome that the limits ask for.
    fn settle(
        &mut self,
        coord: &NoisyCoordinator,
        job: JobId,
        told: &TickOutcome,
        report: &mut NoisyReportReport,
    ) -> Result<(), SimError> {
        let of_job = self.of_job.entry(job).or_insert(0);
        let job_is_full = *of_job >= MAX_STORED_REFUSALS_PER_JOB;
        let reasons = coord.store().rejected_reasons();
        match told {
            TickOutcome::ReportRefused { id, reason } => {
                let (last_id, text) = reasons.last().ok_or_else(|| fail("noisy_refusal_lost"))?;
                *of_job += 1;
                self.stored += 1;
                self.bytes += text.len();
                report.stored += 1;
                check(!job_is_full, "noisy_job_limit_passed")?;
                let is_in_room = self.stored <= self.room && self.bytes <= self.room_bytes;
                check(is_in_room, "noisy_log_limit_passed")?;
                let reason = reason.to_string();
                check(last_id == id && text.ends_with(&reason), "noisy_other_refusal_stored")?;
                check(
                    text.contains("later ones are not stored")
                        == (*of_job == MAX_STORED_REFUSALS_PER_JOB),
                    "noisy_last_refusal_not_marked",
                )?;
            }
            TickOutcome::ReportDropped {
                job: told_job,
                cause: ReportDropCause::RefusalNotStored { limit, reason },
            } => {
                check(*told_job == job, "noisy_drop_names_other_job")?;
                let reason = reason.to_string();
                check(!reason.is_empty(), "noisy_drop_without_reason")?;
                let has_no_count = self.stored >= self.room;
                let has_no_bytes = self.bytes + reason.len() + NOTE_BYTES > self.room_bytes;
                match limit {
                    RefusalLimit::Job => {
                        report.over_job_limit += 1;
                        check(job_is_full, "noisy_dropped_below_job_limit")?;
                    }
                    RefusalLimit::Log => {
                        report.over_log_count += usize::from(has_no_count);
                        report.over_log_bytes += usize::from(!has_no_count);
                        check(
                            !job_is_full && (has_no_count || has_no_bytes),
                            "noisy_dropped_below_log_limit",
                        )?;
                    }
                }
            }
            TickOutcome::Progressed(_)
            | TickOutcome::Blocked(_)
            | TickOutcome::Stuck(_)
            | TickOutcome::Completed(_)
            | TickOutcome::Idle
            | TickOutcome::ReportDropped { cause: ReportDropCause::NumberUsed { .. }, .. } => {
                return Err(fail("noisy_refusal_not_told"));
            }
        }
        check(reasons.len() == self.stored, "noisy_refusal_count")
    }
}

/// Reports that the worker still has to send, each with whether it is a good one.
type Script = VecDeque<(WorkerReport<String>, bool)>;

/// What the worker sends for `job`: good reports, with refused ones about any known job between.
fn script(rng: &mut SimRng, known: &[JobId], job: JobId) -> Result<Script, SimError> {
    let mut sent = VecDeque::from([(WorkerReport::Started { job }, true)]);
    let refused = if rng.chance_percent(40) { 33 + rng.next_usize_below(20) } else { 5 };
    let noisy = known[rng.next_usize_below(known.len())];
    // Nobody asked for a cancel, so no event is one.
    let cancel_event = EventId::try_new(1, 1).map_err(|_| fail("noisy_fixture"))?;
    for _ in 0..refused {
        let report = if rng.chance_percent(50) {
            WorkerReport::CancelAcknowledged { job: noisy, cancel_event }
        } else {
            WorkerReport::Reconciled { job: noisy }
        };
        sent.push_back((report, false));
    }
    let success = WorkerReport::Succeeded {
        job,
        outcome: GuardTag::const_new::<1>(),
        context_delta: vec![format!("o{}", job.as_u64())],
        expansion: None,
    };
    sent.push_back((success, true));
    Ok(sent)
}

/// One session, with the reports that its worker still has to send.
struct World {
    coord: NoisyCoordinator,
    has_numbers: bool,
    numbers: BTreeMap<JobId, u64>,
    current: Option<(JobId, Script)>,
    refusals: Refusals,
}

impl World {
    fn new(rng: &mut SimRng, jobs: usize) -> Result<Self, SimError> {
        let capability = |i: usize| u16::try_from(40 + i).ok().and_then(CapabilityId::try_from_u16);
        let net = sequence((0..jobs).filter_map(capability).collect())
            .map_err(|_| fail("noisy_fixture"))?;
        let room = if rng.chance_percent(40) {
            EventCapacity::try_from_usize(1 + rng.next_usize_below(40))
                .unwrap_or(EventCapacity::MAX)
        } else {
            EventCapacity::MAX
        };
        let room_bytes =
            if rng.chance_percent(30) { 200 + rng.next_usize_below(3_000) } else { 1 << 20 };
        let mut coord: NoisyCoordinator = Coordinator::new(
            InMemoryEventLogStore::with_rejected_limits(room, room_bytes),
            InMemoryPatternCatalog::new(),
            Noisy::new(),
            DeterministicEnv::new(),
            policy(),
            ContextStore::new(),
        );
        let init = Context::try_new(vec!["root".to_owned()]).unwrap_or_default();
        drop(
            coord
                .start_session(SessionId::const_new::<1>(), net, init, GuardTag::const_new::<1>())
                .map_err(SimError::Runtime)?,
        );
        Ok(Self {
            coord,
            has_numbers: rng.chance_percent(50),
            numbers: BTreeMap::new(),
            current: None,
            refusals: Refusals {
                of_job: BTreeMap::new(),
                stored: 0,
                bytes: 0,
                room: room.as_usize(),
                room_bytes,
            },
        })
    }

    fn known(&self) -> Vec<JobId> {
        self.coord.worker().dispatched().to_vec()
    }

    /// Give the worker the reports of a job that has just started.
    fn send_reports(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let known = self.known();
        let Some(job) = known.last().copied() else { return Ok(()) };
        if self.current.as_ref().is_some_and(|(running, _)| *running == job) {
            return Ok(());
        }
        let is_done = self.current.as_ref().is_none_or(|(_, left)| left.is_empty());
        check(is_done, "noisy_job_ended_early")?;
        let sent = script(rng, &known, job)?;
        for (report, _) in &sent {
            let number = if self.has_numbers {
                let last = self.numbers.entry(report.job_id()).or_insert(0);
                *last += 1;
                Some(JobReportSeq::try_from_u64(*last).ok_or_else(|| fail("noisy_fixture"))?)
            } else {
                None
            };
            self.coord.worker_mut().send(report.clone(), number)?;
        }
        self.current = Some((job, sent));
        Ok(())
    }

    /// One tick. Gives `true` when the session is complete.
    fn step(&mut self, rng: &mut SimRng, report: &mut NoisyReportReport) -> Result<bool, SimError> {
        self.send_reports(rng)?;
        let mut before = self.coord.worker().clone();
        let outcome = self.coord.tick().map_err(SimError::Runtime)?;
        let is_accepted = match &outcome {
            TickOutcome::Progressed(event)
                if *event.id().producer() == WORKER_PRODUCER.as_u16() =>
            {
                true
            }
            TickOutcome::ReportRefused { .. } | TickOutcome::ReportDropped { .. } => false,
            TickOutcome::Completed(_) => {
                let is_done = self.current.as_ref().is_some_and(|(_, left)| left.is_empty());
                check(is_done, "noisy_report_missing")?;
                return Ok(true);
            }
            TickOutcome::Stuck(_) => return Err(fail("noisy_session_stuck")),
            TickOutcome::Progressed(_) | TickOutcome::Blocked(_) | TickOutcome::Idle => {
                return Ok(false);
            }
        };
        let (_, left) = self.current.as_mut().ok_or_else(|| fail("noisy_no_job"))?;
        let (sent, is_good) = left.pop_front().ok_or_else(|| fail("noisy_report_repeated"))?;
        check(before.poll_durable_report().as_ref() == Some(&sent), "noisy_other_report")?;
        check(is_accepted == is_good, "noisy_wrong_outcome")?;
        let held = self.coord.worker().unacknowledged_report();
        check(held.is_none(), "noisy_report_not_acknowledged")?;
        if !is_good {
            self.refusals.settle(&self.coord, sent.job_id(), &outcome, report)?;
        }
        check_store_parity(&self.coord.view(), self.coord.store()).map_err(SimError::Oracle)?;
        if rng.chance_percent(4) {
            let is_lost = rng.chance_percent(50);
            self.crash(is_lost.then_some(before))?;
            report.crashes += 1;
            report.lost_acknowledgements += usize::from(is_lost);
            // Without a number nobody can know that this report was refused before.
            if is_lost
                && !is_good
                && !self.has_numbers
                && let Some((_, left)) = self.current.as_mut()
            {
                left.push_front((sent, is_good));
            }
        }
        Ok(false)
    }

    /// The coordinator dies. The worker lives on, in the state `worker` if that is given.
    fn crash(&mut self, worker: Option<Noisy>) -> Result<(), SimError> {
        let worker = worker.unwrap_or_else(|| self.coord.worker().clone());
        self.coord = Coordinator::recover(
            self.coord.store().clone(),
            InMemoryPatternCatalog::new(),
            worker,
            DeterministicEnv::new(),
            policy(),
            self.coord.contexts().clone(),
        )
        .map_err(SimError::Runtime)?;
        self.refusals.of_job.clear();
        Ok(())
    }
}

/// Run sessions whose worker sends many reports that the kernel refuses.
pub(crate) fn run_noisy_report_chaos(seed: u64) -> Result<NoisyReportReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x0067_0067);
    let mut report = NoisyReportReport::default();
    for _ in 0..SESSIONS {
        let jobs = 2 + rng.next_usize_below(3);
        let mut world = World::new(&mut rng, jobs)?;
        let mut is_complete = false;
        for _tick in 0..MAX_TICKS {
            is_complete = world.step(&mut rng, &mut report)?;
            if is_complete {
                break;
            }
        }
        check(is_complete, "noisy_session_too_long")?;
        check(world.known().len() == jobs, "noisy_job_missing")?;
        report.jobs += jobs;
    }
    Ok(report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-36`).
#[test]
fn noisy_workers_reach_each_limit_and_lose_no_good_report() {
    let mut total = NoisyReportReport::default();
    for seed in 1u64..=12 {
        let report = run_noisy_report_chaos(seed);
        assert!(report.is_ok(), "noisy report seed {seed}: {report:?}");
        let report = report.unwrap_or_default();
        total.jobs += report.jobs;
        total.stored += report.stored;
        total.over_job_limit += report.over_job_limit;
        total.over_log_count += report.over_log_count;
        total.over_log_bytes += report.over_log_bytes;
        total.crashes += report.crashes;
        total.lost_acknowledgements += report.lost_acknowledgements;
    }
    let least = [
        total.jobs,
        total.stored,
        total.over_job_limit,
        total.over_log_count,
        total.over_log_bytes,
        total.crashes,
        total.lost_acknowledgements,
    ];
    assert!(least.iter().all(|count| *count > 0), "{total:?}");
}
