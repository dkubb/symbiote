//! Scripted test double ([`FakeProcessRunner`]) and shared mutex wrapper ([`SharedProcessRunner`]).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
#[cfg(test)]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

#[cfg(test)]
use symbiote_runtime::{ClockPort, MonotonicInstant};

use crate::env_policy::ChildEnvPolicy;

use super::containment::{ProcessError, ProcessFailure, ProcessOutput};
use super::ports::ProcessRunner;
use super::types::{CliTimeoutSecs, CommandSpec, ProcessExit};
use super::{
    adopt_failure_stop_handle, dispatch_runner_with_optional_env_policy, shortest_cli_limit,
};

/// Deterministic scripted [`ProcessRunner`] for unit, property, and scenario tests.
///
/// Records every received [`CommandSpec`] in call order and dequeues scripted
/// outcomes with zero real child processes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FakeProcessRunner {
    responses: VecDeque<Result<ProcessOutput, ProcessError>>,
    recorded: Vec<CommandSpec>,
    recorded_env_policies: Vec<ChildEnvPolicy>,
}

impl FakeProcessRunner {
    /// Construct an empty [`FakeProcessRunner`] with zero queued responses.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { responses: VecDeque::new(), recorded: Vec::new(), recorded_env_policies: Vec::new() }
    }

    /// Construct a [`FakeProcessRunner`] preloaded with `responses`.
    #[must_use]
    pub fn with_responses<I>(responses: I) -> Self
    where
        I: IntoIterator<Item = Result<ProcessOutput, ProcessError>>,
    {
        Self {
            responses: responses.into_iter().collect(),
            recorded: Vec::new(),
            recorded_env_policies: Vec::new(),
        }
    }

    /// Enqueue a successful zero-exit [`ProcessOutput`] with `stdout` and empty `stderr`.
    pub fn push_stdout(&mut self, stdout: impl Into<String>) {
        self.push_output(ProcessOutput::new(ProcessExit::SUCCESS, stdout, String::new()));
    }

    /// Enqueue an explicit [`ProcessOutput`] (including non-zero exit codes or signals).
    pub fn push_output(&mut self, output: ProcessOutput) {
        self.responses.push_back(Ok(output));
    }

    /// Enqueue a [`ProcessError`] returned on the corresponding [`ProcessRunner::run`] call.
    pub fn push_error(&mut self, error: ProcessError) {
        self.responses.push_back(Err(error));
    }

    /// Return all recorded [`CommandSpec`] invocations in exact call order.
    #[inline]
    #[must_use]
    pub fn recorded(&self) -> &[CommandSpec] {
        &self.recorded
    }

    /// Return all [`ChildEnvPolicy`] values recorded via
    /// [`ProcessRunner::run_with_env_policy`] in exact call order.
    #[inline]
    #[must_use]
    pub fn recorded_env_policies(&self) -> &[ChildEnvPolicy] {
        &self.recorded_env_policies
    }

    /// Return the number of scripted responses remaining in the queue.
    #[inline]
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.responses.len()
    }
}

impl ProcessRunner for FakeProcessRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.recorded.push(spec.clone());
        self.responses.pop_front().unwrap_or(Err(ProcessError::NoScriptedResponse))
    }

    fn prepare_threaded(&mut self, spec: &CommandSpec) -> Self {
        self.recorded.push(spec.clone());
        let next = self.responses.pop_front().unwrap_or(Err(ProcessError::NoScriptedResponse));
        Self::with_responses([next])
    }

    fn prepare_threaded_with(&mut self, spec: &CommandSpec, _fallback: Self) -> Self {
        self.prepare_threaded(spec)
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.recorded_env_policies.push(env_policy.clone());
        self.run_with_stop_handle(spec, timeout, budget_ms, cancelled)
    }
}

enum SharedBudgetAnchor {
    Instant(std::time::Instant),
    #[cfg(test)]
    Manual {
        clock: Arc<symbiote_runtime::ManualClock>,
        started_at: MonotonicInstant,
    },
}

impl SharedBudgetAnchor {
    fn remaining_ms(&self, budget_ms: u64) -> u64 {
        let elapsed_ms = match self {
            Self::Instant(started_at) => {
                u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
            }
            #[cfg(test)]
            Self::Manual { clock, started_at } => {
                clock.now().saturating_duration_since(*started_at)
            }
        };
        budget_ms.saturating_sub(elapsed_ms)
    }
}

/// Cloneable, mutex-serialized [`ProcessRunner`] wrapper that stores the
/// configured timeout ceiling outside the execution mutex as an immutable
/// invariant so deadline queries remain lock-free and cannot drift under
/// contention.
#[derive(Debug)]
pub struct SharedProcessRunner<R> {
    inner: Arc<Mutex<R>>,
    max_timeout: Option<CliTimeoutSecs>,
    #[cfg(test)]
    test_clock: Option<Arc<symbiote_runtime::ManualClock>>,
    #[cfg(test)]
    after_pre_lock_tx: Arc<Mutex<Option<mpsc::SyncSender<()>>>>,
}

impl<R: ProcessRunner> SharedProcessRunner<R> {
    /// Wrap `runner` in shared mutex ownership while recording its configured
    /// timeout ceiling immutably outside the execution mutex.
    #[must_use]
    pub fn new(runner: R) -> Self {
        let max_timeout = runner.max_timeout();
        Self {
            inner: Arc::new(Mutex::new(runner)),
            max_timeout,
            #[cfg(test)]
            test_clock: None,
            #[cfg(test)]
            after_pre_lock_tx: Arc::new(Mutex::new(None)),
        }
    }
}

