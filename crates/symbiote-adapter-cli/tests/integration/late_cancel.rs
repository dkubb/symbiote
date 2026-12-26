//! A threaded CLI run that has finished keeps its result when its cancel comes later.

#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use symbiote_adapter_cli::{
    CliFailureDiagnostic, CliProviderConfig, CliTimeoutSecs, CommandSpec, ConcurrentCliWorkerPort,
    ProcessError, ProcessExit, ProcessFailure, ProcessOutput, ProcessRunner, ProcessSpawner,
    ProcessStopStatus, SpawnedProcess, ThreadedProcessHandle, ThreadedProcessSpawner,
};
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
use symbiote_petri::TransitionId;
use symbiote_runtime::{CancelSignal, DispatchedJob, ManualClock, WorkerPort, WorkerReport};

const JOB: JobId = JobId::const_new::<1>();
const LIMIT: Duration = Duration::from_secs(10);
const RECEIPT: &str = r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[]}"}"#;

/// Finishes at once with `output`. Each thread that runs it holds a clone of `_alive` until it has ended.
#[derive(Debug, Clone)]
struct Finishes {
    output: ProcessOutput,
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
        Ok(Some(self.output.clone()))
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

fn answer() -> ProcessOutput {
    ProcessOutput::new(ProcessExit::SUCCESS, RECEIPT, "")
}

/// The reports of a run, and why it failed.
type End = (Vec<WorkerReport<String>>, Option<CliFailureDiagnostic>);

/// Return the end of a run that finished with `output` before `after_the_end` was done with its
/// worker.
fn end_after(
    output: ProcessOutput,
    confirmed: Confirmed,
    after_the_end: impl FnOnce(&mut dyn WorkerPort<String>, &ManualClock),
) -> End {
    let (alive, clock) = (Arc::new(()), Arc::new(ManualClock::new()));
    let threads = ThreadedProcessSpawner::new(Finishes { output, _alive: Arc::clone(&alive) });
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
    let diagnostic = port.failure_diagnostic(JOB).cloned();
    (reports, diagnostic)
}

#[test]
fn finished_run_keeps_its_result_when_the_cancel_comes_later() {
    let not_cancelled = end_after(answer(), Confirmed::AtTheFirstKill, |_, _| {});
    assert!(matches!(not_cancelled.0.as_slice(), [WorkerReport::Succeeded { .. }]));
    for confirmed in [Confirmed::AtTheFirstKill, Confirmed::AtTheSecondKill] {
        assert_eq!(
            end_after(answer(), confirmed, |port, _| {
                port.send_cancel(JOB, CancelSignal::FenceRetired);
            }),
            not_cancelled
        );
    }
}

/// It died before the cancel could end it, so it failed. What it wrote is never an answer.
#[test]
fn run_that_a_signal_ended_has_failed_when_the_cancel_comes_later() {
    for stdout in ["", RECEIPT] {
        for confirmed in [Confirmed::AtTheFirstKill, Confirmed::AtTheSecondKill] {
            let output = ProcessOutput::new(ProcessExit::Signaled, stdout, "");
            let (reports, diagnostic) = end_after(output, confirmed, |port, _| {
                port.send_cancel(JOB, CancelSignal::FenceRetired);
            });
            let failed = WorkerReport::Failed { job: JOB, reason: FailureKind::CapabilityError };
            assert_eq!(reports, [failed]);
            let exit = diagnostic.and_then(|diagnostic| diagnostic.exit());
            assert_eq!(exit, Some(ProcessExit::Signaled));
        }
    }
}

#[test]
fn finished_run_that_is_cancelled_after_its_time_limit_has_timed_out() {
    let (reports, _) = end_after(answer(), Confirmed::AtTheFirstKill, |port, clock| {
        let _ = clock.advance_millis(CliTimeoutSecs::DEFAULT.as_millis());
        port.send_cancel(JOB, CancelSignal::FenceRetired);
    });
    let timed_out = WorkerReport::Failed { job: JOB, reason: FailureKind::TimedOut };
    assert_eq!(reports, [timed_out]);
}
