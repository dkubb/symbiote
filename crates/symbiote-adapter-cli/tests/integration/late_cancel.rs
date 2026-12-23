//! A threaded CLI run that has finished keeps its result when its cancel comes later.

#![forbid(unsafe_code)]

use core::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use symbiote_adapter_cli::{
    CliProviderConfig, CliTimeoutSecs, CommandSpec, ConcurrentCliWorkerPort, ProcessError,
    ProcessExit, ProcessFailure, ProcessOutput, ProcessRunner, ProcessSpawner, ProcessStopStatus,
    SpawnedProcess, ThreadedProcessHandle, ThreadedProcessSpawner,
};
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
use symbiote_petri::TransitionId;
use symbiote_runtime::{CancelSignal, DispatchedJob, ManualClock, WorkerPort, WorkerReport};

const JOB: JobId = JobId::const_new::<1>();
const LIMIT: Duration = Duration::from_secs(10);
const RECEIPT: &str = r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[]}"}"#;

/// Finishes at once. Each thread that runs it holds a clone of `_alive` until it has ended.
#[derive(Debug, Clone)]
struct Finishes {
    _alive: Arc<()>,
}

impl ProcessRunner for Finishes {
    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        Err(ProcessError::NoScriptedResponse)
    }

    fn run_with_stop_handle(
        &mut self,
        _spec: &CommandSpec,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        _cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, RECEIPT, "")))
    }
}

/// When a kill of a run that has finished is confirmed.
#[derive(Debug, Clone, Copy)]
enum Confirmed {
    AtTheFirstKill,
    AtTheSecondKill,
}

struct Handle {
    run: ThreadedProcessHandle,
    confirmed: Confirmed,
}

impl SpawnedProcess for Handle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        self.run.try_wait()
    }

    /// Only for a run that has finished: it waits until its handle knows that.
    fn kill(&mut self) -> Result<(), ProcessError> {
        if matches!(self.confirmed, Confirmed::AtTheSecondKill) {
            self.confirmed = Confirmed::AtTheFirstKill;
            return Err(ProcessError::IoFailed("not yet".to_owned()));
        }
        let started = Instant::now();
        while let Err(error) = self.run.kill() {
            if started.elapsed() > LIMIT {
                return Err(error);
            }
            std::thread::yield_now();
        }
        Ok(())
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        self.run.poll_stop_status()
    }
}

struct Spawner {
    threads: ThreadedProcessSpawner<Finishes>,
    confirmed: Confirmed,
}

impl ProcessSpawner for Spawner {
    type Handle = Handle;

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Handle, ProcessError> {
        Ok(Handle { run: self.threads.spawn(spec)?, confirmed: self.confirmed })
    }
}

/// Return the reports of a run that finished before `after_the_end` was done with its worker.
fn reports_after(
    confirmed: Confirmed,
    after_the_end: impl FnOnce(&mut dyn WorkerPort<String>, &ManualClock),
) -> Vec<WorkerReport<String>> {
    let (alive, clock) = (Arc::new(()), Arc::new(ManualClock::new()));
    let threads = ThreadedProcessSpawner::new(Finishes { _alive: Arc::clone(&alive) });
    let spawner = Spawner { threads, confirmed };
    let config = CliProviderConfig::agy();
    let mut port =
        ConcurrentCliWorkerPort::with_clock(config, spawner, Arc::clone(&clock), Vec::new());
    let dispatched = port.dispatch(DispatchedJob {
        job_id: JOB,
        scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<1>(),
        input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
        deadline_epoch_ms: None,
    });
    assert_eq!(dispatched, Ok(()));
    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: JOB }));

    let started = Instant::now();
    // One is ours, and one is in the runner of the spawner.
    while Arc::strong_count(&alive) > 2 {
        assert!(started.elapsed() < LIMIT, "the run did not end");
        std::thread::yield_now();
    }
    after_the_end(&mut port, &clock);

    let mut reports = Vec::new();
    while port.in_flight_count() > 0 {
        assert!(started.elapsed() < LIMIT, "no end was reported");
        reports.extend(port.poll_report());
    }
    reports.extend(core::iter::from_fn(|| port.poll_report()));
    reports
}

#[test]
fn finished_run_keeps_its_result_when_the_cancel_comes_later() {
    let not_cancelled = reports_after(Confirmed::AtTheFirstKill, |_, _| {});
    assert!(matches!(not_cancelled.as_slice(), [WorkerReport::Succeeded { .. }]));
    for confirmed in [Confirmed::AtTheFirstKill, Confirmed::AtTheSecondKill] {
        assert_eq!(
            reports_after(confirmed, |port, _| port.send_cancel(JOB, CancelSignal::FenceRetired)),
            not_cancelled
        );
    }
}

#[test]
fn finished_run_that_is_cancelled_after_its_time_limit_has_timed_out() {
    let reports = reports_after(Confirmed::AtTheFirstKill, |port, clock| {
        let _ = clock.advance_millis(CliTimeoutSecs::DEFAULT.as_millis());
        port.send_cancel(JOB, CancelSignal::FenceRetired);
    });
    let timed_out = WorkerReport::Failed { job: JOB, reason: FailureKind::TimedOut };
    assert_eq!(reports, [timed_out]);
}
