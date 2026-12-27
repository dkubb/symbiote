//! Cancelled jobs whose workers acknowledge, and then end late or not at all.
//!
//! Up to three jobs run at once under one simulated clock, some with a deadline. They are
//! cancelled while they run, acknowledge the right request, an unknown one, or that of another
//! job, and send their ends in any order, too early, twice, or only after a long time. The clock
//! moves by a random step, or to one millisecond before a limit, or exactly to it. The
//! coordinator dies now and then, also before the worker knows that its report was settled.
//!
//! A small model that knows only the reports, the requests and the time says before each tick
//! what the tick must do:
//! - a job counts as cancelled only after its worker said that it ended, and an acknowledgement
//!   counts only for a running job and only with the request of that job;
//! - a job that acknowledged can't succeed any more;
//! - an acknowledged job fails as timed out at its deadline, not earlier, and no other job does;
//! - a tick without progress fails exactly from the end of the wait for a job on, names the first
//!   such job, and changes nothing; the wait starts again when the coordinator recovers;
//! - each job that did not end keeps its place in the admission count.

use std::collections::VecDeque;

use symbiote_atlas::{InMemoryPatternCatalog, fan_out_join};
use symbiote_context::{Context, ContextStore};
use symbiote_event_log::EventId;
use symbiote_kernel::{
    CapabilityId, EpochMillis, Fact, FailureKind, JobId, JobPhase, JobRecord, SessionId,
};
use symbiote_petri::GuardTag;
use symbiote_runtime::{
    COORDINATOR_PRODUCER, CancelSignal, Coordinator, DeterministicEnv, InMemoryEventLogStore,
    RuntimeError, TickKind, TickOutcome, WORKER_PRODUCER, WorkerPort as _, WorkerReport,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};
use symbiote_sim::{SimError, SimRng, check_store_parity};

use super::noisy_reports::{Noisy, NoisyCoordinator, check, fail};

/// The specified wait for the end of an acknowledged job, not taken from the runtime.
const WAIT_MILLIS: u64 = 30_000;
const SESSIONS: usize = 6;
const STEPS: usize = 60;
const MAX_SETUP_TICKS: usize = 40;
/// Fewer than the refusals that the log stores of one job.
const MAX_REPORTS: usize = 24;

/// Counters returned by [`run_cancel_wait_chaos`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CancelWaitReport {
    acknowledged: usize,
    /// Acknowledgements of a request that is not the one of the job.
    wrong_requests: usize,
    /// Other refused reports.
    refused: usize,
    cancelled: usize,
    /// Successes that came after a request but before its acknowledgement.
    outran_request: usize,
    /// Jobs that the coordinator failed at their deadline.
    timed_out: usize,
    /// Ticks that said that a job is overdue.
    overdue: usize,
    /// The same exactly at the end of the wait, and ticks one millisecond before that.
    at_limit: [usize; 2],
    /// Jobs that ended after a tick had said that they are overdue.
    ended_overdue: usize,
    /// Requests that must fail.
    refused_requests: usize,
    crashes: usize,
    lost_acknowledgements: usize,
    /// Sessions that stop with a job that acknowledged and never ends.
    abandoned: usize,
}

/// What the model knows about a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Running,
    /// It acknowledged, and must end before `until`.
    Waiting {
        until: Option<u64>,
        was_overdue: bool,
    },
    Ended(JobPhase),
}

#[derive(Debug, Clone, Copy)]
struct Modelled {
    job: JobId,
    state: State,
    request: Option<EventId>,
    deadline: Option<u64>,
    reports: usize,
}

const fn policy() -> SchedulerPolicy<CausalFifoRanker> {
    SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker)
}

struct World {
    coord: NoisyCoordinator,
    now: Option<u64>,
    /// The job that ended before the others started.
    first: JobId,
    jobs: Vec<Modelled>,
    /// Reports that the worker holds, in order.
    queue: VecDeque<WorkerReport<String>>,
    /// If the worker was changed since the last tick.
    is_touched: bool,
    /// Reports that the kernel accepted.
    taken: usize,
    report: CancelWaitReport,
}

