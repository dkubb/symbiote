//! Injectable process runner, spawner, and process-control port traits.

use core::fmt;
use std::io;
#[cfg(any(target_os = "linux", all(unix, test)))]
use std::process::Child;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

#[cfg(any(target_os = "linux", all(unix, test)))]
use crate::cgroup::{CgroupV2Error, CgroupV2Fs, CgroupV2Leaf};
use crate::env_policy::ChildEnvPolicy;

use super::containment::{
    ConfirmedTermination, ContainmentTier, ProcessError, ProcessFailure, ProcessOutput,
    SessionEscapeStatus,
};
use super::process_group::{GroupKillOutcome, GroupProbeStatus, LeaderPollStatus};
use super::streams::{ChildOutputStream, ChildStdinStream};
use super::types::{CliTimeoutSecs, CommandSpec, CommandStdin, ProcessExit};

#[cfg(doc)]
use super::{
    FakeProcessRunner, OsManagedChild, OsProcessControl, SharedProcessRunner, StdProcessRunner,
    ThreadedProcessHandle, ThreadedProcessSpawner,
};
#[cfg(verus_keep_ghost)]
use vstd::prelude::int;

verin::verus! {
    /// Specification number of seconds that `ceiling` allows, at most `3_600`.
    pub(crate) open spec fn spec_ceiling_secs(ceiling: Option<CliTimeoutSecs>) -> int {
        match ceiling {
            Some(cap) => cap@ as int,
            None => 3_600,
        }
    }

    /// Return `budget_ms` as whole seconds, rounded up and clamped to `1..=ceiling`.
    ///
    /// `StdProcessRunner` uses the earlier of this timeout and the exact budget as its
    /// deadline, so rounding down would stop the child before the budget is spent.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::manual_div_ceil,
        reason = "Verus proves budget_ms < max_ms <= 3_600_000 so (budget_ms + 999) / 1_000 <= 3_600 fits losslessly in u16; manual expression is used so Verus can reason over integer division"
    )]
    pub(crate) fn timeout_secs_for_budget_ms(
        budget_ms: u64,
        ceiling: Option<CliTimeoutSecs>,
    ) -> (out: CliTimeoutSecs)
        ensures
            1 <= out@ && out@ <= spec_ceiling_secs(ceiling),
            budget_ms >= spec_ceiling_secs(ceiling) * 1_000
                ==> out@ == spec_ceiling_secs(ceiling),
            budget_ms <= spec_ceiling_secs(ceiling) * 1_000 ==> out@ * 1_000 >= budget_ms,
            out@ > 1 ==> (out@ - 1) * 1_000 < budget_ms,
    {
        let max_cap = match ceiling {
            Some(cap) => cap,
            None => CliTimeoutSecs::const_new::<3_600>(),
        };
        let max_ms = max_cap.as_millis();
        if budget_ms >= max_ms {
            return max_cap;
        }
        let ceil_secs = ((budget_ms + 999) / 1_000) as u16;
        CliTimeoutSecs::saturating_from_u16(ceil_secs)
    }
}

/// Injectable seam for executing local CLI commands synchronously.
pub trait ProcessRunner {
    /// Execute `spec` synchronously and return its captured [`ProcessOutput`].
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning, stream I/O, or timeout enforcement fails.
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError>;

