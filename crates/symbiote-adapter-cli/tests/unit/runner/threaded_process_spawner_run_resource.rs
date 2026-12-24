use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Barrier, Weak, mpsc};

use super::*;
use crate::ThreadedProcessHandle;

/// Says that it still runs, until the test lets it stop.
struct StopsWhenToldTo(Arc<AtomicBool>);

impl SpawnedProcess for StopsWhenToldTo {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(None)
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Err(ProcessError::IoFailed("EPERM".to_owned()))
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        if self.0.load(Ordering::Acquire) {
            StoppedWithOutput.poll_stop_status()
        } else {
            ProcessStopStatus::StillRunning
        }
    }
}

/// Waits for `go`, and then ends without a confirmed stop.
#[derive(Clone)]
struct EndsUnconfirmed {
    go: Arc<Barrier>,
    stopped: Option<Arc<AtomicBool>>,
}

impl ProcessRunner for EndsUnconfirmed {
    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        Err(ProcessError::NoScriptedResponse)
    }

    fn run_with_stop_handle(
        &mut self,
        _spec: &CommandSpec,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        _cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, crate::ProcessFailure> {
        let _ = self.go.wait();
        let Some(stopped) = self.stopped.clone() else {
            std::panic::resume_unwind(Box::new("planted runner panic"));
        };
        let _ = self.go.wait();
        Err(crate::ProcessFailure::with_unconfirmed_stop(
            ProcessError::UnconfirmedTermination("may still run".to_owned()),
            crate::BoxedSpawnedProcess::new(Box::new(StopsWhenToldTo(stopped))),
        ))
    }
}

/// A run that has started, and the resource that it holds.
struct Started {
    handle: ThreadedProcessHandle,
    /// Reaches the resource as long as anyone holds it.
    resource: Weak<()>,
    go: Arc<Barrier>,
    ended: mpsc::Receiver<()>,
}

fn run_with_resource(stopped: Option<Arc<AtomicBool>>) -> Option<Started> {
    let spec = sample_spec("cli", &[], "")?;
    let go = Arc::new(Barrier::new(2));
    let (ended_tx, ended) = mpsc::sync_channel(1);
    let runner = EndsUnconfirmed { go: Arc::clone(&go), stopped };
    let mut handle = ThreadedProcessSpawner::new(runner)
        .spawn_with_join_signal(&spec, None, None, None, ended_tx)
        .ok()?;
    let resource = Arc::new(());
    let seen = Arc::downgrade(&resource);
    assert!(handle.retain_resource(Box::new(resource)).is_none());
    let _ = go.wait();
    Some(Started { handle, resource: seen, go, ended })
}

#[test]
fn second_resource_of_a_run_comes_back() {
    let checked =
        run_with_resource(None).and_then(|mut run| run.handle.retain_resource(Box::new(())));
    assert!(checked.is_some());
}

#[test]
fn resource_stays_until_the_stop_of_its_run_is_confirmed() {
    let stopped = Arc::new(AtomicBool::new(false));
    let checked = run_with_resource(Some(Arc::clone(&stopped))).and_then(|run| {
        let Started { mut handle, resource, go, ended } = run;
        let _ = go.wait();
        ended.recv_timeout(Duration::from_secs(10)).ok()?;
        assert!(resource.upgrade().is_some());
        assert!(matches!(handle.try_wait(), Err(ProcessError::UnconfirmedTermination(_))));
        assert_eq!(handle.poll_stop_status(), ProcessStopStatus::StillRunning);
        assert!(resource.upgrade().is_some());
        stopped.store(true, Ordering::Release);
        assert!(handle.poll_stop_status().is_confirmed());
        assert!(resource.upgrade().is_none());
        handle.retain_resource(Box::new(()))
    });
    assert!(checked.is_some());
}

#[test]
fn resource_of_a_run_that_panicked_stays_as_long_as_its_handle() {
    let checked = run_with_resource(None).and_then(|run| {
        let Started { mut handle, resource, ended, .. } = run;
        ended.recv_timeout(Duration::from_secs(10)).ok()?;
        assert_eq!(handle.try_wait(), Err(ProcessError::RunnerPanicked));
        assert!(handle.kill().is_err());
        assert!(resource.upgrade().is_some());
        drop(handle);
        Some(resource.upgrade().is_none())
    });
    assert_eq!(checked, Some(true));
}

#[test]
fn resource_stays_for_a_run_that_outlives_its_handle() {
    let checked = run_with_resource(Some(Arc::default())).and_then(|run| {
        let Started { handle, resource, go, ended } = run;
        drop(handle);
        assert!(resource.upgrade().is_some());
        let _ = go.wait();
        ended.recv_timeout(Duration::from_secs(10)).ok()?;
        Some(resource.upgrade().is_none())
    });
    assert_eq!(checked, Some(true));
}