impl World {
    /// Start a session, end its first job, and start two or three more.
    fn new(rng: &mut SimRng, report: CancelWaitReport) -> Result<Self, SimError> {
        let branches = 1 + rng.next_usize_below(3);
        let capability = |i: usize| u16::try_from(20 + i).ok().and_then(CapabilityId::try_from_u16);
        let net = fan_out_join(
            CapabilityId::const_new::<1>(),
            (0..branches).filter_map(capability).collect(),
            CapabilityId::const_new::<2>(),
        )
        .map_err(|_| fail("cancel_fixture"))?;
        let mut worker = Noisy::new();
        // Without a clock nothing is ever overdue.
        let now = rng.chance_percent(85).then(|| 1 + rng.next_u64() % 1_000_000);
        worker.set_time(now.map(EpochMillis::from_millis));
        let mut coord: NoisyCoordinator = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            worker,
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
        let first = JobId::const_new::<1>();
        let mut world = Self {
            coord,
            now,
            first,
            jobs: Vec::new(),
            queue: VecDeque::new(),
            is_touched: false,
            taken: 0,
            report,
        };
        world.first = world.submit(None)?;
        let first = world.first;
        world.succeed_now(first)?;
        for _ in 0..branches {
            let deadline = now
                .filter(|_| rng.chance_percent(40))
                .map(|now| now + 1 + rng.next_u64() % (2 * WAIT_MILLIS));
            let job = world.submit(deadline)?;
            let state = State::Running;
            world.jobs.push(Modelled { job, state, request: None, deadline, reports: 0 });
        }
        for at in 0..world.jobs.len() {
            let job = world.job(at)?.job;
            world.worker().send(WorkerReport::Started { job }, None)?;
            world.expect_event(
                |fact| matches!(fact, Fact::JobRunning { job: ran, .. } if *ran == job),
            )?;
        }
        Ok(world)
    }

    /// Tick until the next job is dispatched.
    fn submit(&mut self, deadline: Option<u64>) -> Result<JobId, SimError> {
        self.worker().set_next_deadline(deadline.map(EpochMillis::from_millis));
        let before = self.coord.worker().dispatched().len();
        for _ in 0..MAX_SETUP_TICKS {
            let _outcome = self.coord.tick().map_err(SimError::Runtime)?;
            self.is_touched = false;
            let dispatched = self.coord.worker().dispatched();
            if dispatched.len() > before {
                return dispatched.last().copied().ok_or_else(|| fail("cancel_not_dispatched"));
            }
        }
        Err(fail("cancel_not_dispatched"))
    }

    /// Run a job that nobody cancels.
    fn succeed_now(&mut self, job: JobId) -> Result<(), SimError> {
        self.worker().send(WorkerReport::Started { job }, None)?;
        self.worker().send(success(job), None)?;
        self.expect_event(|fact| matches!(fact, Fact::JobRunning { .. }))?;
        self.expect_event(|fact| matches!(fact, Fact::JobSucceeded { .. }))
    }

    fn expect_event(&mut self, is_wanted: impl Fn(&Fact) -> bool) -> Result<(), SimError> {
        let outcome = self.coord.tick().map_err(SimError::Runtime)?;
        self.is_touched = false;
        let is_right =
            matches!(&outcome, TickOutcome::Progressed(event) if is_wanted(event.payload()));
        check(is_right, "cancel_fixture_event")
    }

    /// The worker, to change it. The next tick then takes it for a new one.
    fn worker(&mut self) -> &mut Noisy {
        self.is_touched = true;
        self.coord.worker_mut()
    }

    fn job(&self, at: usize) -> Result<Modelled, SimError> {
        self.jobs.get(at).copied().ok_or_else(|| fail("cancel_no_job"))
    }

    fn find(&mut self, job: JobId) -> Result<&mut Modelled, SimError> {
        self.jobs.iter_mut().find(|known| known.job == job).ok_or_else(|| fail("cancel_no_job"))
    }

    fn is_running(&self) -> bool {
        self.jobs.iter().any(|known| !matches!(known.state, State::Ended(_)))
    }

