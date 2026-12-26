//! Synchronization helper for tests using `ThreadedProcessSpawner` with real sleep.
//!
//! Tracks active worker runs from `prepare_threaded` through thread exit so test
//! poll budgets count only handover polls rather than time spent inside slow
//! background worker runs.

use core::sync::atomic::AtomicBool;
use core::time::Duration;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Instant;

use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandSpec, ProcessError, ProcessFailure, ProcessOutput,
    ProcessRunner, ThreadedProcessSpawner,
};

/// Upper bound for waiting on in-progress worker runs before falling back to a
/// normal poll sleep so a genuinely wedged test still terminates cleanly.
const WORKER_WAIT_WATCHDOG: Duration = Duration::from_secs(120);

#[derive(Default)]
struct RunCounts {
    begun: u64,
    ended: u64,
}

#[derive(Clone, Default)]
struct WorkerWait {
    state: Arc<(Mutex<RunCounts>, Condvar)>,
}

impl WorkerWait {
    fn begin_run(&self) -> RunGuard {
        let (lock, _) = &*self.state;
        let mut counts = lock.lock().unwrap_or_else(PoisonError::into_inner);
        counts.begun = counts.begun.saturating_add(1);
        drop(counts);
        RunGuard { wait: self.clone() }
    }

    fn sleep(&self, duration: Duration) {
        let (lock, condvar) = &*self.state;
        let started = Instant::now();
        let mut counts = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while counts.begun > counts.ended {
            let Some(remaining) = WORKER_WAIT_WATCHDOG.checked_sub(started.elapsed()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            let (next_counts, timeout_result) =
                condvar.wait_timeout(counts, remaining).unwrap_or_else(PoisonError::into_inner);
            counts = next_counts;
            if timeout_result.timed_out() {
                break;
            }
        }
        drop(counts);
        std::thread::sleep(duration);
    }
}

struct RunGuard {
    wait: WorkerWait,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        let (lock, condvar) = &*self.wait.state;
        let mut counts = lock.lock().unwrap_or_else(PoisonError::into_inner);
        counts.ended = counts.ended.saturating_add(1);
        condvar.notify_all();
    }
}

/// [`ProcessRunner`] wrapper that counts threaded runs begun and ended so a
/// paired sleep closure waits for active runs before consuming blocked polls.
pub(crate) struct TrackedProcessRunner<R> {
    inner: R,
    wait: WorkerWait,
    _active: Option<RunGuard>,
}

impl<R> TrackedProcessRunner<R> {
    const fn new(inner: R, wait: WorkerWait) -> Self {
        Self { inner, wait, _active: None }
    }
}

impl<R: Clone> Clone for TrackedProcessRunner<R> {
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone(), wait: self.wait.clone(), _active: None }
    }
}

impl<R: ProcessRunner + Clone> ProcessRunner for TrackedProcessRunner<R> {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.inner.run(spec)
    }

    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        self.inner.max_timeout()
    }

    fn run_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<ProcessOutput, ProcessError> {
        self.inner.run_with_timeout(spec, timeout)
    }

    fn run_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<ProcessOutput, ProcessError> {
        self.inner.run_with_budget(spec, timeout, budget_ms)
    }

    fn prepare_threaded(&mut self, spec: &CommandSpec) -> Self
    where
        Self: Clone,
    {
        let prepared = self.inner.prepare_threaded(spec);
        let guard = self.wait.begin_run();
        Self { inner: prepared, wait: self.wait.clone(), _active: Some(guard) }
    }

    fn prepare_threaded_with(&mut self, spec: &CommandSpec, fallback: Self) -> Self
    where
        Self: Sized,
    {
        let prepared = self.inner.prepare_threaded_with(spec, fallback.inner);
        let guard = self.wait.begin_run();
        Self { inner: prepared, wait: self.wait.clone(), _active: Some(guard) }
    }

    fn run_cancellable(
        &mut self,
        spec: &CommandSpec,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.inner.run_cancellable(spec, cancelled)
    }

    fn run_cancellable_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.inner.run_cancellable_with_timeout(spec, timeout, cancelled)
    }

    fn run_cancellable_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.inner.run_cancellable_with_budget(spec, timeout, budget_ms, cancelled)
    }

    fn run_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.inner.run_with_stop_handle(spec, timeout, budget_ms, cancelled)
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.inner.run_with_env_policy(spec, env_policy, timeout, budget_ms, cancelled)
    }
}

/// Pair a [`ThreadedProcessSpawner`] with a sleep callback that waits on a
/// [`Condvar`] until no worker run is in progress before sleeping for handover.
pub(crate) fn tracked_threaded_spawner<R>(
    runner: R,
) -> (ThreadedProcessSpawner<TrackedProcessRunner<R>>, impl FnMut(Duration))
where
    R: ProcessRunner + Clone + Send + 'static,
{
    let wait = WorkerWait::default();
    let sleep_wait = wait.clone();
    let spawner = ThreadedProcessSpawner::new(TrackedProcessRunner::new(runner, wait));
    (spawner, move |duration| sleep_wait.sleep(duration))
}
