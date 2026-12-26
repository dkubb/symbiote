//! A CLI `Job` whose runner can't prove that its process stopped keeps its capacity.

#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::sync::atomic::AtomicBool;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use symbiote_adapter_cli::{
    CapabilityTaskRouter, CliFailureClass, CliProviderConfig, CliTimeoutSecs, CommandSpec,
    ConcurrentCliWorkerPort, LivenessTimeoutSecs, ProcessError, ProcessFailure, ProcessOutput,
    ProcessRunner, ProcessSpawner, ProcessStopStatus, PromptText, SharedProcessRunner,
    SpawnedProcess, SyntheticOutcome, TaskRoute, TaskRouteKey, ThreadedProcessHandle,
    ThreadedProcessSpawner, UnroutedJobPolicy, build_command_spec,
};
use symbiote_atlas::{InMemoryPatternCatalog, sequence};
use symbiote_context::{Context, ContextStore, EffectiveInput};
use symbiote_kernel::{CapabilityId, FailureKind, JobId, JobPhase, ROOT_SCOPE_ID, SessionId};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, DispatchedJob, InMemoryEventLogStore, ManualClock, TickKind,
    WorkerJobOwnership, WorkerPort, WorkerReport,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

const JOB: JobId = JobId::const_new::<1>();
const OTHER: JobId = JobId::const_new::<2>();
const LIMIT: Duration = Duration::from_secs(10);

/// A way to end a run without proof that the process stopped.
#[derive(Debug, Clone, Copy)]
enum LostRun {
    /// The failure says "terminal", but its error says "not confirmed".
    WrongTerminal,
    Panic,
}

impl LostRun {
    fn end(self) -> Result<Option<ProcessOutput>, ProcessFailure> {
        match self {
            Self::WrongTerminal => Err(ProcessFailure::Terminal(
                ProcessError::UnconfirmedTermination("the child may still run".to_owned()),
            )),
            Self::Panic => std::panic::resume_unwind(Box::new("planted runner panic")),
        }
    }
}

#[derive(Debug, Clone)]
struct LosingRunner(LostRun);

impl ProcessRunner for LosingRunner {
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
        self.0.end()
    }
}

type LosingWorker = ConcurrentCliWorkerPort<ThreadedProcessSpawner<LosingRunner>>;
type LosingCoordinator = Coordinator<
    String,
    InMemoryEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    LosingWorker,
    DeterministicEnv,
    CausalFifoRanker,
>;

fn worker(lost: LostRun) -> LosingWorker {
    let spawner = ThreadedProcessSpawner::new(LosingRunner(lost));
    ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new())
}

fn job(job_id: JobId) -> DispatchedJob<String> {
    DispatchedJob {
        job_id,
        scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<1>(),
        input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
        deadline_epoch_ms: None,
    }
}

fn policy() -> SchedulerPolicy<CausalFifoRanker> {
    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker)
}

/// Start a session with one `Job`, and tick until its run has ended.
fn coordinator_after_lost_run(lost: LostRun) -> Option<LosingCoordinator> {
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        worker(lost),
        DeterministicEnv::new(),
        policy(),
        ContextStore::new(),
    );
    let workflow = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let tag = GuardTag::const_new::<1>();
    drop(coord.start_session(SessionId::const_new::<1>(), workflow, Context::empty(), tag).ok()?);
    let started = Instant::now();
    while coord.worker().held_failure_diagnostic(JOB).is_none() {
        assert!(started.elapsed() < LIMIT, "the run did not end");
        drop(coord.tick().ok()?);
    }
    // Take in what the worker may have reported about the end.
    while coord.tick().ok()?.kind() == TickKind::Progressed {}
    Some(coord)
}

fn phase(coord: &LosingCoordinator) -> Option<JobPhase> {
    coord.view().job(JOB).map(symbiote_kernel::JobRecord::phase)
}

