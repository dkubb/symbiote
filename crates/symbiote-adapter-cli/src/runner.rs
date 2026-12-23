//! Injectable process runner seam for local CLI execution.
//!
//! Separates deterministic scripted testing ([`FakeProcessRunner`]) from real
//! child-process execution ([`StdProcessRunner`]) with zero `unsafe` code and
//! zero async runtime dependencies.

mod bounded_output;
mod containment;
mod lifecycle;
mod output_reader;
mod ports;
mod process_group;
mod run_end;
mod streams;
mod types;
mod wrappers;

use core::fmt;
use core::time::Duration;
use std::collections::VecDeque;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::mpsc;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread;

use symbiote_runtime::{ClockPort, MonotonicInstant, SystemClock};

use crate::cgroup::CgroupV2Root;
#[cfg(target_os = "linux")]
use crate::cgroup::{
    CgroupProcsState, CgroupV2Leaf, OsCgroupV2Fs, is_os_cgroup_v2_root_ready,
    prepare_os_cgroup_leaf,
};
use crate::env_policy::ChildEnvPolicy;

pub use self::containment::{
    ConfirmedTermination, ContainmentTier, ProcessError, ProcessFailure, ProcessOutput,
    SessionEscapeStatus, StdinDeliveryState, TerminationProofBasis,
};
pub use self::ports::{
    BoxedSpawnedProcess, ManagedChildPort, ProcessControlPort, ProcessRunner, ProcessSpawner,
    ProcessStopStatus, SpawnedProcess,
};
pub use self::process_group::{
    GroupKillOutcome, GroupProbeStatus, LeaderPollStatus, MAX_POSIX_PID, PosixPid, PosixPidError,
};
pub use self::streams::{ChildOutputSender, ChildOutputStream, ChildStdinStream};
pub use self::types::{
    CliTimeoutSecs, CommandArgs, CommandArgsError, CommandSpec, CommandStdin, CommandStdinError,
    DEFAULT_CLI_TIMEOUT_SECS, DEFAULT_LIVENESS_TIMEOUT_SECS, ExitCode, FailedProcessExit,
    LivenessPolicy, LivenessState, LivenessTimeoutSecs, MAX_CLI_TIMEOUT_SECS, MAX_COMMAND_ARGS,
    MAX_COMMAND_STDIN_BYTES, MAX_LIVENESS_TIMEOUT_SECS, MAX_PROCESS_OUTPUT_BYTES, NonZeroExitCode,
    ProcessExit, ProgramName, ProgramNameError, WorkingDir, ZeroExitCodeError,
};
pub use self::wrappers::{FakeProcessRunner, SharedProcessRunner};

use self::lifecycle::{
    ActiveChild, ManagedLifecycle, ManagedProcess, cleanup_managed_on_init_error,
    drive_managed_to_completion, drive_managed_to_completion_uncancellable,
};
#[cfg(test)]
use self::lifecycle::{
    BOUNDED_REAP_ATTEMPTS, ChildReapState, MAX_SYNC_CLEANUP_RETRIES, confirm_managed_abort,
    execute_group_kill, kill_and_reap,
};
#[cfg(test)]
use self::output_reader::read_bounded_stream_chunks;
use self::ports::build_std_command;
#[cfg(any(target_os = "linux", all(unix, test)))]
use self::ports::spawn_in_cgroup_leaf;
pub(crate) use self::ports::timeout_secs_for_budget_ms;
#[cfg(test)]
use self::ports::{build_std_command_with_env, is_allowed_child_env_key};
#[cfg(target_os = "macos")]
use self::process_group::process_group_has_only_zombies;
use self::process_group::status_to_process_exit;
#[cfg(all(test, unix))]
use self::process_group::{
    classify_kill_output, classify_kill_zero_output, resolve_macos_group_probe,
};
#[cfg(unix)]
use self::process_group::{
    kill_process_group, probe_leader_is_zombie, probe_process_group_stopped,
    process_group_is_absent_via_kill_zero,
};
#[cfg(test)]
use self::process_group::{
    parse_proc_stat_pgid, parse_proc_status_is_waitable_zombie, parse_ps_group_has_only_zombies,
    parse_ps_group_stop_state, parse_ps_leader_is_zombie, parse_ps_linux_is_waitable_zombie,
    proc_mountinfo_has_unrestricted_visibility,
};
use self::run_end::RunEnd;
#[cfg(test)]
pub(crate) use self::run_end::RunStopped;
pub(crate) use self::run_end::UnconfirmedRun;
use self::streams::{LEADER_STATE_PROBE_INTERVAL_MS, POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots};
#[cfg(test)]
use self::streams::{OutputStreamSlot, StreamChunk, StreamSlot};
#[cfg(test)]
use self::types::ValidCommandStdin;

const ORPHAN_REAPER_POLL_MS: u64 = 10;

/// Call injected code that may panic, and return nothing if it did.
fn without_unwinding<T>(call: impl FnOnce() -> T) -> Option<T> {
    catch_unwind(AssertUnwindSafe(call))
        .map_err(|payload| {
            // Dropping what the panic carries may panic as well. Only then something is leaked.
            if let Err(second) = catch_unwind(AssertUnwindSafe(move || drop(payload))) {
                core::mem::forget(second);
            }
        })
        .ok()
}

trait OrphanStopHandle: Send {
    fn try_confirm_stopped(&mut self) -> bool;
}

impl OrphanStopHandle for BoxedSpawnedProcess {
    fn try_confirm_stopped(&mut self) -> bool {
        self.kill().is_ok() || self.poll_stop_status().is_confirmed()
    }
}

impl<C: ManagedChildPort + Send> OrphanStopHandle for ManagedProcess<C, SystemClock> {
    fn try_confirm_stopped(&mut self) -> bool {
        self.abort().is_ok() || self.poll_stop_status().is_confirmed()
    }
}

#[cfg(test)]
fn drive_orphan_stop_cleanup<H: OrphanStopHandle, Clk: ClockPort>(mut handle: H, clock: &Clk) {
    while !handle.try_confirm_stopped() {
        clock.sleep(Duration::from_millis(ORPHAN_REAPER_POLL_MS));
    }
}

struct OrphanReaperQueue {
    pending: VecDeque<Box<dyn OrphanStopHandle>>,
    worker_running: bool,
}

struct OrphanReaperPool {
    queue: Mutex<OrphanReaperQueue>,
}

impl OrphanReaperPool {
    fn new() -> Self {
        Self {
            queue: Mutex::new(OrphanReaperQueue {
                pending: VecDeque::new(),
                worker_running: false,
            }),
        }
    }

