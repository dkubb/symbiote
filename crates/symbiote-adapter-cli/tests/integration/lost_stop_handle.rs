//! The only stop handle of a threaded run isn't lost when nobody waits for the run any more.

#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr as _;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use symbiote_adapter_cli::{
    BoxedSpawnedProcess, CliProviderConfig, CliTimeoutSecs, CliWorkerPort, CommandArgs,
    CommandSpec, CommandStdin, ProcessError, ProcessFailure, ProcessOutput, ProcessRunner,
    ProcessSpawner as _, ProcessStopStatus, ProgramName, SpawnedProcess, ThreadedProcessSpawner,
};
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, JobId, ROOT_SCOPE_ID};
use symbiote_petri::TransitionId;
use symbiote_runtime::{DispatchedJob, WorkerJobOwnership, WorkerPort as _, WorkerReport};

const LIMIT: Duration = Duration::from_secs(10);

/// Counts its kills. It never says that it has stopped, so it stays in the pool.
struct Stop(Arc<AtomicUsize>);

impl SpawnedProcess for Stop {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(None)
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        let _ = self.0.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

/// Waits until it is told to go on, and then leaves a process behind that may still run.
#[derive(Clone)]
struct Leaves {
    entered: SyncSender<()>,
    go_on: Arc<Mutex<Receiver<()>>>,
    kills: Arc<AtomicUsize>,
    alive: Arc<()>,
}

impl ProcessRunner for Leaves {
    fn run(&mut self, _: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        Err(ProcessError::NoScriptedResponse)
    }

    fn run_with_stop_handle(
        &mut self,
        _: &CommandSpec,
        _: Option<CliTimeoutSecs>,
        _: Option<u64>,
        _: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        let _waited_for = self.entered.send(());
        if let Ok(go_on) = self.go_on.lock() {
            let _told = go_on.recv_timeout(LIMIT);
        }
        Err(ProcessFailure::with_unconfirmed_stop(
            ProcessError::UnconfirmedTermination("may run".to_owned()),
            BoxedSpawnedProcess::new(Box::new(Stop(Arc::clone(&self.kills)))),
        ))
    }
}

fn spec() -> Option<CommandSpec> {
    Some(CommandSpec {
        program: ProgramName::from_str("cli").ok()?,
        args: CommandArgs::empty(),
        stdin: CommandStdin::empty(),
        working_dir: None,
    })
}

/// When the handle of the run is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dropped {
    BeforeTheRunEnds,
    WhenTheEndIsUnread,
    AfterTheEndWasRead,
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < LIMIT, "not in time: {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn only_stop_handle_is_used_whenever_its_run_is_dropped() {
    use Dropped::{AfterTheEndWasRead, BeforeTheRunEnds, WhenTheEndIsUnread};

    for dropped in [BeforeTheRunEnds, WhenTheEndIsUnread, AfterTheEndWasRead] {
        let checked = (|| -> Option<()> {
            let (entered, has_entered) = sync_channel(1);
            let (go_on, told) = sync_channel(1);
            let leaves = Leaves {
                entered,
                go_on: Arc::new(Mutex::new(told)),
                kills: Arc::default(),
                alive: Arc::new(()),
            };
            let (kills, alive) = (Arc::clone(&leaves.kills), Arc::clone(&leaves.alive));
            let mut handle = ThreadedProcessSpawner::new(leaves).spawn(&spec()?).ok()?;
            // A run that is dropped before that would be skipped, and leave nothing behind.
            has_entered.recv_timeout(LIMIT).ok()?;
            if dropped == BeforeTheRunEnds {
                drop(handle);
                go_on.send(()).ok()?;
            } else {
                go_on.send(()).ok()?;
                // One is ours. The thread has dropped the other one after it sent the end.
                wait_until("end of the thread", || Arc::strong_count(&alive) == 1);
                if dropped == AfterTheEndWasRead {
                    wait_until("status", || {
                        handle.poll_stop_status() != ProcessStopStatus::StillRunning
                    });
                    assert_eq!(kills.load(Ordering::Acquire), 0);
                }
                drop(handle);
            }
            wait_until("use of the stop handle", || kills.load(Ordering::Acquire) > 0);
            Some(())
        })();
        assert_eq!(checked, Some(()), "{dropped:?}");
    }
}

/// The worker holds the handle of a run whose stop isn't confirmed.
#[test]
fn only_stop_handle_is_used_when_the_worker_that_holds_it_is_dropped() {
    let checked = (|| -> Option<()> {
        let (entered, _has_entered) = sync_channel(1);
        let (go_on, told) = sync_channel(1);
        go_on.send(()).ok()?;
        let leaves = Leaves {
            entered,
            go_on: Arc::new(Mutex::new(told)),
            kills: Arc::default(),
            alive: Arc::new(()),
        };
        let (kills, alive) = (Arc::clone(&leaves.kills), Arc::clone(&leaves.alive));
        let mut worker = CliWorkerPort::new(CliProviderConfig::agy(), leaves, Vec::new());
        let job = JobId::const_new::<1>();
        worker
            .dispatch(DispatchedJob {
                job_id: job,
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                deadline_epoch_ms: None,
            })
            .ok()?;
        assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job }));
        assert_eq!(worker.poll_report(), None);
        assert_eq!(worker.job_ownership(job), WorkerJobOwnership::Owned);
        assert_eq!(kills.load(Ordering::Acquire), 0);
        drop(worker);
        assert_eq!(Arc::strong_count(&alive), 1);
        wait_until("use of the stop handle", || kills.load(Ordering::Acquire) > 0);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