fn keeps_its_capacity_until_a_new_worker_takes_over(lost: LostRun) {
    let checked = (|| -> Option<()> {
        let mut coord = coordinator_after_lost_run(lost)?;
        assert_eq!(phase(&coord), Some(JobPhase::Running));
        assert_eq!(coord.worker().job_ownership(JOB), WorkerJobOwnership::Owned);
        assert_eq!(coord.worker().in_flight_count(), 1);

        // A cancel can't confirm the stop either. The session waits, but each tick returns.
        drop(coord.request_cancel(JOB).ok()?);
        for _ in 0..100 {
            assert_eq!(coord.tick().ok()?.kind(), TickKind::Blocked);
        }
        assert_eq!(phase(&coord), Some(JobPhase::Running));
        assert_eq!(coord.worker().in_flight_count(), 1);

        // The process of the session ends, and the next one has a new worker.
        let (store, contexts) = (coord.store().clone(), coord.contexts().clone());
        drop(coord);
        let mut recovered = Coordinator::recover(
            store,
            InMemoryPatternCatalog::new(),
            worker(lost),
            DeterministicEnv::new(),
            policy(),
            contexts,
        )
        .ok()?;
        assert_eq!(recovered.tick().ok()?.kind(), TickKind::Progressed);
        assert_eq!(phase(&recovered), Some(JobPhase::InDoubt));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn job_with_a_wrong_terminal_failure_keeps_its_capacity() {
    keeps_its_capacity_until_a_new_worker_takes_over(LostRun::WrongTerminal);
}

#[test]
fn job_whose_runner_panicked_keeps_its_capacity() {
    keeps_its_capacity_until_a_new_worker_takes_over(LostRun::Panic);
}

#[test]
fn diagnostic_says_that_the_runner_panicked() {
    let summary = coordinator_after_lost_run(LostRun::Panic).and_then(|coord| {
        coord
            .worker()
            .held_failure_diagnostic(JOB)
            .map(|diagnostic| diagnostic.summary().to_owned())
    });
    assert_eq!(summary.as_deref(), Some("process runner panicked"));
}

/// Tells when it runs, waits, and then fails or panics.
#[derive(Debug, Clone)]
struct Gated {
    panics: bool,
    entered: Arc<Barrier>,
    release: Arc<Barrier>,
}

impl ProcessRunner for Gated {
    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        let _ = self.entered.wait();
        let _ = self.release.wait();
        if self.panics {
            std::panic::resume_unwind(Box::new("planted runner panic"))
        }
        Err(ProcessError::NoScriptedResponse)
    }
}

fn is_failure_of(report: &WorkerReport<String>, of: JobId) -> bool {
    matches!(report, WorkerReport::Failed { job, .. } if *job == of)
}

fn gated(panics: bool) -> (SharedProcessRunner<Gated>, Arc<Barrier>, Arc<Barrier>) {
    let (entered, release) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
    let gated = Gated { panics, entered: Arc::clone(&entered), release: Arc::clone(&release) };
    (SharedProcessRunner::new(gated), entered, release)
}

#[test]
fn panic_under_a_shared_lock_ends_the_waiting_job_and_keeps_the_panicked_one() {
    let (runner, entered, release) = gated(true);
    let spawner = ThreadedProcessSpawner::new(runner);
    let mut port = ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new());
    assert_eq!(port.dispatch(job(JOB)), Ok(()));
    let _ = entered.wait();
    assert_eq!(port.dispatch(job(OTHER)), Ok(()));
    let _ = release.wait();

    let mut ended = Vec::new();
    let started = Instant::now();
    while !ended.iter().any(|report| is_failure_of(report, OTHER))
        || port.held_failure_diagnostic(JOB).is_none()
    {
        assert!(started.elapsed() < LIMIT, "ended: {ended:?}");
        ended.extend(port.poll_report());
    }

    // The process of the waiting job never started, so its end is known.
    ended.retain(|report| !matches!(report, WorkerReport::Started { .. }));
    assert_eq!(
        ended,
        vec![WorkerReport::Failed { job: OTHER, reason: FailureKind::CapabilityError }]
    );
    assert_eq!(port.job_ownership(OTHER), WorkerJobOwnership::Unknown);
    assert_eq!(port.job_ownership(JOB), WorkerJobOwnership::Owned);
    assert_eq!(port.in_flight_count(), 1);
}

fn stop_status(handle: &mut ThreadedProcessHandle) -> ProcessStopStatus {
    let started = Instant::now();
    loop {
        match handle.poll_stop_status() {
            ProcessStopStatus::StillRunning if started.elapsed() < LIMIT => {
                std::thread::yield_now();
            }
            status => return status,
        }
    }
}

fn spec() -> Option<CommandSpec> {
    Some(build_command_spec(
        &CliProviderConfig::agy(),
        &PromptText::try_new("goal".to_owned()).ok()?,
    ))
}

#[test]
fn run_that_was_cancelled_before_it_started_is_a_confirmed_stop() {
    let checked = (|| -> Option<()> {
        let (runner, entered, release) = gated(false);
        let mut spawner = ThreadedProcessSpawner::new(runner);
        let mut first = spawner.spawn(&spec()?).ok()?;
        let _ = entered.wait();
        let mut skipped = spawner.spawn(&spec()?).ok()?;
        // It waits for the lock or has not started yet, so this only marks it as cancelled.
        assert!(skipped.kill().is_err() || skipped.poll_stop_status().is_confirmed());
        let _ = release.wait();

        // If it had started, it would wait for a second release that never comes.
        assert!(stop_status(&mut skipped).is_confirmed());
        assert!(stop_status(&mut first).is_confirmed());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn run_that_panicked_is_not_a_confirmed_stop() {
    let checked = (|| -> Option<()> {
        let (runner, entered, release) = gated(true);
        let mut spawner = ThreadedProcessSpawner::new(runner);
        let mut handle = spawner.spawn(&spec()?).ok()?;
        let _ = entered.wait();
        let _ = release.wait();

        let started = Instant::now();
        let mut polled = handle.try_wait();
        while polled == Ok(None) && started.elapsed() < LIMIT {
            std::thread::yield_now();
            polled = handle.try_wait();
        }
        assert_eq!(polled, Err(ProcessError::RunnerPanicked));
        assert_eq!(stop_status(&mut handle), ProcessStopStatus::Inconclusive);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// A process that can't be stopped, and whose end nobody can confirm.
struct Unstoppable {
    poll_fails: bool,
}

impl SpawnedProcess for Unstoppable {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        if self.poll_fails { Err(ProcessError::IoFailed("planted".to_owned())) } else { Ok(None) }
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Err(ProcessError::IoFailed("planted".to_owned()))
    }
}

struct UnstoppableSpawner {
    start_fails: bool,
    poll_fails: bool,
}

impl ProcessSpawner for UnstoppableSpawner {
    type Handle = Unstoppable;

    fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        if self.start_fails {
            return Err(ProcessError::UnconfirmedTermination("planted".to_owned()));
        }
        Ok(Unstoppable { poll_fails: self.poll_fails })
    }
}

/// The start can fail too, with a child that may still run. A `Job` without a process has no
/// failure to tell.
#[test]
fn diagnostic_is_given_for_a_failed_start_but_not_for_a_synthetic_job() {
    let mut router = CapabilityTaskRouter::new();
    let synthetic = TransitionId::const_new::<2>();
    let route = TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>()));
    let key = TaskRouteKey::root(synthetic, CapabilityId::const_new::<1>());
    assert_eq!(router.insert(key, route), Ok(None));
    let spawner = UnstoppableSpawner { start_fails: true, poll_fails: false };
    let mut port = ConcurrentCliWorkerPort::with_clock(
        CliProviderConfig::agy(),
        spawner,
        ManualClock::new(),
        Vec::new(),
    )
    .with_task_router(router.with_unrouted_policy(UnroutedJobPolicy::AllowFallback));
    assert_eq!(port.dispatch(job(JOB)), Ok(()));
    assert_eq!(port.dispatch(DispatchedJob { transition: synthetic, ..job(OTHER) }), Ok(()));
    let held = port.held_failure_diagnostic(JOB).map(|held| held.class());
    assert_eq!(held, Some(CliFailureClass::PollFailed));
    assert_eq!(port.held_failure_diagnostic(OTHER), None);
}

/// Let a run end for one reason, and return what the worker says while the `Job` is held.
fn class_while_held(poll_fails: bool, after_secs: u16, cancel: bool) -> Vec<CliFailureClass> {
    let config = CliProviderConfig::agy()
        .with_timeout_secs(CliTimeoutSecs::const_new::<20>())
        .with_liveness_timeout_secs(Some(LivenessTimeoutSecs::const_new::<5>()));
    let spawner = UnstoppableSpawner { start_fails: false, poll_fails };
    let mut port =
        ConcurrentCliWorkerPort::with_clock(config, spawner, ManualClock::new(), Vec::new());
    assert_eq!(port.dispatch(job(JOB)), Ok(()));
    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: JOB }));
    assert_eq!(port.held_failure_diagnostic(JOB), None);
    let _ = port.clock().advance_millis(u64::from(after_secs) * 1_000);
    if cancel {
        port.send_cancel(JOB, symbiote_runtime::CancelSignal::FenceRetired);
    }

    // First the worker tries to kill the process, and after many tries it only waits.
    let mut classes = Vec::new();
    for _ in 0..1_000 {
        assert_eq!(port.poll_report(), None);
        assert_eq!(port.job_ownership(JOB), WorkerJobOwnership::Owned);
        classes.extend(port.held_failure_diagnostic(JOB).map(|held| held.class()));
    }
    assert_eq!(classes.len(), 1_000);
    classes.dedup();
    classes
}