    /// Return the runner's upper timeout ceiling, if it clamps per-invocation
    /// timeouts.
    ///
    /// [`StdProcessRunner`] returns `Some(self.timeout())` so callers computing
    /// durable submission deadlines match the runner's actual upper bound.
    #[must_use]
    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        None
    }

    /// Execute `spec` synchronously enforcing a per-invocation wall-clock `timeout`.
    ///
    /// Defaults to delegating to [`ProcessRunner::run`] for scripted runners.
    /// [`StdProcessRunner`] overrides this to enforce `min(self.timeout(), timeout)`
    /// via its injected [`symbiote_runtime::ClockPort`].
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning, stream I/O, or timeout enforcement fails.
    fn run_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<ProcessOutput, ProcessError> {
        let _ = timeout;
        self.run(spec)
    }

    /// Execute `spec` synchronously enforcing `timeout` tightened to `budget_ms`
    /// milliseconds when `budget_ms` is shorter than `timeout.as_millis()`.
    ///
    /// Defaults to delegating to [`ProcessRunner::run_with_timeout`].
    /// [`StdProcessRunner`] overrides this to enforce exact sub-second
    /// remaining budgets propagated from durable submission deadlines.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning, stream I/O, or timeout enforcement fails.
    fn run_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<ProcessOutput, ProcessError> {
        let _ = budget_ms;
        self.run_with_timeout(spec, timeout)
    }

    /// Prepare a worker-thread [`ProcessRunner`] instance for one concurrent
    /// dispatch of `spec`.
    ///
    /// Defaults to cloning `self` and delegating to
    /// [`ProcessRunner::prepare_threaded_with`] so stateless or
    /// interior-synchronized runners (such as barrier-coordinated parallel
    /// runners) execute concurrently without holding a shared lock across
    /// blocking I/O. Value-stateful scripted runners such as
    /// [`FakeProcessRunner`] override both methods to record `spec` and dequeue
    /// the next scripted outcome on `self` before returning a single-use worker
    /// runner.
    #[must_use]
    fn prepare_threaded(&mut self, spec: &CommandSpec) -> Self
    where
        Self: Clone,
    {
        let fallback = self.clone();
        self.prepare_threaded_with(spec, fallback)
    }

    /// Prepare a worker-thread [`ProcessRunner`] instance for one concurrent
    /// dispatch of `spec`, given a pre-cloned `fallback` runner.
    ///
    /// Wrappers whose `Self: Clone` bound does not directly expose `R: Clone`
    /// (such as `CurlHttpTransport<R>`) delegate here after cloning themselves
    /// so stateful runners still advance their scripted queue while non-`Clone`
    /// synchronous runners remain supported.
    #[must_use]
    fn prepare_threaded_with(&mut self, spec: &CommandSpec, fallback: Self) -> Self
    where
        Self: Sized,
    {
        let _ = spec;
        fallback
    }

    /// Execute `spec` synchronously unless `cancelled` is already set.
    ///
    /// Defaults to checking `cancelled` before delegating to
    /// [`ProcessRunner::run`]. Lock-serialized wrappers such as
    /// [`SharedProcessRunner`] override this method to re-check `cancelled` after
    /// acquiring the lock so cancelled work queued behind a busy runner never
    /// starts once the lock is released.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning or stream I/O fails.
    fn run_cancellable(
        &mut self,
        spec: &CommandSpec,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        if cancelled.load(AtomicOrdering::Acquire) {
            return Ok(None);
        }
        self.run(spec).map(Some)
    }

    /// Execute `spec` synchronously with a per-invocation wall-clock `timeout`
    /// unless `cancelled` is already set.
    ///
    /// Defaults to delegating to [`ProcessRunner::run_cancellable`] so custom
    /// runners that override `run_cancellable` preserve their cancellation
    /// checks across timed dispatches. Runners enforcing per-call timeouts
    /// (such as [`StdProcessRunner`]) override both `run_with_timeout` and
    /// `run_cancellable_with_timeout`.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning, stream I/O, or timeout enforcement fails.
    fn run_cancellable_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        let _ = timeout;
        self.run_cancellable(spec, cancelled)
    }

    /// Execute `spec` synchronously with `timeout` tightened to `budget_ms`
    /// milliseconds unless `cancelled` is already set.
    ///
    /// Defaults to delegating to [`ProcessRunner::run_cancellable_with_timeout`].
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning, stream I/O, or timeout enforcement fails.
    fn run_cancellable_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        let _ = budget_ms;
        self.run_cancellable_with_timeout(spec, timeout, cancelled)
    }

    /// Execute `spec` synchronously with optional `timeout`, exact millisecond
    /// `budget_ms`, and cooperative `cancelled` flag, returning any still-live
    /// child handle atomically alongside [`ProcessError`] across any lock boundary.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessFailure`] carrying the [`ProcessError`] and any
    /// retained [`BoxedSpawnedProcess`] handle when termination could not be
    /// confirmed synchronously.
    fn run_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        if cancelled.is_some_and(|flag| flag.load(AtomicOrdering::Acquire)) {
            return Ok(None);
        }
        if budget_ms == Some(0) {
            let limit = timeout.or_else(|| self.max_timeout()).unwrap_or(CliTimeoutSecs::DEFAULT);
            return Err(ProcessFailure::from_error(ProcessError::TimedOut { timeout: limit }));
        }
        let result = match (cancelled, timeout, budget_ms) {
            (Some(flag), Some(limit), Some(ms)) => {
                self.run_cancellable_with_budget(spec, limit, ms, flag)
            }
            (Some(flag), None, Some(ms)) => {
                let limit = timeout_secs_for_budget_ms(ms, self.max_timeout());
                self.run_cancellable_with_budget(spec, limit, ms, flag)
            }
            (Some(flag), Some(limit), None) => self.run_cancellable_with_timeout(spec, limit, flag),
            (Some(flag), None, None) => self.run_cancellable(spec, flag),
            (None, Some(limit), Some(ms)) => self.run_with_budget(spec, limit, ms).map(Some),
            (None, None, Some(ms)) => {
                let limit = timeout_secs_for_budget_ms(ms, self.max_timeout());
                self.run_with_budget(spec, limit, ms).map(Some)
            }
            (None, Some(limit), None) => self.run_with_timeout(spec, limit).map(Some),
            (None, None, None) => self.run(spec).map(Some),
        };
        result.map_err(ProcessFailure::from_error)
    }

    /// Execute `spec` synchronously under an explicit scoped [`ChildEnvPolicy`],
    /// optional `timeout`, exact millisecond `budget_ms`, and cooperative
    /// `cancelled` flag.
    ///
    /// Defaults to ignoring `env_policy` and delegating to
    /// [`ProcessRunner::run_with_stop_handle`] for custom scripted runners.
    /// [`StdProcessRunner`], [`SharedProcessRunner`], and [`FakeProcessRunner`]
    /// override this to enforce or record the scoped `env_policy`.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessFailure`] carrying the [`ProcessError`] and any
    /// retained [`BoxedSpawnedProcess`] handle when termination could not be
    /// confirmed synchronously.
    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        let _ = env_policy;
        self.run_with_stop_handle(spec, timeout, budget_ms, cancelled)
    }
}

