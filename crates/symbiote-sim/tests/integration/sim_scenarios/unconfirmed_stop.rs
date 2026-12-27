//! Runs of the synchronous worker ports that end without a confirmed stop, or near a deadline.
//!
//! `CliWorkerPort` and `OpenResponsesWorkerPort` run one job inside `poll_report`. Here that run
//! takes scripted time on a virtual clock, and may fail while its process or exchange still
//! lives. Both ports get the same scripts.
//!
//! Oracles:
//! - a job whose deadline has been reached when its turn comes is never started; the others get
//!   the time that is left to the deadline, or the configured timeout if that is shorter, also
//!   as a timeout in whole seconds, rounded up;
//! - an answer that comes after that time ends `Failed(TimedOut)`, and so does a failure whose
//!   stop is not confirmed, whatever its error; a run that is known to be over keeps its error;
//! - a job whose stop is not confirmed stays owned and unreported, and the port keeps saying
//!   that it retains work, until the stop is confirmed; the jobs behind it still run;
//! - then it ends once, with the reason that its failed run had;
//! - a job cancelled before its turn is never started.

use std::collections::{BTreeMap, VecDeque};
use std::num::NonZeroU16;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use symbiote_adapter_cli::{
    BoxedSpawnedProcess, CliProviderConfig, CliProviderKind, CliTimeoutSecs, CliWorkerPort,
    CommandSpec, ConfirmedTermination, ProcessError, ProcessExit, ProcessFailure, ProcessOutput,
    ProcessRunner, ProcessStopStatus, SpawnedProcess,
};
use symbiote_adapter_llm::{
    BoxedSpawnedHttpRequest, HttpRequest, HttpResponse, HttpResponseBody, HttpStatusCode,
    HttpStopStatus, HttpTransport, OpenResponsesConfig, OpenResponsesWorkerPort,
    SpawnedHttpRequest, TimeoutSecs, TransportError, TransportFailure,
};
use symbiote_context::{Context, EffectiveInput};
use symbiote_event_log::EventId;
use symbiote_kernel::{CapabilityId, EpochMillis, FailureKind, JobId, ROOT_SCOPE_ID};
use symbiote_petri::TransitionId;
use symbiote_runtime::{
    CancelSignal, ClockPort, DispatchedJob, MonotonicInstant, WorkerJobOwnership, WorkerPort,
    WorkerReport, WorkerRetentionState,
};

use crate::cli_stop_contract::harvested_witness;

use symbiote_sim::{OracleError, SimClock, SimError, SimRng};

const JOBS: u64 = 8;
const EPOCH: u64 = 1_700_000_000_000;
const ANSWER: &str = r#"{"outcome":1,"context_delta":["done"]}"#;

/// Counters returned by [`run_unconfirmed_stop_chaos`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct UnconfirmedStopReport {
    /// Jobs that ended with their own output.
    answered: usize,
    /// Jobs whose stop was confirmed after a while.
    confirmed_later: usize,
    /// Of `confirmed_later`, those that had used up their time.
    confirmed_timed_out: usize,
    /// Jobs that were never started because their deadline had been reached.
    expired_before_start: usize,
    /// Jobs that answered after their time.
    answered_too_late: usize,
    /// Jobs cancelled before their turn.
    cancelled: usize,
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn check(holds: bool, field: &'static str) -> Result<(), SimError> {
    if holds { Ok(()) } else { Err(fail(field)) }
}

fn fixture<E>(_: E) -> SimError {
    fail("unconfirmed_stop_fixture")
}

/// Error of a failed run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    Broken,
    TimedOut,
}

/// One run: what it costs in time, and how it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    Answer,
    /// The run fails and all of it is gone.
    Dead(Fault),
    /// The run fails, and what it started may still live.
    Alive(Fault),
}

/// The process or exchange left behind by a failed run.
#[derive(Debug, Clone, Default)]
struct Left(Arc<Mutex<bool>>);