    fn lock_queue(&self) -> MutexGuard<'_, OrphanReaperQueue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sweep_pending_nonblocking(&self, clear_running_always: bool) -> bool {
        let batch = {
            let mut guard = self.lock_queue();
            core::mem::take(&mut guard.pending)
        };
        let mut remaining = VecDeque::new();
        for mut handle in batch {
            if without_unwinding(|| handle.try_confirm_stopped()).unwrap_or(false) {
                // Its destructor is injected too, and must not stop the others.
                let _dropped = without_unwinding(move || drop(handle));
            } else {
                remaining.push_back(handle);
            }
        }
        let mut guard = self.lock_queue();
        for handle in remaining {
            guard.pending.push_back(handle);
        }
        let has_pending = !guard.pending.is_empty();
        if clear_running_always || !has_pending {
            guard.worker_running = false;
        }
        has_pending
    }

    fn run_worker_loop<Clk: ClockPort>(&self, clock: &Clk) {
        while self.sweep_pending_nonblocking(false) {
            clock.sleep(Duration::from_millis(ORPHAN_REAPER_POLL_MS));
        }
    }

    #[cfg(test)]
    fn pending_len(&self) -> usize {
        self.lock_queue().pending.len()
    }
}

static CLI_ORPHAN_REAPER: LazyLock<Arc<OrphanReaperPool>> =
    LazyLock::new(|| Arc::new(OrphanReaperPool::new()));

fn adopt_orphan_with_spawner<Clk: ClockPort + 'static>(
    pool: &Arc<OrphanReaperPool>,
    handle: Box<dyn OrphanStopHandle>,
    clock: Clk,
    spawn_worker: &mut dyn FnMut(Box<dyn FnOnce() + Send + 'static>) -> io::Result<()>,
) {
    let should_spawn = {
        let mut guard = pool.lock_queue();
        guard.pending.push_back(handle);
        if guard.worker_running {
            false
        } else {
            guard.worker_running = true;
            true
        }
    };
    if !should_spawn {
        return;
    }
    let worker_pool = Arc::clone(pool);
    let task: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
        worker_pool.run_worker_loop(&clock);
    });
    if spawn_worker(task).is_err() {
        // Retain ownership of every still-unconfirmed handle in the shared
        // pool rather than dropping it when thread creation fails, and reset
        // `worker_running` so a subsequent adoption spawns the reaper.
        let _ = pool.sweep_pending_nonblocking(true);
    }
}

fn adopt_orphan_stop_handle<H: OrphanStopHandle + 'static>(handle: H) {
    adopt_orphan_with_spawner(
        &CLI_ORPHAN_REAPER,
        Box::new(handle),
        SystemClock::new(),
        &mut |task| {
            thread::Builder::new()
                .name("symbiote-cli-orphan-reaper".to_owned())
                .spawn(task)
                .map(drop)
        },
    );
}

fn adopt_failure_stop_handle(failure: ProcessFailure) -> ProcessError {
    match failure {
        ProcessFailure::Terminal(error) => error,
        ProcessFailure::Unconfirmed { error, stop_handle } => {
            if let Some(handle) = stop_handle
                && handle.adopt_orphan_on_drop()
            {
                adopt_orphan_stop_handle(handle);
            }
            error
        }
    }
}

/// Production [`ManagedChildPort`] backed by [`std::process::Child`] and an
/// optional Linux delegated cgroup v2 leaf ([`crate::cgroup::CgroupV2Leaf`]).
pub struct OsManagedChild {
    child: Child,
    #[cfg(target_os = "linux")]
    cgroup: Option<CgroupV2Leaf<OsCgroupV2Fs>>,
}

impl fmt::Debug for OsManagedChild {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OsManagedChild")
            .field("id", &self.child.id())
            .field("containment_tier", &self.containment_tier())
            .finish_non_exhaustive()
    }
}

#[cfg(unix)]
fn parse_child_posix_pid(raw: u32) -> io::Result<PosixPid> {
    PosixPid::try_from_u32(raw).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "child process id out of valid POSIX pid_t range",
        )
    })
}

impl ManagedChildPort for OsManagedChild {
    fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
        #[cfg(unix)]
        {
            let pid = parse_child_posix_pid(self.child.id())?;
            if probe_leader_is_zombie(pid)? {
                Ok(LeaderPollStatus::ExitedUnreaped)
            } else {
                Ok(LeaderPollStatus::Running)
            }
        }
        #[cfg(not(unix))]
        {
            match self.try_wait_exit()? {
                Some(exit) => Ok(LeaderPollStatus::Reaped(exit)),
                None => Ok(LeaderPollStatus::Running),
            }
        }
    }

    fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
        self.child.try_wait().map(|status| status.map(status_to_process_exit))
    }

    fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
        #[cfg(unix)]
        {
            let group = parse_child_posix_pid(self.child.id()).and_then(kill_process_group);
            // Kill the owned child before the leaf. A launcher that has not entered
            // the leaf yet dies here, so it cannot start the provider after
            // `cgroup.kill`. Kill the leaf even if either signal failed: a
            // provider that changed its user can refuse both.
            #[cfg(target_os = "linux")]
            if let Some(leaf) = self.cgroup.as_mut() {
                let direct = self.child.kill();
                leaf.kill_cgroup().map_err(crate::cgroup::CgroupV2Error::into_io_error)?;
                direct?;
            }
            group
        }
        #[cfg(not(unix))]
        {
            Ok(GroupKillOutcome::Signaled)
        }
    }

    fn kill_direct_child(&mut self) -> io::Result<()> {
        self.child.kill()
    }

    fn probe_group_has_only_zombies(&mut self) -> io::Result<bool> {
        #[cfg(target_os = "macos")]
        {
            process_group_has_only_zombies(parse_child_posix_pid(self.child.id())?)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(false)
        }
    }

    fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
        #[cfg(target_os = "linux")]
        if let Some(leaf) = self.cgroup.as_ref()
            && matches!(
                leaf.probe_empty().map_err(crate::cgroup::CgroupV2Error::into_io_error)?,
                CgroupProcsState::Populated
            )
        {
            return Ok(GroupProbeStatus::LiveMembersRemain);
        }
        #[cfg(unix)]
        {
            probe_process_group_stopped(parse_child_posix_pid(self.child.id())?)
        }
        #[cfg(not(unix))]
        {
            Ok(GroupProbeStatus::NoLiveMembers)
        }
    }

    fn probe_reaped_group_absent(&mut self) -> io::Result<bool> {
        #[cfg(unix)]
        {
            process_group_is_absent_via_kill_zero(parse_child_posix_pid(self.child.id())?)
        }
        #[cfg(not(unix))]
        {
            Ok(true)
        }
    }

    fn containment_tier(&self) -> ContainmentTier {
        #[cfg(target_os = "linux")]
        {
            if let Some(leaf) = self.cgroup.as_ref() {
                return leaf.containment_tier();
            }
        }
        ContainmentTier::ProcessGroupOnly
    }

    fn finalize_containment(&mut self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(leaf) = self.cgroup.as_mut() {
            return leaf.cleanup_leaf().map_err(crate::cgroup::CgroupV2Error::into_io_error);
        }
        Ok(())
    }
}