#[test]
fn held_job_says_why_it_was_stopped_for_every_reason() {
    assert_eq!(class_while_held(false, 0, true), [CliFailureClass::Cancelled]);
    assert_eq!(class_while_held(false, 20, false), [CliFailureClass::TimedOut]);
    assert_eq!(class_while_held(false, 5, false), [CliFailureClass::LivenessTimedOut]);
    assert_eq!(class_while_held(true, 0, false), [CliFailureClass::PollFailed]);
}

/// Notes the schema file that its run was given, and then ends without a confirmed stop.
#[derive(Debug, Clone)]
struct SeesSchema {
    lost: LostRun,
    schema: Arc<Mutex<Option<PathBuf>>>,
    /// Lets the run end only after its worker has handed over the schema file.
    dispatched: Arc<Mutex<Receiver<()>>>,
}

impl ProcessRunner for SeesSchema {
    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        Err(ProcessError::NoScriptedResponse)
    }

    fn run_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        _cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        let path = spec
            .args
            .as_slice()
            .windows(2)
            .find(|pair| pair[0] == "--output-schema")
            .map(|pair| PathBuf::from(&pair[1]))
            .filter(|path| path.is_file());
        if let Ok(mut schema) = self.schema.lock() {
            *schema = path;
        }
        let dispatched = self.dispatched.lock().map(|told| told.recv_timeout(LIMIT));
        if !matches!(dispatched, Ok(Ok(()))) {
            let error = ProcessError::IoFailed("the dispatch did not end".to_owned());
            return Err(ProcessFailure::Terminal(error));
        }
        self.lost.end()
    }
}