impl Left {
    fn stopped(&self) -> MutexGuard<'_, bool> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The script of the next run, and the limits of each run that was started: the timeout in
/// seconds, and the budget in milliseconds.
#[derive(Debug)]
struct Runs {
    clock: Arc<SimClock>,
    next: VecDeque<(u64, Ending, Left)>,
    limits: Vec<(Option<u16>, Option<u64>)>,
}

impl Runs {
    fn run(&mut self, seconds: Option<u16>, budget_ms: Option<u64>) -> Option<(Ending, Left)> {
        self.limits.push((seconds, budget_ms));
        let (takes, ending, left) = self.next.pop_front()?;
        let _now = self.clock.advance(Duration::from_millis(takes));
        Some((ending, left))
    }
}

#[derive(Debug)]
struct Runner {
    runs: Arc<Mutex<Runs>>,
    witness: ConfirmedTermination,
}

#[derive(Debug)]
struct LeftProcess {
    left: Left,
    witness: ConfirmedTermination,
}

impl SpawnedProcess for LeftProcess {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(None)
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Err(ProcessError::IoFailed("scripted kill refusal".to_owned()))
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        if *self.left.stopped() {
            ProcessStopStatus::ConfirmedStopped(self.witness)
        } else {
            ProcessStopStatus::StillRunning
        }
    }

    fn adopt_orphan_on_drop(&self) -> bool {
        false
    }
}

impl ProcessRunner for Runner {
    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        Err(ProcessError::NoScriptedResponse)
    }

    fn run_with_stop_handle(
        &mut self,
        _spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        _cancelled: Option<&core::sync::atomic::AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        let mut runs = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
        let Some((ending, left)) = runs.run(timeout.map(CliTimeoutSecs::as_u16), budget_ms) else {
            return Err(ProcessFailure::from_error(ProcessError::NoScriptedResponse));
        };
        let error = |fault| match fault {
            Fault::Broken => ProcessError::IoFailed("scripted failure".to_owned()),
            Fault::TimedOut => {
                ProcessError::TimedOut { timeout: timeout.unwrap_or(CliTimeoutSecs::DEFAULT) }
            }
        };
        match ending {
            Ending::Answer => {
                Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, ANSWER, String::new())))
            }
            Ending::Dead(fault) => Err(ProcessFailure::from_error(error(fault))),
            Ending::Alive(fault) => {
                let process = LeftProcess { left, witness: self.witness };
                let process = BoxedSpawnedProcess::new(Box::new(process));
                Err(ProcessFailure::with_unconfirmed_stop(error(fault), process))
            }
        }
    }
}

#[derive(Debug)]
struct Transport {
    runs: Arc<Mutex<Runs>>,
    answer: HttpResponse,
}

#[derive(Debug)]
struct LeftExchange(Left);

impl SpawnedHttpRequest for LeftExchange {
    fn try_poll(&mut self) -> Result<Option<HttpResponse>, TransportError> {
        Ok(None)
    }

    fn cancel(&mut self) -> Result<(), TransportError> {
        Err(TransportError::IoFailed("scripted cancel refusal".to_owned()))
    }

    fn poll_stop_status(&mut self) -> HttpStopStatus {
        if *self.0.stopped() {
            HttpStopStatus::ConfirmedStopped
        } else {
            HttpStopStatus::Inconclusive
        }
    }
}

impl HttpTransport for Transport {
    fn post_json(&mut self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        Err(TransportError::NoScriptedResponse)
    }

    fn post_json_with_stop_handle(
        &mut self,
        request: &HttpRequest,
        budget_ms: Option<u64>,
        _cancelled: Option<&core::sync::atomic::AtomicBool>,
    ) -> Result<Option<HttpResponse>, TransportFailure> {
        let mut runs = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
        let seconds = request.timeout_secs.into_inner().get();
        let Some((ending, left)) = runs.run(Some(seconds), budget_ms) else {
            return Err(TransportFailure::from_error(TransportError::NoScriptedResponse));
        };
        let error = |fault| match fault {
            Fault::Broken => TransportError::IoFailed("scripted failure".to_owned()),
            Fault::TimedOut => TransportError::TimedOut("scripted timeout".to_owned()),
        };
        match ending {
            Ending::Answer => Ok(Some(self.answer.clone())),
            Ending::Dead(fault) => Err(TransportFailure::from_error(error(fault))),
            Ending::Alive(fault) => {
                let exchange = BoxedSpawnedHttpRequest::new(Box::new(LeftExchange(left)));
                Err(TransportFailure::with_unconfirmed_stop(error(fault), exchange))
            }
        }
    }
}

