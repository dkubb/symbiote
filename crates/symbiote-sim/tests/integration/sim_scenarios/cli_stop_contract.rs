//! `ConcurrentCliWorkerPort` stop-confirmation DST contract track.
//!
//! Drives the port directly with a scripted `ProcessSpawner` whose handles
//! refuse `kill` a seeded number of times (boundaries 0, 1, 15, 16, 17 and
//! unbounded) and answer `poll_stop_status` from a seeded script of
//! `StillRunning` / `Inconclusive` ending in `ConfirmedStopped` or
//! `ConfirmedWithOutput`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use symbiote_adapter_cli::{
    CliProviderConfig, CliProviderKind, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin,
    ConcurrentCliWorkerPort, ConfirmedTermination, ExitCode, FakeProcessRunner, ProcessError,
    ProcessExit, ProcessOutput, ProcessSpawner, ProcessStopStatus, ProgramName, SpawnedProcess,
    ThreadedProcessSpawner,
};
use symbiote_context::{Context, EffectiveInput};
use symbiote_event_log::{EventId, ProducerId};
use symbiote_kernel::{CapabilityId, EpochMillis, FailureKind, JobId, ROOT_SCOPE_ID};
use symbiote_petri::TransitionId;
use symbiote_runtime::{
    CancelSignal, ClockPort, DeterministicEnv, DispatchedJob, MonotonicInstant, RuntimeEnv,
    SystemClock, WorkerJobOwnership, WorkerPort, WorkerReport, WorkerRetentionState,
};
use symbiote_sim::{OracleError, SimClock, SimError, SimRng};

const MAX_KILLS: usize = 17;
const WITNESS_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CliStopReport {
    jobs: usize,
    parked: usize,
    confirmed_by_status: usize,
    confirmed_by_kill: usize,
    cancel_late_timed_out: usize,
    cancel_late_acknowledged: usize,
}

fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn check(cond: bool, field: &'static str) -> Result<(), SimError> {
    if cond { Ok(()) } else { Err(fail(field)) }
}

#[derive(Debug, Default)]
struct HandleLog {
    kills: usize,
    try_waits_after_kill: usize,
    confirmed: bool,
    confirmed_by_status: bool,
    statuses_seen: usize,
}

#[derive(Debug)]
struct Handle {
    log: Arc<Mutex<HandleLog>>,
    kill_failures: usize,
    poll_error: Option<ProcessError>,
    statuses: VecDeque<ProcessStopStatus>,
}

impl Handle {
    fn log(&self) -> std::sync::MutexGuard<'_, HandleLog> {
        self.log.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl SpawnedProcess for Handle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        if self.log().kills > 0 {
            self.log().try_waits_after_kill += 1;
        }
        match self.poll_error.take() {
            Some(e) => Err(e),
            None => Ok(None),
        }
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        let mut log = self.log();
        log.kills += 1;
        if log.kills > self.kill_failures {
            log.confirmed = true;
            Ok(())
        } else {
            Err(ProcessError::IoFailed("scripted kill refusal".to_owned()))
        }
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        let next = self.statuses.pop_front().unwrap_or(ProcessStopStatus::StillRunning);
        let mut log = self.log();
        log.statuses_seen += 1;
        if matches!(
            next,
            ProcessStopStatus::ConfirmedStopped(_) | ProcessStopStatus::ConfirmedWithOutput { .. }
        ) {
            log.confirmed = true;
            log.confirmed_by_status = true;
        }
        next
    }
}

#[derive(Debug, Default)]
struct Spawner {
    next: Option<Handle>,
}

impl ProcessSpawner for Spawner {
    type Handle = Handle;

    fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        self.next.take().ok_or(ProcessError::NoScriptedResponse)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trigger {
    Cancel,
    Deadline,
    PollIo,
    PollTimeout,
}

fn failing_output(rng: &mut SimRng) -> ProcessOutput {
    let exit = if rng.chance_percent(50) {
        ProcessExit::Signaled
    } else {
        ProcessExit::Exited(ExitCode::from(
            1 + u8::try_from(rng.next_usize_below(254)).unwrap_or(0),
        ))
    };
    ProcessOutput::new(exit, String::new(), "stopped")
}

pub(crate) fn harvested_witness() -> Result<ConfirmedTermination, SimError> {
    let mut spawner = ThreadedProcessSpawner::new(FakeProcessRunner::with_responses([Ok(
        ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new()),
    )]));
    let spec = CommandSpec {
        program: ProgramName::AGY,
        args: CommandArgs::empty(),
        stdin: CommandStdin::empty(),
        working_dir: None,
    };
    let mut handle = spawner.spawn(&spec).map_err(|_| fail("cli_stop_witness_spawn"))?;
    let clock = SystemClock::new();
    let start = clock.now();
    loop {
        if let Some(term) = handle.poll_stop_status().termination() {
            return Ok(term);
        }
        let waited = clock.now().as_millis().saturating_sub(start.as_millis());
        if Duration::from_millis(waited) > WITNESS_WAIT {
            return Err(fail("cli_stop_witness_timeout"));
        }
        std::thread::yield_now();
    }
}

fn build_scripted_handle(
    rng: &mut SimRng,
    trigger: Trigger,
    witness: ConfirmedTermination,
) -> (Arc<Mutex<HandleLog>>, Handle) {
    let kill_failures = [0usize, 1, 15, 16, 17, usize::MAX][rng.next_usize_below(6)];
    let pending = if rng.chance_percent(35) {
        [15usize, 16, 17, 24][rng.next_usize_below(4)]
    } else {
        rng.next_usize_below(6)
    };
    let mut statuses: VecDeque<ProcessStopStatus> = (0..pending)
        .map(|_| {
            if rng.chance_percent(50) {
                ProcessStopStatus::StillRunning
            } else {
                ProcessStopStatus::Inconclusive
            }
        })
        .collect();
    statuses.push_back(if rng.chance_percent(50) {
        ProcessStopStatus::ConfirmedStopped(witness)
    } else {
        ProcessStopStatus::ConfirmedWithOutput { output: failing_output(rng), termination: witness }
    });
    let log = Arc::new(Mutex::new(HandleLog::default()));
    let poll_error = match trigger {
        Trigger::PollIo => Some(ProcessError::IoFailed("scripted poll failure".to_owned())),
        Trigger::PollTimeout => {
            Some(ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<1>() })
        }
        Trigger::Cancel | Trigger::Deadline => None,
    };
    let handle = Handle { log: Arc::clone(&log), kill_failures, poll_error, statuses };
    (log, handle)
}

fn verify_terminal_shape(
    trigger: Trigger,
    terminal: &[WorkerReport<String>],
    confirmed_past_deadline: bool,
    report: &mut CliStopReport,
) -> Result<(), SimError> {
    let shape_ok = match (trigger, terminal) {
        (
            Trigger::Deadline | Trigger::PollTimeout,
            [WorkerReport::Failed { reason: FailureKind::TimedOut, .. }],
        ) => true,
        (Trigger::PollIo, [WorkerReport::Failed { reason, .. }]) => {
            !matches!(reason, FailureKind::TimedOut | FailureKind::Cancelled)
        }
        (
            Trigger::Cancel,
            [WorkerReport::CancelAcknowledged { .. }]
            | [
                WorkerReport::CancelAcknowledged { .. },
                WorkerReport::Failed { reason: FailureKind::Cancelled, .. },
            ],
        ) => {
            if confirmed_past_deadline {
                report.cancel_late_acknowledged += 1;
            }
            true
        }
        (Trigger::Cancel, [WorkerReport::Failed { reason: FailureKind::TimedOut, .. }])
            if confirmed_past_deadline =>
        {
            report.cancel_late_timed_out += 1;
            true
        }
        (Trigger::Cancel, [WorkerReport::Failed { reason, .. }]) => {
            !matches!(reason, FailureKind::TimedOut) || confirmed_past_deadline
        }
        (Trigger::Cancel | Trigger::Deadline | Trigger::PollIo | Trigger::PollTimeout, _) => false,
    };
    check(shape_ok, "cli_stop_terminal_shape")
}