    /// Move the clock, often to a limit of a waiting job or to just before it.
    fn move_clock(&mut self, rng: &mut SimRng) {
        let Some(now) = self.now else { return };
        let mut limits = Vec::new();
        for known in &self.jobs {
            if let State::Waiting { until, .. } = known.state {
                limits.extend(until.into_iter().chain(known.deadline));
                limits.extend(until.map(|until| until - 1));
                limits.extend(known.deadline.map(|deadline| deadline - 1));
            }
        }
        limits.retain(|limit| *limit > now);
        let next = if limits.is_empty() || rng.chance_percent(30) {
            now + rng.next_u64() % (WAIT_MILLIS / 2)
        } else {
            limits.swap_remove(rng.next_usize_below(limits.len()))
        };
        self.now = Some(next);
        let now = self.now.map(EpochMillis::from_millis);
        self.worker().set_time(now);
    }

    /// Ask for a cancellation. It must work once for a job that runs, and reach the worker.
    fn request(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let known = self.job(rng.next_usize_below(self.jobs.len()))?;
        let job = known.job;
        let is_possible = known.state == State::Running && known.request.is_none();
        let sent = self.coord.worker().cancels().len();
        let events = self.coord.view().event_log().accepted().len();
        let Ok(event) = self.coord.request_cancel(job) else {
            check(!is_possible, "cancel_request_failed")?;
            let is_unchanged = self.coord.worker().cancels().len() == sent
                && self.coord.view().event_log().accepted().len() == events;
            check(is_unchanged, "cancel_failed_request_did_something")?;
            self.report.refused_requests += 1;
            return Ok(());
        };
        check(is_possible, "cancel_request_not_refused")?;
        let told = self.coord.worker().cancels().get(sent..);
        check(told == Some(&[(job, CancelSignal::Requested(event.id()))]), "cancel_not_delivered")?;
        self.find(job)?.request = Some(event.id());
        Ok(())
    }

    /// Let the worker queue one report about a job, right or wrong.
    fn send(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let known = self.job(rng.next_usize_below(self.jobs.len()))?;
        if known.reports >= MAX_REPORTS {
            return Ok(());
        }
        let job = known.job;
        let report = match rng.next_usize_below(11) {
            0..=3 => {
                let Some(cancel_event) = known.request else { return Ok(()) };
                WorkerReport::CancelAcknowledged { job, cancel_event }
            }
            4 => {
                // The request of another job, or an event that does not exist.
                let other = self.jobs.iter().find(|other| other.job != job);
                let unknown = EventId::try_new(99, 1 + rng.next_u64() % 1_000)
                    .map_err(|_| fail("cancel_fixture"))?;
                let cancel_event = other.and_then(|other| other.request).unwrap_or(unknown);
                WorkerReport::CancelAcknowledged { job, cancel_event }
            }
            5 => success(job),
            6 => WorkerReport::Failed { job, reason: FailureKind::TimedOut },
            7 => {
                let is_rejected = rng.chance_percent(50);
                let reason = if is_rejected {
                    FailureKind::ValidationRejected
                } else {
                    FailureKind::CapabilityError
                };
                WorkerReport::Failed { job, reason }
            }
            _ if matches!(known.state, State::Running) => return Ok(()),
            _ => WorkerReport::Failed { job, reason: FailureKind::Cancelled },
        };
        self.find(job)?.reports += 1;
        self.queue.push_back(report.clone());
        self.worker().send(report, None)
    }

    /// What the kernel must do with `report`: the state after it, or `None` if it is refused.
    fn after(&self, report: &WorkerReport<String>) -> Option<State> {
        let known = self.jobs.iter().find(|known| known.job == report.job_id())?;
        let is_running = known.state == State::Running;
        match (report, known.state) {
            (WorkerReport::CancelAcknowledged { cancel_event, .. }, State::Running)
                if known.request == Some(*cancel_event) =>
            {
                let until = self.now.map(|now| now + WAIT_MILLIS);
                Some(State::Waiting { until, was_overdue: false })
            }
            (WorkerReport::Succeeded { .. }, State::Running) => {
                Some(State::Ended(JobPhase::Succeeded))
            }
            (WorkerReport::Failed { reason, .. }, State::Running | State::Waiting { .. }) => {
                match reason {
                    FailureKind::Cancelled => Some(State::Ended(JobPhase::Cancelled)),
                    FailureKind::TimedOut => Some(State::Ended(JobPhase::Failed)),
                    // The kernel takes these only from a job that did not acknowledge.
                    FailureKind::CapabilityError | FailureKind::ValidationRejected => {
                        is_running.then_some(State::Ended(JobPhase::Failed))
                    }
                }
            }
            _ => None,
        }
    }