/// Production [`ProcessControlPort`] backed by [`std::process::Command`],
/// bounded pipe reader/writer threads, and optional Linux delegated cgroup v2
/// containment.
///
/// ## Platform Containment Boundary
///
/// - **Linux with delegated cgroup v2 (`cgroup.kill` + writable `cgroup.procs`)**:
///   When constructed via [`Self::with_cgroup_v2_root`] on a Linux host whose
///   delegated cgroup v2 root exposes `cgroup.kill` (Linux 5.14+), each child
///   gets its own leaf cgroup. `#![forbid(unsafe_code)]` rules out pre-exec
///   hooks (`CommandExt::pre_exec` / `clone3(CLONE_INTO_CGROUP)`), so a small
///   `/bin/sh` launcher enters the leaf and then `exec`s the provider under the
///   same PID. No provider instruction runs outside the leaf
///   ([`crate::cgroup::CgroupAttachmentTiming::PreExecAtomic`]), so the child
///   reports [`ContainmentTier::FullContainment`]. Termination sends
///   `kill(-pgid, SIGKILL)` and then `<leaf>/cgroup.kill`, verifies that the
///   process group and `<leaf>/cgroup.procs` are empty, and removes the leaf.
///   If the leaf cannot be created or entered, the provider does not run: a
///   configured root never falls back to process-group isolation.
///   The guarantee covers descendants that fork, `setsid()`, or are reparented.
///   It does not cover a same-user process that moves itself to another cgroup
///   by writing that cgroup's `cgroup.procs`, or work the provider asks another
///   service to run. A policy that forwards `LD_*` or `SHELLOPTS` is refused,
///   because those run code in the launcher before it enters the leaf.
/// - **Linux without delegated cgroup v2, and macOS**:
///   Spawns each child in its own POSIX process group (`process_group(0)`) and
///   terminates via `kill(-pgid, SIGKILL)` plus direct leader termination.
///   Because macOS provides neither cgroup v2 nor `PR_SET_CHILD_SUBREAPER` and
///   Symbiote strictly rejects racy `/proc` or `ps` parent-PID walking,
///   descendants invoking `setsid()` leave the managed process group and cannot
///   be reliably terminated. These platforms always report
///   [`ContainmentTier::ProcessGroupOnly`] and
///   [`SessionEscapeStatus::UnverifiedProcessGroupOnly`]. Untrusted
///   daemon-spawning workloads on macOS require OS sandboxing or native API
///   providers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsProcessControl {
    cgroup_v2_root: Option<CgroupV2Root>,
}

impl OsProcessControl {
    /// Construct the production [`OsProcessControl`] port using POSIX
    /// process-group containment ([`ContainmentTier::ProcessGroupOnly`]).
    #[expect(
        clippy::new_without_default,
        reason = "concrete real-world ports intentionally omit Default so non-root modules cannot bypass composition-root isolation via Default::default() or #[derive(Default)]"
    )]
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { cgroup_v2_root: None }
    }

    /// Construct an [`OsProcessControl`] port configured with a delegated Linux
    /// cgroup v2 root directory ([`CgroupV2Root`]).
    ///
    /// On Linux, every child enters a dedicated leaf under `cgroup_v2_root`
    /// before its first instruction, and spawning fails if it cannot. This port
    /// reports [`ContainmentTier::FullContainment`] while the root exposes
    /// `cgroup.procs` and `cgroup.kill`. Other platforms ignore the root and
    /// report [`ContainmentTier::ProcessGroupOnly`].
    #[inline]
    #[must_use]
    pub const fn with_cgroup_v2_root(cgroup_v2_root: CgroupV2Root) -> Self {
        Self { cgroup_v2_root: Some(cgroup_v2_root) }
    }

    /// Borrow the configured delegated Linux [`CgroupV2Root`], if any.
    #[inline]
    #[must_use]
    pub const fn cgroup_v2_root(&self) -> Option<&CgroupV2Root> {
        self.cgroup_v2_root.as_ref()
    }
}

#[cfg(unix)]
fn read_output_of(pipe: impl Into<std::os::fd::OwnedFd>) -> io::Result<ChildOutputStream> {
    ChildOutputStream::from_pipe(pipe)
}

#[cfg(not(unix))]
fn read_output_of<P: io::Read + Send + 'static>(pipe: P) -> io::Result<ChildOutputStream> {
    ChildOutputStream::from_reader(pipe)
}

impl ProcessControlPort for OsProcessControl {
    type Child = OsManagedChild;

    fn containment_tier(&self) -> ContainmentTier {
        #[cfg(target_os = "linux")]
        if self.cgroup_v2_root.as_ref().is_some_and(is_os_cgroup_v2_root_ready) {
            return ContainmentTier::FullContainment;
        }
        ContainmentTier::ProcessGroupOnly
    }

    fn spawn_child(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
    ) -> io::Result<Self::Child> {
        #[cfg(target_os = "linux")]
        if let Some(root) = self.cgroup_v2_root.as_ref() {
            let leaf = prepare_os_cgroup_leaf(root)?;
            let (child, leaf) = spawn_in_cgroup_leaf(spec, env_policy, leaf)?;
            return Ok(OsManagedChild { child, cgroup: Some(leaf) });
        }

        Ok(OsManagedChild {
            child: build_std_command(spec, env_policy).spawn()?,
            #[cfg(target_os = "linux")]
            cgroup: None,
        })
    }

    fn start_stdin(
        &mut self,
        child: &mut Self::Child,
        stdin: &CommandStdin,
    ) -> io::Result<Option<ChildStdinStream>> {
        let Some(pipe) = child.child.stdin.take() else {
            return Ok(None);
        };
        if stdin.is_empty() {
            drop(pipe);
            return Ok(None);
        }
        ChildStdinStream::from_writer(pipe, stdin.as_bytes().to_vec()).map(Some)
    }

    fn start_stdout(&mut self, child: &mut Self::Child) -> io::Result<Option<ChildOutputStream>> {
        match child.child.stdout.take() {
            Some(pipe) => read_output_of(pipe).map(Some),
            None => Ok(None),
        }
    }

    fn start_stderr(&mut self, child: &mut Self::Child) -> io::Result<Option<ChildOutputStream>> {
        match child.child.stderr.take() {
            Some(pipe) => read_output_of(pipe).map(Some),
            None => Ok(None),
        }
    }
}

/// Production [`ProcessRunner`] and [`ProcessSpawner`] backed by an injectable
/// [`ProcessControlPort`] (defaulting to [`OsProcessControl`]).
///
/// Pipes `stdin`, captures `stdout` and `stderr`, enforces a bounded per-process
/// wall-clock timeout driven by its injected [`ClockPort`], and closes `stdin`
/// before waiting so headless CLIs never hang reading terminal input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdProcessRunner<C = SystemClock, P = OsProcessControl> {
    clock: C,
    control: P,
    timeout: CliTimeoutSecs,
    env_policy: ChildEnvPolicy,
}