impl<R> SharedProcessRunner<R> {
    /// Inspect the inner runner under its execution mutex without exposing
    /// mutable access that could alter the wrapper's immutable timeout ceiling.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError::IoFailed`] if a previous lock holder panicked.
    pub fn inspect<Out>(&self, f: impl FnOnce(&R) -> Out) -> Result<Out, ProcessError> {
        let guard = self.inner.lock().map_err(|_| {
            ProcessError::IoFailed("shared process runner lock poisoned".to_owned())
        })?;
        Ok(f(&guard))
    }

    #[cfg(test)]
    fn start_anchor(&self) -> SharedBudgetAnchor {
        if let Some(clock) = self.test_clock.as_ref() {
            return SharedBudgetAnchor::Manual {
                clock: Arc::clone(clock),
                started_at: clock.now(),
            };
        }
        SharedBudgetAnchor::Instant(std::time::Instant::now())
    }

    #[cfg(not(test))]
    fn start_anchor(&self) -> SharedBudgetAnchor {
        let _ = &self.inner;
        SharedBudgetAnchor::Instant(std::time::Instant::now())
    }

    #[cfg(test)]
    pub(super) fn with_test_clock(mut self, clock: Arc<symbiote_runtime::ManualClock>) -> Self {
        self.test_clock = Some(clock);
        self
    }

    #[cfg(test)]
    pub(super) fn set_after_pre_lock_signal(&self, tx: mpsc::SyncSender<()>) {
        *self.after_pre_lock_tx.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(tx);
    }

    #[cfg(test)]
    fn notify_after_pre_lock(&self) {
        if let Some(tx) =
            self.after_pre_lock_tx.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
        {
            let _ = tx.send(());
        }
    }
}

impl<R: ProcessRunner> SharedProcessRunner<R> {
    fn run_locked_stop_handle(
        &self,
        spec: &CommandSpec,
        env_policy: Option<&ChildEnvPolicy>,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        if cancelled.is_some_and(|flag| flag.load(AtomicOrdering::Acquire)) {
            return Ok(None);
        }
        let anchor = self.start_anchor();
        #[cfg(test)]
        self.notify_after_pre_lock();
        let mut guard = self.inner.lock().map_err(|_| {
            ProcessFailure::from_error(ProcessError::IoFailed(
                "shared process runner lock poisoned".to_owned(),
            ))
        })?;
        if cancelled.is_some_and(|flag| flag.load(AtomicOrdering::Acquire)) {
            return Ok(None);
        }
        match shortest_cli_limit(timeout, self.max_timeout, budget_ms) {
            Some((limit, limit_ms)) => {
                let remaining_ms = anchor.remaining_ms(limit_ms);
                if remaining_ms == 0 {
                    return Err(ProcessFailure::from_error(ProcessError::TimedOut {
                        timeout: limit,
                    }));
                }
                dispatch_runner_with_optional_env_policy(
                    &mut *guard,
                    spec,
                    env_policy,
                    Some(limit),
                    Some(remaining_ms),
                    cancelled,
                )
            }
            None => dispatch_runner_with_optional_env_policy(
                &mut *guard,
                spec,
                env_policy,
                None,
                None,
                cancelled,
            ),
        }
    }

    fn run_locked_output(
        &self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<ProcessOutput, ProcessError> {
        let anchor = self.start_anchor();
        #[cfg(test)]
        self.notify_after_pre_lock();
        let mut guard = self.inner.lock().map_err(|_| {
            ProcessError::IoFailed("shared process runner lock poisoned".to_owned())
        })?;
        match shortest_cli_limit(timeout, self.max_timeout, budget_ms) {
            Some((limit, limit_ms)) => {
                let remaining_ms = anchor.remaining_ms(limit_ms);
                if remaining_ms == 0 {
                    return Err(ProcessError::TimedOut { timeout: limit });
                }
                guard.run_with_budget(spec, limit, remaining_ms)
            }
            None => guard.run(spec),
        }
    }
}

impl<R> Clone for SharedProcessRunner<R> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            max_timeout: self.max_timeout,
            #[cfg(test)]
            test_clock: self.test_clock.as_ref().map(Arc::clone),
            #[cfg(test)]
            after_pre_lock_tx: Arc::clone(&self.after_pre_lock_tx),
        }
    }
}

impl<R: ProcessRunner> ProcessRunner for SharedProcessRunner<R> {
    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        self.max_timeout
    }

    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.run_locked_output(spec, None, None)
    }

    fn run_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<ProcessOutput, ProcessError> {
        self.run_locked_output(spec, Some(timeout), None)
    }

    fn run_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<ProcessOutput, ProcessError> {
        self.run_locked_output(spec, Some(timeout), Some(budget_ms))
    }

    fn run_cancellable(
        &mut self,
        spec: &CommandSpec,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.run_with_stop_handle(spec, None, None, Some(cancelled))
            .map_err(adopt_failure_stop_handle)
    }

    fn run_cancellable_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.run_with_stop_handle(spec, Some(timeout), None, Some(cancelled))
            .map_err(adopt_failure_stop_handle)
    }

    fn run_cancellable_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.run_with_stop_handle(spec, Some(timeout), Some(budget_ms), Some(cancelled))
            .map_err(adopt_failure_stop_handle)
    }

    fn run_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.run_locked_stop_handle(spec, None, timeout, budget_ms, cancelled)
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.run_locked_stop_handle(spec, Some(env_policy), timeout, budget_ms, cancelled)
    }
}