    /// How many events and refusals there are.
    fn counts(&self) -> [usize; 2] {
        let view = self.coord.view();
        [view.event_log().accepted().len(), view.event_log().rejected().len()]
    }

    /// What a new worker is told: all requests, and to stop the other jobs that ended.
    fn all_signals(&self) -> Vec<(JobId, CancelSignal)> {
        let requests = self.jobs.iter().filter_map(|known| {
            known.request.map(|event| (known.job, CancelSignal::Requested(event)))
        });
        let ended = self
            .jobs
            .iter()
            .filter(|known| known.request.is_none() && matches!(known.state, State::Ended(_)));
        let fences = [self.first].into_iter().chain(ended.map(|known| known.job));
        requests.chain(fences.map(|job| (job, CancelSignal::FenceRetired))).collect()
    }

    /// One tick, compared with the model. It may add one event or one refusal, and it tells the
    /// worker only what a new worker must know, and to stop a job that failed at its deadline.
    fn tick(&mut self, is_drain_only: bool) -> Result<(), SimError> {
        let [events, refusals] = self.counts();
        let sent = self.coord.worker().cancels().len();
        let mut signals = if self.is_touched { self.all_signals() } else { Vec::new() };
        self.is_touched = false;
        let has_report = !self.queue.is_empty();
        let taken = self.taken;
        let expired = self.tick_once(is_drain_only)?;
        let is_taken = self.taken - taken;
        let is_refused = usize::from(has_report) - is_taken;
        let wanted = [events + is_taken + usize::from(expired.is_some()), refusals + is_refused];
        check(!self.is_running() || self.counts() == wanted, "cancel_tick_did_more")?;
        signals.extend(expired);
        let told = self.coord.worker().cancels().get(sent..);
        check(told == Some(signals.as_slice()), "cancel_wrong_signals")
    }

    /// Gives the signal that stops a job, if one failed at its deadline.
    fn tick_once(
        &mut self,
        is_drain_only: bool,
    ) -> Result<Option<(JobId, CancelSignal)>, SimError> {
        let told = if is_drain_only { self.coord.tick_drain_only() } else { self.coord.tick() };
        let producer = |event: &symbiote_event_log::Accepted<Fact>| *event.id().producer();
        if let Some(report) = self.queue.pop_front() {
            let job = report.job_id();
            let told = told.map_err(SimError::Runtime)?;
            let known = *self.find(job)?;
            if let Some(next) = self.after(&report) {
                let is_right = matches!(&told, TickOutcome::Progressed(event)
                    if producer(event) == WORKER_PRODUCER.as_u16());
                check(is_right, "cancel_report_not_taken")?;
                self.count_taken(known, next);
                self.taken += 1;
                self.find(job)?.state = next;
            } else {
                check(told.kind() == TickKind::ReportRefused, "cancel_report_not_refused")?;
                let is_wrong_request = known.state == State::Running
                    && matches!(report, WorkerReport::CancelAcknowledged { .. });
                self.report.wrong_requests += usize::from(is_wrong_request);
                self.report.refused += usize::from(!is_wrong_request);
            }
            return self.check_state().map(|()| None);
        }
        let now = self.now;
        let has_passed =
            |limit: Option<u64>| limit.zip(now).is_some_and(|(limit, now)| now >= limit);
        let expired = self.jobs.iter_mut().find(|known| {
            matches!(known.state, State::Waiting { .. }) && has_passed(known.deadline)
        });
        if let Some(known) = expired {
            let is_right = matches!(told, Ok(TickOutcome::Progressed(event))
                if producer(&event) == COORDINATOR_PRODUCER.as_u16()
                    && matches!(event.payload(), Fact::JobFailed { job, reason: FailureKind::TimedOut, .. }
                        if *job == known.job));
            known.state = State::Ended(JobPhase::Failed);
            self.report.timed_out += 1;
            check(is_right, "cancel_deadline_not_kept")?;
            let request = known.request.map(|event| (known.job, CancelSignal::Requested(event)));
            return self.check_state().map(|()| request);
        }
        let mut overdue = None;
        for known in &mut self.jobs {
            if let State::Waiting { until, was_overdue } = &mut known.state {
                if has_passed(*until) && overdue.is_none() {
                    overdue = Some(known.job);
                    *was_overdue = true;
                    self.report.overdue += 1;
                    self.report.at_limit[0] += usize::from(*until == now);
                }
                let is_just_before = until.zip(now).is_some_and(|(until, now)| until == now + 1);
                self.report.at_limit[1] += usize::from(is_just_before);
            }
        }
        if let Some(job) = overdue {
            check(told == Err(RuntimeError::CancelTerminalOverdue(job)), "cancel_not_overdue")?;
        } else if self.is_running() {
            let told = told.map_err(SimError::Runtime)?;
            check(told.kind() == TickKind::Blocked, "cancel_tick_not_blocked")?;
        }
        self.check_state().map(|()| None)
    }