impl StdProcessRunner<SystemClock, OsProcessControl> {
    /// Construct a new [`StdProcessRunner`] using [`SystemClock`],
    /// [`OsProcessControl`], [`CliTimeoutSecs::DEFAULT`], and
    /// [`ChildEnvPolicy::minimal`].
    #[expect(
        clippy::new_without_default,
        reason = "concrete real-world ports intentionally omit Default so non-root modules cannot bypass composition-root isolation via Default::default() or #[derive(Default)]"
    )]
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self {
            clock: SystemClock::new(),
            control: OsProcessControl::new(),
            timeout: CliTimeoutSecs::DEFAULT,
            env_policy: ChildEnvPolicy::minimal(),
        }
    }
}

impl<C> StdProcessRunner<C, OsProcessControl> {
    /// Construct a [`StdProcessRunner`] with an explicit [`ClockPort`],
    /// [`OsProcessControl`], [`CliTimeoutSecs::DEFAULT`], and
    /// [`ChildEnvPolicy::minimal`].
    #[inline]
    #[must_use]
    pub fn with_clock(clock: C) -> Self {
        Self {
            clock,
            control: OsProcessControl::new(),
            timeout: CliTimeoutSecs::DEFAULT,
            env_policy: ChildEnvPolicy::minimal(),
        }
    }

    /// Construct a [`StdProcessRunner`] with an explicit [`ClockPort`],
    /// [`OsProcessControl`], wall-clock timeout, and [`ChildEnvPolicy::minimal`].
    #[inline]
    #[must_use]
    pub fn with_clock_and_timeout(clock: C, timeout: CliTimeoutSecs) -> Self {
        Self {
            clock,
            control: OsProcessControl::new(),
            timeout,
            env_policy: ChildEnvPolicy::minimal(),
        }
    }
}

impl<C: ClockPort + Clone + Send + 'static> StdProcessRunner<C, OsProcessControl> {
    /// Construct a [`StdProcessRunner`] with the strongest containment this
    /// host supports.
    ///
    /// On Linux this runs one short command in a leaf under the cgroup v2
    /// directory that holds the current process. If that command is launched,
    /// killed, and cleaned up with [`ContainmentTier::FullContainment`], the
    /// runner uses that root. In every other case, and on every other platform,
    /// it is the same as [`Self::with_clock`]. Callers must report
    /// [`Self::containment_tier`] so the weaker tier is never silent.
    #[must_use]
    pub fn with_detected_containment(clock: C) -> Self {
        Self::with_containment_root(clock, own_containment_root())
    }

    /// Use `root` only if it passes the self-test.
    fn with_containment_root(clock: C, root: Option<CgroupV2Root>) -> Self {
        let Some(root) = root else {
            return Self::with_clock(clock);
        };
        let control = OsProcessControl::with_cgroup_v2_root(root);
        let mut candidate = Self::with_clock_and_control(clock.clone(), control);
        if probe_full_containment(&mut candidate) { candidate } else { Self::with_clock(clock) }
    }
}

#[cfg(target_os = "linux")]
fn own_containment_root() -> Option<CgroupV2Root> {
    crate::cgroup::own_cgroup_v2_root()
}

#[cfg(not(target_os = "linux"))]
const fn own_containment_root() -> Option<CgroupV2Root> {
    None
}

/// Wall-clock bound on the containment self-test.
const CONTAINMENT_PROBE_TIMEOUT: CliTimeoutSecs = CliTimeoutSecs::const_new::<5>();

/// Return `true` only if one real command completes under
/// [`ContainmentTier::FullContainment`].
fn probe_full_containment(candidate: &mut dyn ProcessRunner) -> bool {
    // A shell without arguments reads its commands from stdin, which is empty here.
    let spec = CommandSpec {
        program: ProgramName::POSIX_SHELL,
        args: CommandArgs::empty(),
        stdin: CommandStdin::empty(),
        working_dir: None,
    };
    candidate.run_with_timeout(&spec, CONTAINMENT_PROBE_TIMEOUT).is_ok_and(|output| {
        output.exit.is_success() && output.containment_tier().guarantees_full_tree_containment()
    })
}

impl<C, P> StdProcessRunner<C, P> {
    /// Construct a [`StdProcessRunner`] with explicit [`ClockPort`] and
    /// [`ProcessControlPort`] seams, [`CliTimeoutSecs::DEFAULT`], and
    /// [`ChildEnvPolicy::minimal`].
    #[inline]
    #[must_use]
    pub fn with_clock_and_control(clock: C, control: P) -> Self {
        Self {
            clock,
            control,
            timeout: CliTimeoutSecs::DEFAULT,
            env_policy: ChildEnvPolicy::minimal(),
        }
    }

    /// Construct a [`StdProcessRunner`] with explicit [`ClockPort`],
    /// [`ProcessControlPort`], wall-clock timeout, and
    /// [`ChildEnvPolicy::minimal`].
    #[inline]
    #[must_use]
    pub fn with_clock_control_and_timeout(clock: C, control: P, timeout: CliTimeoutSecs) -> Self {
        Self { clock, control, timeout, env_policy: ChildEnvPolicy::minimal() }
    }

    /// Override the bounded wall-clock timeout enforced by this runner.
    #[inline]
    #[must_use]
    pub fn with_timeout(mut self, timeout: CliTimeoutSecs) -> Self {
        self.timeout = timeout;
        self
    }

    /// Override the default [`ChildEnvPolicy`] used when callers invoke
    /// [`ProcessRunner::run`] or [`ProcessSpawner::spawn`] without a scoped
    /// policy override.
    #[inline]
    #[must_use]
    pub fn with_env_policy(mut self, env_policy: ChildEnvPolicy) -> Self {
        self.env_policy = env_policy;
        self
    }

    /// Return the configured bounded wall-clock timeout.
    #[inline]
    #[must_use]
    pub const fn timeout(&self) -> CliTimeoutSecs {
        self.timeout
    }

    /// Borrow the default [`ChildEnvPolicy`] enforced by this runner.
    #[inline]
    #[must_use]
    pub const fn env_policy(&self) -> &ChildEnvPolicy {
        &self.env_policy
    }

    /// Borrow the injected [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }

    /// Borrow the injected [`ProcessControlPort`].
    #[inline]
    #[must_use]
    pub const fn control(&self) -> &P {
        &self.control
    }

    /// Mutably borrow the injected [`ProcessControlPort`].
    #[inline]
    #[must_use]
    pub const fn control_mut(&mut self) -> &mut P {
        &mut self.control
    }