fn http_answer() -> Result<HttpResponse, SimError> {
    let body = serde_json::json!({
        "id": "r", "status": "completed", "output": [{
            "type": "message", "id": "m", "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": ANSWER, "annotations": []}],
        }],
    });
    let ok = NonZeroU16::new(200).and_then(|code| HttpStatusCode::try_new(code).ok());
    Ok(HttpResponse {
        status_code: ok.ok_or_else(|| fail("unconfirmed_stop_fixture"))?,
        body: HttpResponseBody::try_new(body.to_string()).map_err(fixture)?,
    })
}

/// What one job must do.
#[derive(Debug)]
struct Job {
    ending: Ending,
    takes: u64,
    deadline: Option<u64>,
    cancel: Option<CancelSignal>,
    left: Left,
}

fn draw_job(rng: &mut SimRng, id: u64, timeout_ms: u64) -> Result<Job, SimError> {
    let fault = if rng.chance_percent(50) { Fault::Broken } else { Fault::TimedOut };
    let ending = match rng.next_usize_below(10) {
        0..=3 => Ending::Answer,
        4 => Ending::Dead(fault),
        _ => Ending::Alive(fault),
    };
    let takes = match rng.next_usize_below(4) {
        0 => (timeout_ms + rng.next_u64() % 3).saturating_sub(1),
        _ => rng.next_u64() % timeout_ms,
    };
    // The jobs run one after another, so that late ones find a deadline reached.
    let deadline = rng.chance_percent(60).then(|| EPOCH + 1 + rng.next_u64() % (4 * timeout_ms));
    let cancel = match rng.next_usize_below(16) {
        0 | 1 => Some(CancelSignal::Requested(EventId::try_new(3, id).map_err(fixture)?)),
        2 => Some(CancelSignal::FenceRetired),
        _ => None,
    };
    Ok(Job { ending, takes, deadline, cancel, left: Left::default() })
}

/// How a run must end, as its failure reason.
fn expected_reason(job: &Job, budget: u64) -> Option<FailureKind> {
    let late = job.takes >= budget;
    match job.ending {
        Ending::Answer if !late => None,
        // A run that is known to be over keeps its own error, also after its time.
        Ending::Dead(Fault::Broken) => Some(FailureKind::CapabilityError),
        Ending::Alive(Fault::Broken) if !late => Some(FailureKind::CapabilityError),
        Ending::Answer | Ending::Dead(Fault::TimedOut) | Ending::Alive(_) => {
            Some(FailureKind::TimedOut)
        }
    }
}

fn check_end(
    report: &WorkerReport<String>,
    id: JobId,
    want: Option<FailureKind>,
) -> Result<(), SimError> {
    let right = match (report, want) {
        (WorkerReport::Succeeded { job, context_delta, .. }, None) => {
            *job == id && *context_delta == ["done"]
        }
        (WorkerReport::Failed { job, reason }, Some(want)) => *job == id && *reason == want,
        _ => false,
    };
    check(right, "unconfirmed_stop_wrong_end")
}