/// Non-destructive termination confirmation status reported by [`SpawnedProcess::poll_stop_status`].
///
/// External callers cannot mint a [`ConfirmedTermination`] witness from an
/// arbitrary [`ProcessOutput`]:
///
/// ```compile_fail
/// use symbiote_adapter_cli::{ProcessExit, ProcessOutput, ProcessStopStatus};
///
/// let _forged = ProcessStopStatus::confirmed_with_output(
///     ProcessOutput::new(ProcessExit::SUCCESS, "", ""),
/// );
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessStopStatus {
    /// Execution is confirmed terminated and reaped with captured output and
    /// its sealed [`ConfirmedTermination`] witness.
    ConfirmedWithOutput {
        /// Captured child process output.
        output: ProcessOutput,
        /// Sealed proof witness confirming termination completed.
        termination: ConfirmedTermination,
    },
    /// Execution is confirmed terminated and reaped without usable output
    /// (for example, already terminated by timeout or cancellation), carrying
    /// its sealed [`ConfirmedTermination`] witness.
    ConfirmedStopped(ConfirmedTermination),
    /// Execution is still running.
    StillRunning,
    /// Termination state could not be confirmed; callers must retain capacity conservatively.
    Inconclusive,
}

impl ProcessStopStatus {
    /// Construct [`Self::ConfirmedWithOutput`] carrying a witness minted from a
    /// completed [`ProcessOutput`] and its verified [`ContainmentTier`].
    ///
    /// Test-only and crate-sealed so production and external callers cannot
    /// fabricate or extract a [`ConfirmedTermination`] witness from an
    /// arbitrary [`ProcessOutput`].
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn confirmed_with_output(output: ProcessOutput) -> Self {
        let tier = output.containment_tier();
        Self::ConfirmedWithOutput {
            output,
            termination: ConfirmedTermination::from_output_reaped(tier),
        }
    }

    /// Return `true` when termination has been confirmed with a sealed
    /// [`ConfirmedTermination`] witness.
    #[inline]
    #[must_use]
    pub const fn is_confirmed(&self) -> bool {
        matches!(self, Self::ConfirmedWithOutput { .. } | Self::ConfirmedStopped(_))
    }

    /// Return the sealed [`ConfirmedTermination`] witness when termination is
    /// confirmed, or `None` while still running or inconclusive.
    #[inline]
    #[must_use]
    pub const fn termination(&self) -> Option<ConfirmedTermination> {
        match self {
            Self::ConfirmedWithOutput { termination, .. } | Self::ConfirmedStopped(termination) => {
                Some(*termination)
            }
            Self::StillRunning | Self::Inconclusive => None,
        }
    }