    /// Return the [`ContainmentTier`] reported by the injected
    /// [`ProcessControlPort`].
    #[inline]
    #[must_use]
    pub fn containment_tier(&self) -> ContainmentTier
    where
        P: ProcessControlPort,
    {
        self.control.containment_tier()
    }
}

impl<C: ClockPort + Clone + Send + 'static, P: ProcessControlPort> ProcessRunner
    for StdProcessRunner<C, P>
{
    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        Some(self.timeout)
    }

    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.run_with_timeout(spec, self.timeout)
    }

    fn run_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<ProcessOutput, ProcessError> {
        let effective = if timeout < self.timeout { timeout } else { self.timeout };
        self.run_with_budget(spec, effective, effective.as_millis())
    }

    fn run_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<ProcessOutput, ProcessError> {
        let policy = self.env_policy.clone();
        let mut handle = self
            .spawn_and_clamp_budget(spec, &policy, Some(timeout), Some(budget_ms))
            .map_err(adopt_failure_stop_handle)?;
        drive_managed_to_completion_uncancellable(&mut handle.inner)
            .map_err(|err| adopt_failure_stop_handle(Self::finish_drive_error(handle, err)))
    }

    fn run_cancellable(
        &mut self,
        spec: &CommandSpec,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.run_cancellable_with_timeout(spec, self.timeout, cancelled)
    }

    fn run_cancellable_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        let effective = if timeout < self.timeout { timeout } else { self.timeout };
        self.run_cancellable_with_budget(spec, effective, effective.as_millis(), cancelled)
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
        let policy = self.env_policy.clone();
        self.run_with_env_policy(spec, &policy, timeout, budget_ms, cancelled)
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        if cancelled.is_some_and(|flag| flag.load(AtomicOrdering::Acquire)) {
            return Ok(None);
        }
        let mut handle = self.spawn_and_clamp_budget(spec, env_policy, timeout, budget_ms)?;
        match drive_managed_to_completion(&mut handle.inner, cancelled) {
            Ok(output) => Ok(output),
            Err(err) => Err(Self::finish_drive_error(handle, err)),
        }
    }
}

impl<C: ClockPort + Clone + Send + 'static, P: ProcessControlPort> StdProcessRunner<C, P> {
    fn spawn_and_clamp_budget(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<StdSpawnedProcess<C, P::Child>, ProcessFailure> {
        let effective = timeout.map_or(self.timeout, |limit| limit.min(self.timeout));
        let clamped_ms = match budget_ms {
            Some(0) => {
                return Err(ProcessFailure::from_error(ProcessError::TimedOut {
                    timeout: effective,
                }));
            }
            Some(ms) => effective.as_millis().min(ms),
            None => effective.as_millis(),
        };
        self.spawn_with_effective_budget(spec, env_policy, effective, clamped_ms)
    }

    fn finish_drive_error(
        handle: StdSpawnedProcess<C, P::Child>,
        err: ProcessError,
    ) -> ProcessFailure {
        if handle.inner.is_active() {
            ProcessFailure::with_unconfirmed_stop(err, BoxedSpawnedProcess::new(Box::new(handle)))
        } else {
            ProcessFailure::from_error(err)
        }
    }
}

/// Live child process handle returned by [`StdProcessRunner::spawn`].
///
/// Drains `stdout` and `stderr` into bounded buffers capped at
/// [`MAX_PROCESS_OUTPUT_BYTES`] to prevent pipe-buffer deadlocks and unbounded
/// buffer growth, enforces its bounded wall-clock deadline via its injected
/// [`ClockPort`], polls both exit status and stream completion without blocking
/// via [`SpawnedProcess::try_wait`], and terminates plus reaps the child
/// process group on [`SpawnedProcess::kill`] or drop.
pub struct StdSpawnedProcess<
    C: ClockPort = SystemClock,
    M: ManagedChildPort + Send + 'static = OsManagedChild,
> {
    inner: ManagedProcess<M, C>,
}

impl<C: ClockPort, M: ManagedChildPort + Send + 'static> fmt::Debug for StdSpawnedProcess<C, M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StdSpawnedProcess")
            .field("active", &self.inner.is_active())
            .finish_non_exhaustive()
    }
}

impl<C: ClockPort + Send, M: ManagedChildPort + Send + 'static> SpawnedProcess
    for StdSpawnedProcess<C, M>
{
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        self.inner.try_wait()
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        self.inner.kill()
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        self.inner.poll_stop_status()
    }

    fn poll_stop_status_after_kill_exhaustion(&mut self) -> ProcessStopStatus {
        self.inner.poll_stop_status_after_kill_exhaustion()
    }

    fn adopt_orphan_on_drop(&self) -> bool {
        self.inner.lifecycle.as_active().is_some_and(|active| active.child.adopt_orphan_on_drop())
    }

    fn observed_output_bytes(&self) -> u64 {
        self.inner.observed_output_bytes()
    }
}

impl<C: ManagedChildPort + Send + 'static, Clk: ClockPort> ManagedProcess<C, Clk> {
    /// Kill the child, or give it to the orphan reaper if that can't be confirmed now.
    ///
    /// The ports and the clock are injected and may panic. This also runs while a panic of theirs
    /// unwinds, and a second one that leaves `Drop` would abort the whole program. So a panic
    /// counts as a stop that is not confirmed.
    fn abort_or_adopt_on_drop(&mut self) {
        let ManagedLifecycle::Active(active) = &self.lifecycle else {
            return;
        };
        let should_adopt =
            without_unwinding(|| active.child.adopt_orphan_on_drop()).unwrap_or(true);
        if without_unwinding(|| self.abort().is_ok()).unwrap_or(false) {
            return;
        }
        self.streams.clear();
        let lifecycle = core::mem::replace(&mut self.lifecycle, ManagedLifecycle::OrphanAdopted);
        if should_adopt {
            let orphan = ManagedProcess {
                lifecycle,
                streams: StreamSlots::empty(),
                clock: SystemClock::new(),
                deadline: MonotonicInstant::ZERO,
                timeout: self.timeout,
                post_exit_grace_ms: self.post_exit_grace_ms,
                leader_probe_interval_ms: self.leader_probe_interval_ms,
                last_leader_probe: None,
            };
            adopt_orphan_stop_handle(orphan);
        }
    }
}

impl<C: ClockPort, M: ManagedChildPort + Send + 'static> Drop for StdSpawnedProcess<C, M> {
    fn drop(&mut self) {
        self.inner.abort_or_adopt_on_drop();
    }
}