/// Confirm some of the stops, and take the reports that this gives.
fn confirm(
    port: &mut dyn WorkerPort<String>,
    waiting: &mut BTreeMap<JobId, (Left, FailureKind)>,
    stopped: &[JobId],
) -> Result<(), SimError> {
    for id in stopped {
        if let Some((left, _)) = waiting.get(id) {
            *left.stopped() = true;
        }
    }
    for _ in stopped {
        let report = port.poll_report().ok_or_else(|| fail("unconfirmed_stop_not_reported"))?;
        let id = report.job_id();
        check(stopped.contains(&id), "unconfirmed_stop_reported_too_early")?;
        let (_, reason) =
            waiting.remove(&id).ok_or_else(|| fail("unconfirmed_stop_reported_twice"))?;
        check_end(&report, id, Some(reason))?;
    }
    for id in waiting.keys() {
        let owned = port.job_ownership(*id) == WorkerJobOwnership::Owned;
        check(owned, "unconfirmed_stop_job_forgotten")?;
    }
    let retains = port.retention_state() == WorkerRetentionState::RetainingWork;
    check(retains || waiting.is_empty(), "unconfirmed_stop_capacity_released")
}

#[allow(clippy::too_many_lines, reason = "one linear script of a queue of jobs")]
fn drive(
    port: &mut dyn WorkerPort<String>,
    runs: &Arc<Mutex<Runs>>,
    timeout_ms: u64,
    rng: &mut SimRng,
    report: &mut UnconfirmedStopReport,
) -> Result<(), SimError> {
    let runs = || runs.lock().unwrap_or_else(PoisonError::into_inner);
    let mut jobs = Vec::new();
    for number in 1..=JOBS {
        let id = JobId::try_from_u64(number).ok_or_else(|| fail("unconfirmed_stop_fixture"))?;
        let job = draw_job(rng, number, timeout_ms)?;
        port.dispatch(DispatchedJob {
            job_id: id,
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(
                CapabilityId::const_new::<7>(),
                Context::try_new(vec!["goal".to_owned()]).map_err(fixture)?,
            ),
            deadline_epoch_ms: job.deadline.map(EpochMillis::from_millis),
        })
        .map_err(fixture)?;
        jobs.push((id, job));
    }
    for (id, job) in &jobs {
        let started =
            matches!(port.poll_report(), Some(WorkerReport::Started { job }) if job == *id);
        check(started, "unconfirmed_stop_started")?;
        if let Some(signal) = job.cancel {
            port.send_cancel(*id, signal);
        }
    }

    let mut waiting: BTreeMap<JobId, (Left, FailureKind)> = BTreeMap::new();
    for (id, job) in &jobs {
        // Some of the stops come before the next job has its turn.
        let stopped: Vec<JobId> =
            waiting.keys().copied().filter(|_| rng.chance_percent(20)).collect();
        confirm(port, &mut waiting, &stopped)?;
        report.confirmed_later += stopped.len();

        let now = runs().clock.now_epoch_millis().as_millis();
        let left = job.deadline.map(|at| at.saturating_sub(now).min(timeout_ms));
        let before = runs().limits.len();
        let starts = job.cancel.is_none() && left != Some(0);
        if starts {
            runs().next.push_back((job.takes, job.ending, job.left.clone()));
        }
        let got = port.poll_report();
        let limits = runs().limits[before..].to_vec();
        check(limits.len() == usize::from(starts), "unconfirmed_stop_run_count")?;
        if let Some(signal) = job.cancel {
            // Only a cancel of the log is acknowledged. A retired job just ends.
            let end = if let CancelSignal::Requested(cancel_event) = signal {
                let want = WorkerReport::CancelAcknowledged { job: *id, cancel_event };
                check(got == Some(want), "unconfirmed_stop_cancel")?;
                port.poll_report()
            } else {
                got
            };
            let end = end.ok_or_else(|| fail("unconfirmed_stop_cancel"))?;
            check_end(&end, *id, Some(FailureKind::Cancelled))?;
            report.cancelled += 1;
            continue;
        }
        if !starts {
            let end = got.ok_or_else(|| fail("unconfirmed_stop_expired_not_reported"))?;
            check_end(&end, *id, Some(FailureKind::TimedOut))?;
            report.expired_before_start += 1;
            continue;
        }
        let budget = left.unwrap_or(timeout_ms);
        let seconds = u16::try_from(budget.div_ceil(1_000)).ok();
        check(limits == [(seconds, left)], "unconfirmed_stop_limits")?;
        let reason = expected_reason(job, budget);
        if let (Ending::Alive(_), Some(reason)) = (job.ending, reason) {
            check(got.is_none(), "unconfirmed_stop_reported_too_early")?;
            let _new = waiting.insert(*id, (job.left.clone(), reason));
            report.confirmed_timed_out += usize::from(job.takes >= budget);
        } else {
            let end = got.ok_or_else(|| fail("unconfirmed_stop_end_not_reported"))?;
            check_end(&end, *id, reason)?;
            report.answered += usize::from(reason.is_none());
            let late = job.ending == Ending::Answer && reason.is_some();
            report.answered_too_late += usize::from(late);
        }
        confirm(port, &mut waiting, &[])?;
    }

    check(port.poll_report().is_none(), "unconfirmed_stop_reported_too_early")?;
    let rest: Vec<JobId> = waiting.keys().copied().collect();
    confirm(port, &mut waiting, &rest)?;
    report.confirmed_later += rest.len();
    check(port.poll_report().is_none(), "unconfirmed_stop_reported_twice")?;
    check(port.retention_state() == WorkerRetentionState::Clean, "unconfirmed_stop_not_clean")?;
    for (id, _) in &jobs {
        let owned = port.job_ownership(*id) == WorkerJobOwnership::Owned;
        check(!owned, "unconfirmed_stop_still_owned")?;
    }
    Ok(())
}