    fn count_taken(&mut self, known: Modelled, next: State) {
        let was_waiting = matches!(known.state, State::Waiting { .. });
        let was_overdue = matches!(known.state, State::Waiting { was_overdue: true, .. });
        self.report.ended_overdue += usize::from(was_overdue);
        self.report.acknowledged += usize::from(matches!(next, State::Waiting { .. }));
        let is_cancelled = next == State::Ended(JobPhase::Cancelled);
        self.report.cancelled += usize::from(is_cancelled && was_waiting);
        let is_success = next == State::Ended(JobPhase::Succeeded);
        self.report.outran_request += usize::from(is_success && known.request.is_some());
    }

    /// The coordinator and its store must agree with the model.
    fn check_state(&self) -> Result<(), SimError> {
        let view = self.coord.view();
        let mut left = 0;
        for known in &self.jobs {
            let phase = match known.state {
                State::Running => JobPhase::Running,
                State::Waiting { .. } => JobPhase::CancelObserved,
                State::Ended(phase) => phase,
            };
            left += usize::from(!matches!(known.state, State::Ended(_)));
            check(view.job(known.job).map(JobRecord::phase) == Some(phase), "cancel_phase")?;
        }
        check(view.admission_count() == left, "cancel_admissions")?;
        check_store_parity(&view, self.coord.store()).map_err(SimError::Oracle)
    }

    /// The coordinator dies, and a new one recovers with `worker`.
    fn crash(&mut self, worker: Noisy) -> Result<(), SimError> {
        let sent = worker.cancels().len();
        self.coord = Coordinator::recover(
            self.coord.store().clone(),
            InMemoryPatternCatalog::new(),
            worker,
            DeterministicEnv::new(),
            policy(),
            self.coord.contexts().clone(),
        )
        .map_err(SimError::Runtime)?;
        let wanted = self.all_signals();
        let told = self.coord.worker().cancels().get(sent..);
        check(told == Some(wanted.as_slice()), "cancel_not_told_again")?;
        self.is_touched = false;
        for known in &mut self.jobs {
            if matches!(known.state, State::Waiting { .. }) {
                let until = self.now.map(|now| now + WAIT_MILLIS);
                known.state = State::Waiting { until, was_overdue: false };
            }
        }
        self.report.crashes += 1;
        Ok(())
    }

    fn step(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        if rng.chance_percent(35) {
            self.move_clock(rng);
        }
        if rng.chance_percent(15) {
            self.request(rng)?;
        }
        if rng.chance_percent(25) {
            self.send(rng)?;
        }
        if rng.chance_percent(6) {
            self.crash(self.coord.worker().clone())?;
        }
        let mut before = self.coord.worker().clone();
        let front = self.queue.front().and_then(|report| self.after(report));
        self.tick(rng.chance_percent(20))?;
        if front.is_some() && rng.chance_percent(20) {
            check(before.poll_durable_report().is_some(), "cancel_report_gone")?;
            self.crash(before)?;
            let held = self.coord.worker().unacknowledged_report();
            check(held.is_none(), "cancel_settled_report_still_held")?;
            self.report.lost_acknowledgements += 1;
        }
        Ok(())
    }