impl<C: ClockPort + Clone + Send + 'static, P: ProcessControlPort> StdProcessRunner<C, P> {
    const fn build_handle(
        clock: C,
        child: P::Child,
        deadline: MonotonicInstant,
        timeout: CliTimeoutSecs,
    ) -> StdSpawnedProcess<C, P::Child> {
        StdSpawnedProcess {
            inner: ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild::running(child)),
                streams: StreamSlots::empty(),
                clock,
                deadline,
                timeout,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: LEADER_STATE_PROBE_INTERVAL_MS,
                last_leader_probe: None,
            },
        }
    }

    fn abort_init_handle(
        mut handle: StdSpawnedProcess<C, P::Child>,
        init_err: &io::Error,
    ) -> ProcessFailure {
        let err = cleanup_managed_on_init_error(&mut handle.inner, init_err);
        // The run never started, so a handle that goes on to stop the child gives no output.
        handle.inner.streams.clear();
        if handle.inner.is_active() {
            ProcessFailure::with_unconfirmed_stop(err, BoxedSpawnedProcess::new(Box::new(handle)))
        } else {
            ProcessFailure::from_error(err)
        }
    }

    fn spawn_with_effective_budget(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        effective: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<StdSpawnedProcess<C, P::Child>, ProcessFailure> {
        let deadline = self.clock.now().saturating_add_millis(budget_ms);
        let clock = self.clock.clone();
        let child = self.control.spawn_child(spec, env_policy).map_err(|err| {
            ProcessFailure::from_error(ProcessError::SpawnFailed {
                program: spec.program.as_str().to_owned(),
                detail: err.to_string(),
            })
        })?;
        // From here on the handle owns the child, so that a panic can't lose it.
        let mut handle = Self::build_handle(clock, child, deadline, effective);
        let control = &mut self.control;
        let started = handle.inner.start_streams(|child, streams| {
            streams.stdin =
                control.start_stdin(child, &spec.stdin)?.map(ChildStdinStream::into_slot);
            streams.stdout = control.start_stdout(child)?.map(ChildOutputStream::into_slot);
            streams.stderr = control.start_stderr(child)?.map(ChildOutputStream::into_slot);
            Ok(())
        });
        match started {
            Ok(()) => Ok(handle),
            Err(err) => Err(Self::abort_init_handle(handle, &err)),
        }
    }
}

impl<C: ClockPort + Clone + Send + 'static, P: ProcessControlPort> ProcessSpawner
    for StdProcessRunner<C, P>
{
    type Handle = StdSpawnedProcess<C, P::Child>;

    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        Some(self.timeout)
    }

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        self.spawn_with_timeout(spec, self.timeout)
    }

    fn spawn_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<Self::Handle, ProcessError> {
        self.spawn_with_stop_handle(spec, Some(timeout), None).map_err(adopt_failure_stop_handle)
    }

    fn spawn_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<Self::Handle, ProcessError> {
        self.spawn_with_stop_handle(spec, Some(timeout), Some(budget_ms))
            .map_err(adopt_failure_stop_handle)
    }

    fn spawn_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        let policy = self.env_policy.clone();
        self.spawn_with_env_policy(spec, &policy, timeout, budget_ms)
    }

    fn spawn_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        let effective = timeout.map_or(self.timeout, |limit| limit.min(self.timeout));
        let clamped_ms = match budget_ms {
            Some(0) => {
                return Err(ProcessFailure::from_error(ProcessError::TimedOut {
                    timeout: effective,
                }));
            }
            Some(ms) => effective.as_millis().min(ms),
            None => effective.as_millis(),
        };
        self.spawn_with_effective_budget(spec, env_policy, effective, clamped_ms)
    }
}

fn reap_joined_worker(
    handle_rx: &mpsc::Receiver<thread::JoinHandle<()>>,
    exited_tx: &mpsc::SyncSender<()>,
) {
    if let Ok(worker) = handle_rx.recv() {
        drop(worker.join());
        let _ = exited_tx.send(());
    }
}

fn reap_joined_worker_with_signal(
    handle_rx: &mpsc::Receiver<thread::JoinHandle<()>>,
    exited_tx: &mpsc::SyncSender<()>,
    #[cfg(test)] join_done_tx: Option<mpsc::SyncSender<()>>,
) {
    reap_joined_worker(handle_rx, exited_tx);
    #[cfg(test)]
    if let Some(tx) = join_done_tx {
        let _ = tx.send(());
    }
}

/// What a run needs until it has stopped, such as its temporary schema file.
///
/// The thread of the run and its handle both hold it. So it outlives a thread that ended or
/// panicked without a confirmed stop, and also a handle that was dropped while the run goes on.
type RunResource = Arc<Mutex<Option<Box<dyn core::any::Any + Send>>>>;

/// What is known of the run on the background thread.
///
/// A result stays here until it is given away, so a kill or a question about the stop that comes
/// before the poll can't lose it.
enum ThreadedStopState {
    Running(RunResource),
    Stopped {
        witness: ConfirmedTermination,
        result: Option<Result<ProcessOutput, ProcessError>>,
    },
    Unconfirmed {
        error: Option<ProcessError>,
        stop: Option<BoxedSpawnedProcess>,
        resource: RunResource,
    },
}

impl ThreadedStopState {
    fn of_end(end: RunEnd, resource: RunResource) -> Self {
        match end {
            RunEnd::Stopped(stopped, result) => Self::Stopped {
                witness: ConfirmedTermination::from_threaded_worker_exit(stopped),
                result,
            },
            RunEnd::Unconfirmed(run) => {
                Self::Unconfirmed { error: Some(run.error), stop: run.stop_handle, resource }
            }
        }
    }
}

/// Non-blocking [`SpawnedProcess`] handle backed by a background thread executing a [`ProcessRunner`].
///
/// [`SpawnedProcess::kill`] marks the handle cancelled so work that has not yet
/// entered [`ProcessRunner::run`] (including work waiting on a
/// [`SharedProcessRunner`] lock) is skipped, and retains its completion signal until
/// the background thread has actually exited so callers never release scheduler
/// capacity while execution remains active. Prefer [`StdProcessRunner`]
/// (`ProcessSpawner`) when real OS process termination is required.
pub struct ThreadedProcessHandle {
    receiver: Option<mpsc::Receiver<RunEnd>>,
    state: ThreadedStopState,
    exited_rx: mpsc::Receiver<()>,
    cancelled: Arc<AtomicBool>,
}

impl fmt::Debug for ThreadedProcessHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadedProcessHandle")
            .field("cancelled", &self.is_cancelled())
            .field("completed", &matches!(self.state, ThreadedStopState::Stopped { .. }))
            .field(
                "has_unconfirmed_stop",
                &matches!(self.state, ThreadedStopState::Unconfirmed { .. }),
            )
            .finish_non_exhaustive()
    }
}