/// Run a queue of jobs through both synchronous ports with scripted times and stops.
pub(crate) fn run_unconfirmed_stop_chaos(seed: u64) -> Result<UnconfirmedStopReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x057a_11ed_5709_0001);
    let mut report = UnconfirmedStopReport::default();
    let seconds =
        NonZeroU16::MIN.saturating_add(u16::try_from(rng.next_usize_below(5)).unwrap_or(0));
    let timeout_ms = u64::from(seconds.get()) * 1_000;
    let new_runs = || {
        let clock = Arc::new(SimClock::with_origin(
            MonotonicInstant::from_millis(5_000),
            EpochMillis::from_millis(EPOCH),
        ));
        let runs = Runs { clock: Arc::clone(&clock), next: VecDeque::new(), limits: Vec::new() };
        (clock, Arc::new(Mutex::new(runs)))
    };

    // Both ports get the same scripts.
    let mut again = rng.clone();
    let (clock, runs) = new_runs();
    let config = CliProviderConfig::new(CliProviderKind::Agy)
        .with_timeout_secs(CliTimeoutSecs::try_new(seconds).map_err(fixture)?);
    let runner = Runner { runs: Arc::clone(&runs), witness: harvested_witness()? };
    let mut port = CliWorkerPort::with_clock(config, runner, clock, Vec::new());
    drive(&mut port, &runs, timeout_ms, &mut rng, &mut report)?;

    let (clock, runs) = new_runs();
    let url = "https://api.example.com/v1".parse().map_err(fixture)?;
    let config = OpenResponsesConfig::new(url, "gpt-5.4".parse().map_err(fixture)?)
        .with_timeout_secs(TimeoutSecs::try_new(seconds).map_err(fixture)?);
    let transport = Transport { runs: Arc::clone(&runs), answer: http_answer()? };
    let mut port = OpenResponsesWorkerPort::with_clock(config, transport, clock, Vec::new());
    drive(&mut port, &runs, timeout_ms, &mut again, &mut report)?;
    Ok(report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-40`).
#[test]
fn a_run_without_a_confirmed_stop_keeps_its_job() -> Result<(), SimError> {
    let mut sums = [0; 6];
    for seed in 1..=40 {
        let report = run_unconfirmed_stop_chaos(seed)?;
        check(report == run_unconfirmed_stop_chaos(seed)?, "unconfirmed_stop_not_repeatable")?;
        let counts = [
            report.answered,
            report.confirmed_later,
            report.confirmed_timed_out,
            report.expired_before_start,
            report.answered_too_late,
            report.cancelled,
        ];
        for (sum, count) in sums.iter_mut().zip(counts) {
            *sum += count;
        }
    }
    check(sums.iter().all(|count| *count >= 10), "unconfirmed_stop_case_not_reached")
}