    /// Consume this status and return its captured [`ProcessOutput`], if any.
    #[inline]
    #[must_use]
    pub fn into_output(self) -> Option<ProcessOutput> {
        match self {
            Self::ConfirmedWithOutput { output, .. } => Some(output),
            Self::ConfirmedStopped(_) | Self::StillRunning | Self::Inconclusive => None,
        }
    }
}

/// Injectable handle to a running child process supporting non-blocking
/// completion polling and real termination on cooperative cancellation.
pub trait SpawnedProcess: Send {
    /// Poll whether the child process has terminated without blocking.
    ///
    /// Returns `Ok(None)` while the process is still executing, or
    /// `Ok(Some(output))` once it has exited and its captured streams are ready.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if polling the exit status or draining streams fails.
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError>;

    /// Terminate the executing child process (idempotent once terminated).
    ///
    /// `Ok` means that nothing of the process is left running, not only that it was asked to
    /// stop. From then on [`Self::poll_stop_status`] must confirm the stop: if the two disagree
    /// for a handle that came with a failed run, the status decides and the `Job` stays held.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if terminating the child fails unexpectedly.
    fn kill(&mut self) -> Result<(), ProcessError>;

    /// Non-destructively probe whether this handle's underlying execution has
    /// confirmed termination, without issuing additional kill signals.
    ///
    /// Defaults fail-closed to [`ProcessStopStatus::Inconclusive`] so handles
    /// never fabricate a [`ProcessStopStatus::ConfirmedStopped`],
    /// [`ProcessStopStatus::ConfirmedWithOutput`], or
    /// [`ContainmentTier::FullContainment`] outcome (or destructively invoke
    /// [`Self::try_wait`]) without an explicit confirmation implementation.
    ///
    /// So an implementation that keeps the default can never confirm a stop, also not after a
    /// kill that succeeded, and a `Job` that waits for that status stays held.
    #[must_use]
    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        ProcessStopStatus::Inconclusive
    }

    /// Non-destructively probe termination confirmation after all kill retries
    /// have been exhausted.
    ///
    /// Defaults to [`Self::poll_stop_status`]. Handles backed by an exited
    /// process-group leader under restricted `/proc` visibility may reap the
    /// already-exited leader once kill retries are exhausted and transition to
    /// group-absence probing (`ESRCH`) so an exited process tree is not
    /// permanently stranded while still holding capacity if any descendant
    /// remains alive.
    #[must_use]
    fn poll_stop_status_after_kill_exhaustion(&mut self) -> ProcessStopStatus {
        self.poll_stop_status()
    }

    /// Transfer ownership of an auxiliary execution resource (such as a
    /// temporary schema file guard) to the background execution lifetime when
    /// cancellation does not wait synchronously for execution to stop.
    ///
    /// Handles that terminate execution synchronously on [`SpawnedProcess::kill`]
    /// return `Some(resource)` so the caller retains it until exit or reap.
    /// Background-thread handles such as [`ThreadedProcessHandle`] share
    /// `resource` with the worker thread and return `None`, so it stays alive
    /// until the thread has ended, and then until the stop of its run is confirmed
    /// or the handle is dropped. A handle takes one resource, and returns a second
    /// one.
    fn retain_resource(
        &mut self,
        resource: Box<dyn core::any::Any + Send>,
    ) -> Option<Box<dyn core::any::Any + Send>> {
        Some(resource)
    }

    /// Return `true` if abandoning this handle after unconfirmed termination
    /// should hand it to a background [`symbiote_runtime::SystemClock`]
    /// orphan-reaper thread.
    ///
    /// Real OS child handles return `true`; deterministic in-memory simulator
    /// handles return `false` so simulated unconfirmed failures never spawn
    /// real-clock background threads.
    #[must_use]
    fn adopt_orphan_on_drop(&self) -> bool {
        true
    }

    /// Return the cumulative number of `stdout` and `stderr` bytes observed from
    /// this child process so far for liveness tracking and live telemetry.
    ///
    /// Defaults to `0` for handles that do not expose live stream byte counts.
    #[must_use]
    fn observed_output_bytes(&self) -> u64 {
        0
    }

    /// Return `true` when the direct child leader has already exited and polling
    /// is only waiting for post-exit output draining or killed process-group
    /// termination confirmation.
    ///
    /// Defaults fail-closed to `false` so handles that do not track leader exit
    /// remain subject to liveness inactivity timeouts. When `true`, workers skip
    /// liveness inactivity checks (because an exited leader writes nothing more)
    /// while still enforcing the absolute wall-clock deadline.
    #[must_use]
    fn is_awaiting_post_exit_confirmation(&self) -> bool {
        false
    }
}