#[test]
fn schema_file_stays_as_long_as_the_process_may_still_run() {
    for lost in [LostRun::WrongTerminal, LostRun::Panic] {
        let checked = (|| -> Option<PathBuf> {
            let (dispatch_ended, told) = channel();
            let runner =
                SeesSchema { lost, schema: Arc::default(), dispatched: Arc::new(Mutex::new(told)) };
            let schema = Arc::clone(&runner.schema);
            let spawner = ThreadedProcessSpawner::new(runner);
            let mut port =
                ConcurrentCliWorkerPort::new(CliProviderConfig::codex(), spawner, Vec::new());
            port.dispatch(job(JOB)).ok()?;
            // If nothing was started, nobody listens. Then the wait below fails.
            let _unheard = dispatch_ended.send(());
            let started = Instant::now();
            while port.held_failure_diagnostic(JOB).is_none() {
                assert!(started.elapsed() < LIMIT, "the run did not end");
                drop(port.poll_report());
            }
            let path = schema.lock().ok()?.clone()?;
            assert!(path.is_file());
            assert_eq!(port.job_ownership(JOB), WorkerJobOwnership::Owned);
            drop(port);
            Some(path)
        })();
        // Without the worker nobody waits for the process any more.
        assert!(checked.is_some_and(|path| !path.exists()));
    }
}