    /// Stop here with jobs that never end, after some more crashes and overdue waits. Gives `false`
    /// if no job waits.
    fn abandon(&mut self) -> Result<bool, SimError> {
        while !self.queue.is_empty() {
            self.tick(false)?;
        }
        let waits = |known: &Modelled| matches!(known.state, State::Waiting { .. });
        for _ in 0..3 {
            if !self.jobs.iter().any(waits) {
                return Ok(false);
            }
            self.crash(self.coord.worker().clone())?;
            self.now = self.now.map(|now| now + WAIT_MILLIS);
            let now = self.now.map(EpochMillis::from_millis);
            self.worker().set_time(now);
            // The first ticks may fail jobs at their deadlines.
            for _ in 0..=self.jobs.len() {
                if self.is_running() {
                    self.tick(false)?;
                }
            }
        }
        let is_abandoned = self.jobs.iter().any(waits);
        self.report.abandoned += usize::from(is_abandoned);
        Ok(is_abandoned)
    }

    /// End all jobs, and see that the session ends as its jobs did.
    fn finish(&mut self) -> Result<(), SimError> {
        for at in 0..self.jobs.len() {
            let job = self.job(at)?.job;
            let end = WorkerReport::Failed { job, reason: FailureKind::Cancelled };
            self.queue.push_back(end.clone());
            self.worker().send(end, None)?;
        }
        while !self.queue.is_empty() {
            self.tick(false)?;
        }
        check(!self.is_running(), "cancel_job_did_not_end")?;
        let has_all =
            self.jobs.iter().all(|known| known.state == State::Ended(JobPhase::Succeeded));
        if has_all {
            let last = self.submit(None)?;
            self.succeed_now(last)?;
        }
        // The last job waits for all others, so that it never gets ready if one did not succeed.
        let wanted = if has_all { TickKind::Completed } else { TickKind::Idle };
        let mut ended = self.coord.tick().map_err(SimError::Runtime)?.kind();
        for _ in 0..MAX_SETUP_TICKS {
            if ended != TickKind::Progressed {
                break;
            }
            ended = self.coord.tick().map_err(SimError::Runtime)?.kind();
        }
        check(ended == wanted, "cancel_session_end")
    }
}

fn success(job: JobId) -> WorkerReport<String> {
    WorkerReport::Succeeded {
        job,
        outcome: GuardTag::const_new::<1>(),
        context_delta: vec![format!("o{}", job.as_u64())],
        expansion: None,
    }
}

/// Run sessions whose jobs are cancelled and end late.
pub(crate) fn run_cancel_wait_chaos(seed: u64) -> Result<CancelWaitReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x00ca_9ce1);
    let mut report = CancelWaitReport::default();
    for _ in 0..SESSIONS {
        let mut world = World::new(&mut rng, report)?;
        for _ in 0..STEPS {
            if !world.is_running() {
                break;
            }
            world.step(&mut rng)?;
        }
        if !rng.chance_percent(30) || !world.abandon()? {
            world.finish()?;
        }
        report = world.report;
    }
    Ok(report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-43`).
#[test]
fn cancelled_jobs_end_late_or_not_at_all() {
    let mut total = [0_usize; 14];
    for seed in 1u64..=24 {
        let report = run_cancel_wait_chaos(seed);
        assert!(report.is_ok(), "cancel wait seed {seed}: {report:?}");
        let report = report.unwrap_or_default();
        let counts = [
            report.acknowledged,
            report.wrong_requests,
            report.refused,
            report.cancelled,
            report.outran_request,
            report.timed_out,
            report.overdue,
            report.at_limit[0],
            report.at_limit[1],
            report.ended_overdue,
            report.refused_requests,
            report.crashes,
            report.lost_acknowledgements,
            report.abandoned,
        ];
        for (sum, count) in total.iter_mut().zip(counts) {
            *sum += count;
        }
    }
    assert!(total.iter().all(|count| *count >= 3), "{total:?}");
}