/// Owned dynamic [`SpawnedProcess`] wrapper with a concrete nominal type for
/// RTI source indexing and heterogeneous unconfirmed-stop retention.
pub struct BoxedSpawnedProcess(Box<dyn SpawnedProcess>);

impl BoxedSpawnedProcess {
    /// Wrap a boxed [`SpawnedProcess`] trait object in a concrete handle type.
    #[inline]
    #[must_use]
    pub fn new(inner: Box<dyn SpawnedProcess>) -> Self {
        Self(inner)
    }
}

impl fmt::Debug for BoxedSpawnedProcess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("BoxedSpawnedProcess").finish_non_exhaustive()
    }
}

impl SpawnedProcess for BoxedSpawnedProcess {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        self.0.try_wait()
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        self.0.kill()
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        self.0.poll_stop_status()
    }

    fn poll_stop_status_after_kill_exhaustion(&mut self) -> ProcessStopStatus {
        self.0.poll_stop_status_after_kill_exhaustion()
    }

    fn retain_resource(
        &mut self,
        resource: Box<dyn core::any::Any + Send>,
    ) -> Option<Box<dyn core::any::Any + Send>> {
        self.0.retain_resource(resource)
    }

    fn adopt_orphan_on_drop(&self) -> bool {
        self.0.adopt_orphan_on_drop()
    }

    fn observed_output_bytes(&self) -> u64 {
        self.0.observed_output_bytes()
    }

    fn is_awaiting_post_exit_confirmation(&self) -> bool {
        self.0.is_awaiting_post_exit_confirmation()
    }
}

/// Injectable non-blocking seam for spawning concurrent local CLI processes.
pub trait ProcessSpawner {
    /// Concrete [`SpawnedProcess`] handle returned for each spawned command.
    type Handle: SpawnedProcess;

    /// Return the spawner's upper timeout ceiling, if it clamps per-invocation
    /// timeouts.
    ///
    /// [`StdProcessRunner`] and [`ThreadedProcessSpawner`] override this so
    /// callers computing durable deadlines match the spawner's actual ceiling.
    #[must_use]
    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        None
    }

    /// Spawn `spec` without blocking on process completion.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning the executable or setting up pipes fails.
    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError>;

    /// Spawn `spec` without blocking while enforcing a per-invocation wall-clock `timeout`.
    ///
    /// Defaults to delegating to [`ProcessSpawner::spawn`] for scripted spawners.
    /// [`StdProcessRunner`] and [`ThreadedProcessSpawner`] override this so the
    /// spawned handle enforces `timeout`.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning the executable or setting up pipes fails.
    fn spawn_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<Self::Handle, ProcessError> {
        let _ = timeout;
        self.spawn(spec)
    }

    /// Spawn `spec` without blocking while enforcing `timeout` tightened to
    /// `budget_ms` milliseconds when `budget_ms` is shorter than
    /// `timeout.as_millis()`.
    ///
    /// Defaults to delegating to [`ProcessSpawner::spawn_with_timeout`].
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning the executable, setting up pipes,
    /// or budget validation fails.
    fn spawn_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<Self::Handle, ProcessError> {
        let _ = budget_ms;
        self.spawn_with_timeout(spec, timeout)
    }

    /// Spawn `spec` without blocking using optional `timeout` and exact
    /// millisecond `budget_ms`, returning any still-live child handle
    /// atomically alongside [`ProcessError`] if initialization cleanup fails.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessFailure`] carrying the [`ProcessError`] and any
    /// retained [`BoxedSpawnedProcess`] handle when initialization cleanup
    /// leaves an unconfirmed child running.
    fn spawn_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        if budget_ms == Some(0) {
            let limit = timeout.or_else(|| self.max_timeout()).unwrap_or(CliTimeoutSecs::DEFAULT);
            return Err(ProcessFailure::from_error(ProcessError::TimedOut { timeout: limit }));
        }
        let result = match (timeout, budget_ms) {
            (Some(limit), Some(ms)) => self.spawn_with_budget(spec, limit, ms),
            (None, Some(ms)) => {
                let limit = timeout_secs_for_budget_ms(ms, self.max_timeout());
                self.spawn_with_budget(spec, limit, ms)
            }
            (Some(limit), None) => self.spawn_with_timeout(spec, limit),
            (None, None) => self.spawn(spec),
        };
        result.map_err(ProcessFailure::from_error)
    }

    /// Spawn `spec` without blocking under an explicit scoped [`ChildEnvPolicy`],
    /// optional `timeout`, and exact millisecond `budget_ms`.
    ///
    /// Defaults to ignoring `env_policy` and delegating to
    /// [`ProcessSpawner::spawn_with_stop_handle`] for custom scripted spawners.
    /// [`StdProcessRunner`] and [`ThreadedProcessSpawner`] override this so the
    /// spawned child inherits only variables permitted by `env_policy`.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessFailure`] carrying the [`ProcessError`] and any
    /// retained [`BoxedSpawnedProcess`] handle when initialization cleanup
    /// leaves an unconfirmed child running.
    fn spawn_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        let _ = env_policy;
        self.spawn_with_stop_handle(spec, timeout, budget_ms)
    }
}