struct DriveOutcome {
    terminal: Vec<WorkerReport<String>>,
    confirmed_past_deadline: bool,
}

#[expect(clippy::too_many_arguments, reason = "test driver groups per-job scenario parameters")]
fn drive_until_terminal(
    rng: &mut SimRng,
    port: &mut ConcurrentCliWorkerPort<Spawner, Arc<SimClock>>,
    clock: &Arc<SimClock>,
    log: &Arc<Mutex<HandleLog>>,
    job: JobId,
    trigger: Trigger,
    cancel_ev: EventId,
    timeout: CliTimeoutSecs,
    late_cancel: bool,
    fence_first: bool,
    early: Option<WorkerReport<String>>,
) -> Result<DriveOutcome, SimError> {
    let mut terminal: Vec<WorkerReport<String>> = early.into_iter().collect();
    let mut confirmed_at: Option<usize> = None;
    let mut confirmed_past_deadline = false;
    for step in 0..120 {
        if late_cancel && step == 3 {
            let _ = clock.advance(Duration::from_millis(timeout.as_millis()));
        }
        if trigger == Trigger::Cancel && (rng.chance_percent(15) || (fence_first && step == 2)) {
            let sig = if rng.chance_percent(20) {
                CancelSignal::FenceRetired
            } else {
                CancelSignal::Requested(cancel_ev)
            };
            port.send_cancel(job, sig);
        }
        while let Some(r) = port.poll_report() {
            check(r.job_id() == job, "cli_stop_foreign_report")?;
            terminal.push(r);
        }
        let (confirmed, kills, try_waits_after_kill) = {
            let l = log.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (l.confirmed, l.kills, l.try_waits_after_kill)
        };
        check(kills <= MAX_KILLS, "cli_stop_kill_attempts_unbounded")?;
        check(try_waits_after_kill == 0, "cli_stop_try_wait_after_kill")?;
        if confirmed && confirmed_at.is_none() {
            confirmed_at = Some(step);
            confirmed_past_deadline = late_cancel && step >= 3;
        }
        if terminal.is_empty() {
            check(
                !confirmed || confirmed_at.is_some_and(|c| step <= c + 1),
                "cli_stop_confirmed_not_reported",
            )?;
            if !confirmed {
                check(
                    port.job_ownership(job) == WorkerJobOwnership::Owned,
                    "cli_stop_released_early",
                )?;
                check(
                    port.retention_state() == WorkerRetentionState::RetainingWork,
                    "cli_stop_retention_early",
                )?;
            }
        } else {
            break;
        }
    }
    Ok(DriveOutcome { terminal, confirmed_past_deadline })
}