impl ThreadedProcessHandle {
    /// Return `true` if [`SpawnedProcess::kill`] has marked this handle cancelled.
    #[inline]
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(AtomicOrdering::Acquire)
    }

    fn check_thread_exited(&self) -> bool {
        self.exited_rx.try_recv().is_ok()
    }

    /// Take in how the call on the background thread ended. Returns `false` while it still runs.
    ///
    /// The thread sends an end for every call that returns, also for a skipped one. So if there
    /// is none, the runner panicked, and nobody knows whether its process still runs.
    fn absorb_end(&mut self) -> bool {
        if let ThreadedStopState::Running(resource) = &self.state {
            if !self.check_thread_exited() {
                return false;
            }
            let resource = Arc::clone(resource);
            let end = self.receiver.take().and_then(|rx| rx.try_recv().ok());
            let end = end.unwrap_or(RunEnd::panicked());
            self.state = ThreadedStopState::of_end(end, resource);
        }
        true
    }

    fn poll_stop_status_with_policy(&mut self, after_kill_exhaustion: bool) -> ProcessStopStatus {
        if !self.absorb_end() {
            return ProcessStopStatus::StillRunning;
        }
        if let ThreadedStopState::Unconfirmed { stop: Some(stop), .. } = &mut self.state {
            let status = if after_kill_exhaustion {
                stop.poll_stop_status_after_kill_exhaustion()
            } else {
                stop.poll_stop_status()
            };
            let Some(witness) = status.termination() else {
                return status;
            };
            self.state =
                ThreadedStopState::Stopped { witness, result: status.into_output().map(Ok) };
        }
        match &mut self.state {
            ThreadedStopState::Stopped { witness, result } => {
                // The status has no place for an error. It stays for `try_wait`.
                match result.take_if(|result| result.is_ok()) {
                    Some(Ok(output)) => {
                        ProcessStopStatus::ConfirmedWithOutput { output, termination: *witness }
                    }
                    Some(Err(_)) | None => ProcessStopStatus::ConfirmedStopped(*witness),
                }
            }
            ThreadedStopState::Unconfirmed { .. } | ThreadedStopState::Running(_) => {
                ProcessStopStatus::Inconclusive
            }
        }
    }
}

impl SpawnedProcess for ThreadedProcessHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        let was_running = matches!(self.state, ThreadedStopState::Running(_));
        let _ended = self.absorb_end();
        match &mut self.state {
            ThreadedStopState::Stopped { result, .. } => match result.take() {
                Some(result) => result.map(Some),
                None if was_running => {
                    Err(ProcessError::IoFailed("worker thread exited without output".to_owned()))
                }
                None => Err(ProcessError::IoFailed("process handle already completed".to_owned())),
            },
            ThreadedStopState::Unconfirmed { error, .. } => {
                Err(error.take().unwrap_or_else(|| {
                    ProcessError::UnconfirmedTermination(
                        "process termination remains unconfirmed".to_owned(),
                    )
                }))
            }
            ThreadedStopState::Running(_) => Ok(None),
        }
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        self.cancelled.store(true, AtomicOrdering::Release);
        if !self.absorb_end() {
            return Err(ProcessError::IoFailed(
                "cooperative cancellation requested while background thread is still executing"
                    .to_owned(),
            ));
        }
        let ThreadedStopState::Unconfirmed { stop, .. } = &mut self.state else {
            return Ok(());
        };
        let Some(stop) = stop else {
            return Err(ProcessError::UnconfirmedTermination(
                "process termination remains unconfirmed without a stop handle".to_owned(),
            ));
        };
        stop.kill()?;
        let status = stop.poll_stop_status();
        let Some(witness) = status.termination() else {
            return Err(ProcessError::UnconfirmedTermination(
                "stop handle did not confirm termination after kill".to_owned(),
            ));
        };
        self.state = ThreadedStopState::Stopped { witness, result: status.into_output().map(Ok) };
        Ok(())
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        self.poll_stop_status_with_policy(false)
    }

    fn poll_stop_status_after_kill_exhaustion(&mut self) -> ProcessStopStatus {
        self.poll_stop_status_with_policy(true)
    }

    fn retain_resource(
        &mut self,
        resource: Box<dyn core::any::Any + Send>,
    ) -> Option<Box<dyn core::any::Any + Send>> {
        match &self.state {
            ThreadedStopState::Running(slot)
            | ThreadedStopState::Unconfirmed { resource: slot, .. } => match slot.lock() {
                Ok(mut slot) if slot.is_none() => {
                    *slot = Some(resource);
                    None
                }
                Ok(_) | Err(_) => Some(resource),
            },
            ThreadedStopState::Stopped { .. } => Some(resource),
        }
    }

    fn adopt_orphan_on_drop(&self) -> bool {
        match &self.state {
            ThreadedStopState::Running(_) => true,
            ThreadedStopState::Unconfirmed { stop, .. } => {
                stop.as_ref().is_some_and(SpawnedProcess::adopt_orphan_on_drop)
            }
            ThreadedStopState::Stopped { .. } => false,
        }
    }
}

impl Drop for ThreadedProcessHandle {
    fn drop(&mut self) {
        self.cancelled.store(true, AtomicOrdering::Release);
    }
}

/// Concurrent [`ProcessSpawner`] executing each command on a background thread
/// via a [`ProcessRunner`].
///
/// Each [`ProcessSpawner::spawn`] call prepares a per-thread worker via
/// [`ProcessRunner::prepare_threaded`] so barrier-synchronized and stateless
/// runners run concurrently without holding a shared lock across blocking I/O,
/// while [`FakeProcessRunner`] records every dispatch and advances through its
/// scripted response queue in order. For custom stateful runners that do not
/// override `prepare_threaded`, wrap them in [`SharedProcessRunner`] (which
/// stores timeout ceilings lock-free outside the execution mutex) or use
/// interior synchronization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadedProcessSpawner<R, C = SystemClock> {
    runner: R,
    clock: C,
}

impl<R> ThreadedProcessSpawner<R, SystemClock> {
    /// Wrap a cloneable [`ProcessRunner`] for concurrent background execution
    /// using [`SystemClock`] for worker scheduling budget deduction.
    #[inline]
    #[must_use]
    pub const fn new(runner: R) -> Self {
        Self { runner, clock: SystemClock::new() }
    }
}

impl<R, C> ThreadedProcessSpawner<R, C> {
    /// Wrap a cloneable [`ProcessRunner`] with an explicit [`ClockPort`] for
    /// deterministic worker scheduling budget deduction.
    #[inline]
    #[must_use]
    pub const fn with_clock(runner: R, clock: C) -> Self {
        Self { runner, clock }
    }

    /// Borrow the underlying [`ProcessRunner`].
    #[inline]
    #[must_use]
    pub const fn runner(&self) -> &R {
        &self.runner
    }

    /// Mutably borrow the underlying [`ProcessRunner`].
    #[inline]
    #[must_use]
    pub const fn runner_mut(&mut self) -> &mut R {
        &mut self.runner
    }

    /// Borrow the injected [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }
}