pub(super) fn is_allowed_child_env_key(key: &std::ffi::OsStr, policy: &ChildEnvPolicy) -> bool {
    let Some(name) = key.to_str() else {
        return false;
    };
    policy.allows_raw_name(name)
}

pub(super) fn build_std_command(spec: &CommandSpec, policy: &ChildEnvPolicy) -> Command {
    build_std_command_with_env(spec, policy, std::env::vars_os())
}

pub(super) fn build_std_command_with_env<I>(
    spec: &CommandSpec,
    policy: &ChildEnvPolicy,
    parent_env: I,
) -> Command
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    #[expect(
        clippy::disallowed_methods,
        reason = "StdProcessRunner is the designated OS Command::new composition root"
    )]
    let command = Command::new(spec.program.as_str());
    configure_std_command(command, spec, policy, parent_env)
}

fn configure_std_command<I>(
    mut command: Command,
    spec: &CommandSpec,
    policy: &ChildEnvPolicy,
    parent_env: I,
) -> Command
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    let _ = command
        .env_clear()
        .args(spec.args.as_slice())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in parent_env {
        if is_allowed_child_env_key(&key, policy) {
            let _ = command.env(key, value);
        }
    }
    if let Some((key, value)) = policy.build_cache().injected_env_var() {
        let _ = command.env(key, value);
    }
    if let Some(dir) = &spec.working_dir {
        let _ = command.current_dir(dir.as_str());
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let _ = command.process_group(0);
    }
    command
}

/// `/bin/sh` program that enters the cgroup named by `$1`, then becomes the
/// provider named by the remaining arguments.
///
/// The shell forks nothing: `echo`, `read`, `[`, `unset`, and `exec` are
/// builtins. It reads its own PID back from the leaf, so a shell whose `echo`
/// hides a write error cannot go on. If it cannot enter the leaf it exits with
/// status 125 and the provider never runs. The `unset` drops variables the
/// shell adds. A `bash` acting as `/bin/sh` still passes on its own `SHLVL` and
/// `_`, which hold no secret.
#[cfg(any(target_os = "linux", all(unix, test)))]
const CGROUP_LAUNCH_SCRIPT: &str = r#"{ echo $$ > "$1" && read -r symbiote_member < "$1" && [ "$symbiote_member" = $$ ]; } || {
echo 'symbiote: cannot enter the cgroup v2 leaf; provider not started' >&2
exit 125
}
shift
unset symbiote_member PWD OLDPWD SHLVL
exec "$@""#;

/// Spawn `spec` so that it enters `leaf` before its first instruction.
///
/// The spawned PID is the launcher's, and `exec` keeps it, so the returned
/// [`Child`] is the provider itself.
///
/// # Errors
///
/// Returns [`io::Error`] if the provider executable is missing, `policy`
/// forwards a variable that runs code in the launcher, the leaf was already
/// used, or the launcher cannot be spawned.
#[cfg(any(target_os = "linux", all(unix, test)))]
pub(super) fn spawn_in_cgroup_leaf<F: CgroupV2Fs>(
    spec: &CommandSpec,
    policy: &ChildEnvPolicy,
    leaf: CgroupV2Leaf<F>,
) -> io::Result<(Child, CgroupV2Leaf<F>)> {
    spawn_in_cgroup_leaf_with_env(spec, policy, leaf, std::env::vars_os().collect())
}