fn run_one(
    rng: &mut SimRng,
    n: u64,
    cancel_ev: EventId,
    witness: ConfirmedTermination,
    report: &mut CliStopReport,
) -> Result<(), SimError> {
    let trigger = [Trigger::Cancel, Trigger::Deadline, Trigger::PollIo, Trigger::PollTimeout]
        [rng.next_usize_below(4)];
    let (log, handle) = build_scripted_handle(rng, trigger, witness);
    let timeout = CliTimeoutSecs::const_new::<5>();
    let clock = Arc::new(SimClock::with_origin(
        MonotonicInstant::from_millis(rng.next_u64() % 1_000_000),
        EpochMillis::ZERO,
    ));
    let provider = [CliProviderKind::Agy, CliProviderKind::Codex][rng.next_usize_below(2)];
    let mut port = ConcurrentCliWorkerPort::with_clock(
        CliProviderConfig::new(provider).with_timeout_secs(timeout),
        Spawner { next: Some(handle) },
        Arc::clone(&clock),
        Vec::new(),
    );
    let job = JobId::try_from_u64(n).ok_or_else(|| fail("cli_stop_job"))?;
    port.dispatch(DispatchedJob {
        job_id: job,
        scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<1>(),
        input: EffectiveInput::new(
            CapabilityId::const_new::<7>(),
            Context::try_new(vec!["x".to_owned()]).unwrap_or_default(),
        ),
        deadline_epoch_ms: None,
    })
    .map_err(|_| fail("cli_stop_dispatch"))?;
    check(matches!(port.poll_report(), Some(WorkerReport::Started { .. })), "cli_stop_started")?;
    let early = port.poll_report();
    check(
        early.is_none() || matches!(trigger, Trigger::PollIo | Trigger::PollTimeout),
        "cli_stop_early_report",
    )?;

    let late_cancel = trigger == Trigger::Cancel && rng.chance_percent(30);
    let fence_first = trigger == Trigger::Cancel && rng.chance_percent(25);
    match trigger {
        Trigger::Deadline => {
            let _ = clock.advance(Duration::from_millis(timeout.as_millis() + rng.next_u64() % 3));
        }
        Trigger::Cancel => {
            let first_signal = if fence_first {
                CancelSignal::FenceRetired
            } else {
                CancelSignal::Requested(cancel_ev)
            };
            port.send_cancel(job, first_signal);
        }
        Trigger::PollIo | Trigger::PollTimeout => {}
    }

    let DriveOutcome { mut terminal, confirmed_past_deadline } = drive_until_terminal(
        rng,
        &mut port,
        &clock,
        &log,
        job,
        trigger,
        cancel_ev,
        timeout,
        late_cancel,
        fence_first,
        early,
    )?;
    check(!terminal.is_empty(), "cli_stop_never_reported")?;
    check(log.lock().is_ok_and(|l| l.confirmed), "cli_stop_reported_before_confirmation")?;
    for _ in 0..4 {
        if let Some(r) = port.poll_report() {
            terminal.push(r);
        }
    }
    let l = log.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if l.kills >= MAX_KILLS {
        report.parked += 1;
    }
    if l.confirmed_by_status {
        report.confirmed_by_status += 1;
    } else {
        report.confirmed_by_kill += 1;
    }
    drop(l);
    verify_terminal_shape(trigger, terminal.as_slice(), confirmed_past_deadline, report)?;
    check(port.job_ownership(job) != WorkerJobOwnership::Owned, "cli_stop_not_released")?;
    check(
        port.retention_state() == WorkerRetentionState::Clean
            || port.unacknowledged_report().is_some(),
        "cli_stop_retention_after",
    )?;
    report.jobs += 1;
    Ok(())
}

fn run_cli_stop_contract_chaos(seed: u64) -> Result<CliStopReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x5709_c0f1);
    let mut report = CliStopReport::default();
    let witness = harvested_witness()?;
    let mut env = DeterministicEnv::new();
    let cancel_ev =
        env.next_event_id(ProducerId::const_new::<1>()).map_err(|_| fail("cli_stop_cancel_ev"))?;
    for n in 1..=12 {
        run_one(&mut rng, n, cancel_ev, witness, &mut report)?;
    }
    Ok(report)
}

#[test]
fn cli_stop_contract_seeded_sweep() {
    let mut total = CliStopReport::default();
    for seed in 1..=16 {
        let rep = run_cli_stop_contract_chaos(seed);
        assert!(rep.is_ok(), "cli_stop_contract seed={seed} failed: {rep:?}");
        if let Ok(r) = rep {
            total.jobs += r.jobs;
            total.parked += r.parked;
            total.confirmed_by_status += r.confirmed_by_status;
            total.confirmed_by_kill += r.confirmed_by_kill;
        }
    }
    assert_eq!(total.jobs, 192);
    assert!(total.parked > 0);
    assert!(total.confirmed_by_status > 0);
    assert!(total.confirmed_by_kill > 0);
}

/// Check one CLI stop contract seed for the seed-window sweep.
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
pub(crate) fn check_seed(seed: u64) -> Result<(), SimError> {
    run_cli_stop_contract_chaos(seed).map(drop)
}