impl<R: ProcessRunner + Clone + Send + 'static, C: ClockPort + Clone + Send + 'static>
    ProcessSpawner for ThreadedProcessSpawner<R, C>
{
    type Handle = ThreadedProcessHandle;

    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        self.runner.max_timeout()
    }

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        self.spawn_inner(spec, None, None, None)
    }

    fn spawn_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<Self::Handle, ProcessError> {
        self.spawn_inner(spec, None, Some(timeout), None)
    }

    fn spawn_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<Self::Handle, ProcessError> {
        self.spawn_inner(spec, None, Some(timeout), Some(budget_ms))
    }

    fn spawn_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        self.spawn_inner(spec, None, timeout, budget_ms).map_err(ProcessFailure::from_error)
    }

    fn spawn_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        self.spawn_inner(spec, Some(env_policy), timeout, budget_ms)
            .map_err(ProcessFailure::from_error)
    }
}

fn dispatch_runner_with_optional_env_policy<R: ProcessRunner>(
    runner: &mut R,
    spec: &CommandSpec,
    env_policy: Option<&ChildEnvPolicy>,
    timeout: Option<CliTimeoutSecs>,
    budget_ms: Option<u64>,
    cancelled: Option<&AtomicBool>,
) -> Result<Option<ProcessOutput>, ProcessFailure> {
    if let Some(policy) = env_policy {
        runner.run_with_env_policy(spec, policy, timeout, budget_ms, cancelled)
    } else {
        runner.run_with_stop_handle(spec, timeout, budget_ms, cancelled)
    }
}

fn remaining_budget_ms<Clk: ClockPort>(
    started_at: MonotonicInstant,
    clock: &Clk,
    budget_ms: u64,
) -> u64 {
    let elapsed_ms = clock.now().saturating_duration_since(started_at);
    budget_ms.saturating_sub(elapsed_ms)
}

fn shortest_cli_limit(
    timeout: Option<CliTimeoutSecs>,
    ceiling: Option<CliTimeoutSecs>,
    budget_ms: Option<u64>,
) -> Option<(CliTimeoutSecs, u64)> {
    let effective_timeout = match (timeout, ceiling) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let effective_budget_ms = match (effective_timeout.map(CliTimeoutSecs::as_millis), budget_ms) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    effective_budget_ms.map(|ms| (effective_timeout.unwrap_or(CliTimeoutSecs::DEFAULT), ms))
}

impl<R: ProcessRunner + Clone + Send + 'static, C: ClockPort + Clone + Send + 'static>
    ThreadedProcessSpawner<R, C>
{
    #[cfg(test)]
    pub(crate) fn spawn_with_join_signal(
        &mut self,
        spec: &CommandSpec,
        env_policy: Option<&ChildEnvPolicy>,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        join_done_tx: mpsc::SyncSender<()>,
    ) -> Result<ThreadedProcessHandle, ProcessError> {
        self.spawn_inner_with_join_signal(spec, env_policy, timeout, budget_ms, Some(join_done_tx))
    }

    fn spawn_inner(
        &mut self,
        spec: &CommandSpec,
        env_policy: Option<&ChildEnvPolicy>,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<ThreadedProcessHandle, ProcessError> {
        self.spawn_inner_with_join_signal(
            spec,
            env_policy,
            timeout,
            budget_ms,
            #[cfg(test)]
            None,
        )
    }

    fn spawn_inner_with_join_signal(
        &mut self,
        spec: &CommandSpec,
        env_policy: Option<&ChildEnvPolicy>,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        #[cfg(test)] join_done_tx: Option<mpsc::SyncSender<()>>,
    ) -> Result<ThreadedProcessHandle, ProcessError> {
        self.spawn_inner_with_thread_spawner(
            spec,
            env_policy,
            timeout,
            budget_ms,
            #[cfg(test)]
            join_done_tx,
            &mut |task| thread::Builder::new().spawn(task),
        )
    }

    fn spawn_inner_with_thread_spawner(
        &mut self,
        spec: &CommandSpec,
        env_policy: Option<&ChildEnvPolicy>,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        #[cfg(test)] join_done_tx: Option<mpsc::SyncSender<()>>,
        spawn_thread: &mut dyn FnMut(
            Box<dyn FnOnce() + Send + 'static>,
        ) -> io::Result<thread::JoinHandle<()>>,
    ) -> Result<ThreadedProcessHandle, ProcessError> {
        let started_at = self.clock.now();
        let worker_clock = self.clock.clone();
        let effective_limit = shortest_cli_limit(timeout, self.runner.max_timeout(), budget_ms);
        let mut runner = self.runner.prepare_threaded(spec);
        let owned_spec = spec.clone();
        let owned_env_policy = env_policy.cloned();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_worker = Arc::clone(&cancelled);
        let (tx, rx) = mpsc::sync_channel::<RunEnd>(1);
        let resource = RunResource::default();
        let resource_of_thread = Arc::clone(&resource);
        let (handle_tx, handle_rx) = mpsc::sync_channel::<thread::JoinHandle<()>>(1);
        let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);

        let _reaper = spawn_thread(Box::new(move || {
            reap_joined_worker_with_signal(
                &handle_rx,
                &exited_tx,
                #[cfg(test)]
                join_done_tx,
            );
        }))
        .map_err(|err| ProcessError::SpawnFailed {
            program: spec.program.as_str().to_owned(),
            detail: err.to_string(),
        })?;

        let worker_handle = spawn_thread(Box::new(move || {
            let _resource = resource_of_thread;
            if cancelled_worker.load(AtomicOrdering::Acquire) {
                drop(tx.send(RunEnd::of_call(Ok(None))));
                return;
            }
            let call_result = match effective_limit {
                Some((limit, limit_ms)) => {
                    let remaining_ms = remaining_budget_ms(started_at, &worker_clock, limit_ms);
                    if remaining_ms == 0 {
                        Err(ProcessFailure::from_error(ProcessError::TimedOut { timeout: limit }))
                    } else {
                        dispatch_runner_with_optional_env_policy(
                            &mut runner,
                            &owned_spec,
                            owned_env_policy.as_ref(),
                            Some(limit),
                            Some(remaining_ms),
                            Some(&cancelled_worker),
                        )
                    }
                }
                None => dispatch_runner_with_optional_env_policy(
                    &mut runner,
                    &owned_spec,
                    owned_env_policy.as_ref(),
                    None,
                    None,
                    Some(&cancelled_worker),
                ),
            };
            let mut end = RunEnd::of_call(call_result);
            if cancelled_worker.load(AtomicOrdering::Acquire) {
                end = end.without_result();
            }
            drop(tx.send(end));
        }))
        .map_err(|err| ProcessError::SpawnFailed {
            program: spec.program.as_str().to_owned(),
            detail: err.to_string(),
        })?;
        drop(handle_tx.send(worker_handle));

        Ok(ThreadedProcessHandle {
            receiver: Some(rx),
            state: ThreadedStopState::Running(resource),
            exited_rx,
            cancelled,
        })
    }
}

#[cfg(test)]
#[path = "../tests/unit/runner.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/runner.rs"]
mod proptests;