/// Like [`spawn_in_cgroup_leaf`], but forward variables of `parent_env`.
#[cfg(any(target_os = "linux", all(unix, test)))]
pub(super) fn spawn_in_cgroup_leaf_with_env<F: CgroupV2Fs>(
    spec: &CommandSpec,
    policy: &ChildEnvPolicy,
    mut leaf: CgroupV2Leaf<F>,
    parent_env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
) -> io::Result<(Child, CgroupV2Leaf<F>)> {
    #[expect(
        clippy::disallowed_methods,
        reason = "cgroup v2 pre-exec launcher is the designated OS Command::new composition root"
    )]
    let mut launcher = Command::new("/bin/sh");
    let _ = launcher
        .args(["-c", CGROUP_LAUNCH_SCRIPT, "symbiote-cgroup-launch"])
        .arg(leaf.procs_path())
        .arg(spec.program.as_str());
    let mut command = configure_std_command(launcher, spec, policy, parent_env);
    refuse_launcher_injection(&command)?;
    require_executable(spec, &command)?;
    leaf.enter_by_launcher().map_err(CgroupV2Error::into_io_error)?;
    Ok((command.spawn()?, leaf))
}

/// Refuse variables that could run foreign code inside the launcher before it
/// enters the leaf. `LD_*` steers the dynamic loader. `SHELLOPTS` can turn on
/// tracing in `bash`, which expands commands in `PS4`. The default policy
/// forwards neither.
#[cfg(any(target_os = "linux", all(unix, test)))]
pub(super) fn refuse_launcher_injection(command: &Command) -> io::Result<()> {
    let injected = command
        .get_envs()
        .filter_map(|(key, _)| key.to_str())
        .find(|key| key.starts_with("LD_") || *key == "SHELLOPTS");
    match injected {
        None => Ok(()),
        Some(key) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{key}` cannot be forwarded to a worker under cgroup v2 containment"),
        )),
    }
}

/// Fail with [`io::ErrorKind::NotFound`] when `command` would not find the
/// program of `spec`, so a missing provider stays a spawn failure instead of
/// becoming exit status 127 of the launcher.
#[cfg(any(target_os = "linux", all(unix, test)))]
fn require_executable(spec: &CommandSpec, command: &Command) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let program = std::path::Path::new(spec.program.as_str());
    let base = command.get_current_dir().unwrap_or_else(|| std::path::Path::new(""));
    let is_executable = |path: std::path::PathBuf| {
        path.metadata().is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    let found = if spec.program.as_str().contains('/') {
        is_executable(base.join(program))
    } else {
        // Without a PATH the system default applies; leave that lookup to `exec`.
        command.get_envs().find(|(key, _)| *key == "PATH").and_then(|(_, value)| value).is_none_or(
            |path| {
                std::env::split_paths(path).any(|dir| is_executable(base.join(dir).join(program)))
            },
        )
    };
    if found {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::NotFound, "no such executable file"))
    }
}

/// Injectable handle to one spawned child process under [`StdProcessRunner`].
///
/// Abstracts leader polling, reaping, process-group signaling, and group
/// membership probes so deterministic simulators can inject exact OS
/// process-control faults across clock and scheduler interleavings.
pub trait ManagedChildPort: Send {
    /// Non-destructively poll whether the direct child leader is still running,
    /// has exited as an unreaped zombie, or was already reaped.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if inspecting the leader process state fails.
    fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus>;

    /// Attempt a non-blocking reap of the direct child leader.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if reaping the child process fails.
    fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>>;

    /// Send a termination signal to the child's managed process group.
    ///
    /// Returning [`GroupKillOutcome::PermissionDenied`] triggers a
    /// [`Self::probe_group_has_only_zombies`] inspection so macOS/XNU
    /// zombie-only `EPERM` responses can be distinguished from living
    /// unkillable members.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if issuing the process-group kill fails.
    fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome>;

    /// Send a direct termination signal to the child leader itself.
    ///
    /// Invoked after [`GroupKillOutcome::Signaled`] and
    /// [`GroupKillOutcome::NoSuchProcessGroup`] so a child that left its
    /// original process group is still terminated.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if signaling the direct child fails.
    fn kill_direct_child(&mut self) -> io::Result<()>;

    /// Probe whether every remaining member of the child's process group is a
    /// zombie or already exiting (including the unreaped leader) after
    /// [`GroupKillOutcome::PermissionDenied`]. None of them can be signaled, so
    /// the kill has nothing left to do.
    ///
    /// Defaults to `Ok(false)` (fail-closed).
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if inspecting the process group fails.
    fn probe_group_has_only_zombies(&mut self) -> io::Result<bool> {
        Ok(false)
    }

    /// Probe whether live members remain in the child's managed process group.
    ///
    /// Defaults fail-closed to [`io::ErrorKind::Unsupported`] so handles never
    /// claim an empty process group without an explicit group-probe
    /// implementation.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if probing the process group fails or is
    /// inconclusive.
    fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "process group stop probe not implemented"))
    }

    /// Probe whether the process group is completely absent after reaping the
    /// direct child leader under [`GroupProbeStatus::RestrictedVisibility`].
    ///
    /// Defaults fail-closed to [`io::ErrorKind::Unsupported`] so handles never
    /// claim post-reap group absence without an explicit probe implementation.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if the absence probe fails or is inconclusive.
    fn probe_reaped_group_absent(&mut self) -> io::Result<bool> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "post-reap process group absence probe not implemented",
        ))
    }

    /// Return `true` if dropping an active handle whose synchronous kill fails
    /// should hand the child to a background orphan-reaper thread.
    ///
    /// Real OS child handles return `true`; deterministic in-memory simulator
    /// handles override this to `false` so dropping unreapable simulated
    /// handles never spawns real-clock background threads.
    #[must_use]
    fn adopt_orphan_on_drop(&self) -> bool {
        true
    }

    /// Return the [`ContainmentTier`] enforced for this spawned child process.
    ///
    /// Defaults fail-closed to [`ContainmentTier::ProcessGroupOnly`].
    #[must_use]
    fn containment_tier(&self) -> ContainmentTier {
        ContainmentTier::ProcessGroupOnly
    }

    /// Return the observed [`SessionEscapeStatus`] for this child process.
    ///
    /// Defaults fail-closed to [`SessionEscapeStatus::Contained`] when
    /// [`Self::containment_tier`] is [`ContainmentTier::FullContainment`], and
    /// [`SessionEscapeStatus::UnverifiedProcessGroupOnly`] otherwise.
    #[must_use]
    fn session_escape_status(&self) -> SessionEscapeStatus {
        match self.containment_tier() {
            ContainmentTier::FullContainment => SessionEscapeStatus::Contained,
            ContainmentTier::ProcessGroupOnly => SessionEscapeStatus::UnverifiedProcessGroupOnly,
        }
    }

    /// Finalize containment teardown (such as removing an empty Linux delegated
    /// cgroup v2 leaf directory) after termination and leader reaping complete.
    ///
    /// Defaults to `Ok(())` for process-group-only child handles.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if containment teardown fails.
    fn finalize_containment(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Injectable process-control seam under [`StdProcessRunner`].
///
/// Abstracts child spawning and stream pump initialization while reusing
/// [`StdProcessRunner`]'s exact deadline, drain, group-kill, reap, and
/// init-cleanup state machines.
pub trait ProcessControlPort {
    /// Concrete [`ManagedChildPort`] handle returned by [`Self::spawn_child`].
    type Child: ManagedChildPort + Send + 'static;

    /// Return the [`ContainmentTier`] enforced for children spawned by this port.
    ///
    /// Defaults fail-closed to [`ContainmentTier::ProcessGroupOnly`].
    #[must_use]
    fn containment_tier(&self) -> ContainmentTier {
        ContainmentTier::ProcessGroupOnly
    }

    /// Spawn a child process for `spec` under scoped `env_policy`.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if spawning the executable fails.
    fn spawn_child(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
    ) -> io::Result<Self::Child>;

    /// Initialize standard-input delivery for `child` using `stdin`.
    ///
    /// When `stdin` is empty, implementations should close the child's standard
    /// input pipe immediately and return `Ok(None)`.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if initializing standard-input delivery fails;
    /// callers clean up `child` via the bounded init-abort path.
    fn start_stdin(
        &mut self,
        child: &mut Self::Child,
        stdin: &CommandStdin,
    ) -> io::Result<Option<ChildStdinStream>>;

    /// Initialize standard-output capture for `child`.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if initializing standard-output capture fails;
    /// callers clean up `child` via the bounded init-abort path.
    fn start_stdout(&mut self, child: &mut Self::Child) -> io::Result<Option<ChildOutputStream>>;

    /// Initialize standard-error capture for `child`.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if initializing standard-error capture fails;
    /// callers clean up `child` via the bounded init-abort path.
    fn start_stderr(&mut self, child: &mut Self::Child) -> io::Result<Option<ChildOutputStream>>;
}

#[cfg(test)]
#[path = "../../tests/unit/runner_ports.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/runner_ports.rs"]
mod proptests;
