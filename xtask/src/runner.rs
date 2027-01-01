//! Subprocess runner and workspace Cargo / docs / deny / RTI command drivers.

use std::collections::{BTreeMap, BTreeSet, hash_map::RandomState};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::hash::BuildHasher;
use std::io::{self, Read, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::ci_telemetry::{
    CI_TELEMETRY_DIR_ENV, CiTelemetryRecorder, combine_primary_and_telemetry,
    is_junit_enabled_profile, nextest_junit_path,
};
use crate::coverage;
use crate::domain::{GATE_REJECTED_EXIT_CODE, GateKind};

/// Outcome of a single gate subprocess whose exit code distinguishes candidate
/// rejection (`GateStepOutcome::Rejected`) from infrastructure/tool failures (`Err`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GateStepOutcome {
    Passed,
    Rejected,
}

impl GateStepOutcome {
    pub(crate) fn into_exit_code(self) -> ExitCode {
        match self {
            Self::Passed => ExitCode::SUCCESS,
            Self::Rejected => ExitCode::from(GATE_REJECTED_EXIT_CODE),
        }
    }
}

type StatusRunner<'a> =
    &'a mut dyn FnMut(&Path, GateKind, &str, &[&str], &[(&str, String)]) -> Result<(), String>;
type GateStatusRunner<'a> = &'a mut dyn FnMut(
    &Path,
    GateKind,
    &str,
    &[&str],
    &[(&str, String)],
) -> Result<GateStepOutcome, String>;
type ProcessSignal<'a> = &'a mut dyn FnMut(&str, &[u32]) -> Result<(), String>;

const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(10);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);
const HELPER_TIMEOUT: Duration = Duration::from_secs(5);
const REAP_TIMEOUT: Duration = Duration::from_secs(5);
const PROCESS_SCAN_LIMIT: usize = 4;
const OUTPUT_TAIL_BYTES: usize = 65_536;
pub(crate) const TIMEOUT_PREFIX: &str = "time limit reached: ";

trait ChildProcess {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>>;
    fn kill_and_reap(&mut self) -> Result<(), String>;
}

#[derive(Clone, Copy)]
enum Cleanup {
    Tree,
    Direct,
}

struct ManagedChild {
    child: Child,
    cleanup: Cleanup,
}

impl ChildProcess for ManagedChild {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    fn kill_and_reap(&mut self) -> Result<(), String> {
        let scan_result = match self.cleanup {
            Cleanup::Tree => terminate_descendants(
                self.child.id(),
                &mut || run_system_helper("/bin/ps", ["-ax", "-o", "pid=", "-o", "ppid="]),
                &mut signal_processes,
            ),
            Cleanup::Direct => Ok(()),
        };
        drop(self.child.kill());
        let reap_result = confirm_reaped(REAP_TIMEOUT, &mut || self.try_wait());
        merge_cleanup_results(scan_result, reap_result)
    }
}

fn signal_processes(signal: &str, pids: &[u32]) -> Result<(), String> {
    let args = ["-s".to_owned(), signal.to_owned(), "--".to_owned()];
    run_system_helper("/bin/kill", args.into_iter().chain(pids.iter().map(u32::to_string)))
        .and_then(|output| check_signals(&output))
}

fn check_signals(output: &Output) -> Result<(), String> {
    // A process can exit between the snapshot and the signal.
    let text = String::from_utf8_lossy(&output.stderr);
    match text.lines().find(|line| !line.ends_with("No such process")) {
        None if output.status.success() || (!text.is_empty() && output.status.code().is_some()) => {
            Ok(())
        }
        Some("") => Err("/bin/kill failed: empty stderr line".to_owned()),
        Some(line) => Err(format!("/bin/kill failed: {line}")),
        None => Err(format!("/bin/kill failed: {}", output.status)),
    }
}

fn run_system_helper(
    program: &str,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> Result<Output, String> {
    // A failed helper must never start more helpers during its own cleanup.
    NullStdinCommand::new(program, GateKind::LocalHelper)
        .env("LC_ALL", "C")
        .args(args)
        .run_captured(program, HELPER_TIMEOUT, Cleanup::Direct)
}

fn terminate_descendants(
    root: u32,
    snapshot: &mut dyn FnMut() -> Result<Output, String>,
    signal: ProcessSignal<'_>,
) -> Result<(), String> {
    let mut tree = vec![root];
    let mut seen = BTreeSet::from([root]);
    // Freeze newly found processes so they cannot fork between later scans and KILL.
    let mut errors: Vec<_> = signal("STOP", &tree).err().into_iter().collect();
    for scan in 1..=PROCESS_SCAN_LIMIT {
        let table = match snapshot().and_then(|table| {
            if table.status.success() {
                Ok(table)
            } else {
                Err(format!("exited with {}", table.status))
            }
        }) {
            Ok(table) => table,
            Err(err) => {
                errors.push(format!("/bin/ps failed: {err}"));
                break;
            }
        };
        let first_new = tree.len();
        let mut children = BTreeMap::<u32, Vec<u32>>::new();
        for (pid, parent) in
            String::from_utf8_lossy(&table.stdout).lines().filter_map(parse_process_row)
        {
            children.entry(parent).or_default().push(pid);
        }
        let mut index = 0;
        while let Some(&pid) = tree.get(index) {
            tree.extend(children.remove(&pid).into_iter().flatten().filter(|id| seen.insert(*id)));
            index += 1;
        }
        let new = &tree[first_new..];
        if new.is_empty() {
            break;
        }
        errors.extend(signal("STOP", new).err());
        if scan == PROCESS_SCAN_LIMIT {
            errors.push(format!("process tree still growing after {PROCESS_SCAN_LIMIT} scans"));
        }
    }
    if tree.len() > 1 {
        errors.extend(signal("KILL", &tree[1..]).err());
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!("Descendant processes may still be running.\n{}", errors.join("\n")))
    }
}

fn parse_process_row(line: &str) -> Option<(u32, u32)> {
    let mut fields = line.split_ascii_whitespace();
    let pid = fields.next()?.parse::<NonZeroU32>().ok()?;
    let parent = fields.next()?.parse().ok()?;
    Some((pid.get(), parent))
}

fn format_timeout(timeout: Duration) -> String {
    if timeout.subsec_nanos() == 0 {
        format!("{}s", timeout.as_secs())
    } else {
        format!("{}ms", timeout.as_millis())
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "centralized xtask subprocess timeout waiter uses wall-clock Instant and short poll sleep"
)]
fn poll_until<T>(
    timeout: Duration,
    poll_interval: Duration,
    poll: &mut dyn FnMut() -> Option<T>,
) -> Option<T> {
    let start = Instant::now();
    loop {
        if let Some(result) = poll() {
            return Some(result);
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return None;
        }
        thread::sleep(remaining.min(poll_interval));
    }
}

fn confirm_reaped(
    timeout: Duration,
    try_wait: &mut dyn FnMut() -> io::Result<Option<ExitStatus>>,
) -> Result<(), String> {
    match poll_until(timeout, DEFAULT_POLL_INTERVAL, &mut || try_wait().transpose()) {
        Some(Ok(_)) => Ok(()),
        Some(Err(err)) => Err(format!("Child process may still be running. Wait failed: {err}")),
        None => Err(format!(
            "Child process may still be running. Wait exceeded {}.",
            format_timeout(timeout)
        )),
    }
}

fn merge_cleanup_results(
    scan_result: Result<(), String>,
    reap_result: Result<(), String>,
) -> Result<(), String> {
    match (scan_result, reap_result) {
        (Err(scan_error), Err(reap_error)) => Err(format!("{scan_error}\n{reap_error}")),
        (scan_result, reap_result) => scan_result.and(reap_result),
    }
}

fn wait_child_with_timeout_inner(
    child: &mut dyn ChildProcess,
    program_label: &str,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<ExitStatus, String> {
    let (mut error, timed_out) =
        match poll_until(timeout, poll_interval, &mut || child.try_wait().transpose()) {
            Some(Ok(status)) => return Ok(status),
            Some(Err(err)) => (format!("failed while waiting for `{program_label}`: {err}"), false),
            None => (
                format!(
                    "{TIMEOUT_PREFIX}`{program_label}` did not end within {}",
                    format_timeout(timeout)
                ),
                true,
            ),
        };
    match child.kill_and_reap() {
        Ok(()) if timed_out => error.push_str(" and was terminated"),
        Ok(()) => (),
        Err(cleanup_error) => {
            error.push('\n');
            error.push_str(&cleanup_error);
        }
    }
    Err(error)
}

type EndMarker = [u8; 8];

fn end_marker() -> EndMarker {
    RandomState::new().hash_one(()).to_ne_bytes()
}

struct CapturedStream {
    bytes: Arc<Mutex<Vec<u8>>>,
    reached_marker: Arc<AtomicBool>,
}

impl CapturedStream {
    fn start(mut reader: io::PipeReader, marker: EndMarker, reading: mpsc::Sender<()>) -> Self {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let buffer = Arc::downgrade(&bytes);
        let reached_marker = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&reached_marker);
        thread::spawn(move || {
            done.store(read_pipe(&mut reader, &buffer, marker), Ordering::Release);
            drop(reading);
        });
        Self { bytes, reached_marker }
    }

    fn finish(self) -> (Vec<u8>, bool) {
        let complete = self.reached_marker.load(Ordering::Acquire);
        let bytes = std::mem::take(&mut *self.bytes.lock().unwrap_or_else(PoisonError::into_inner));
        (bytes, complete)
    }
}

fn read_pipe(reader: &mut dyn Read, buffer: &Weak<Mutex<Vec<u8>>>, marker: EndMarker) -> bool {
    let mut chunk = [0; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return false,
            Ok(len) => {
                let Some(bytes) = buffer.upgrade() else { return false };
                let mut bytes = bytes.lock().unwrap_or_else(PoisonError::into_inner);
                // Check new bytes and the previous suffix where a split marker may start.
                let start = bytes.len().saturating_sub(marker.len());
                bytes.extend_from_slice(&chunk[..len]);
                if let Some(offset) = bytes[start..].windows(marker.len()).position(|w| w == marker)
                {
                    bytes.truncate(start + offset);
                    return true;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => (),
            Err(_) => return false,
        }
    }
}

fn output_tail(bytes: &[u8]) -> String {
    let text = crate::merge_pr::redact_urls_in_text(&String::from_utf8_lossy(bytes));
    text[text.ceil_char_boundary(text.len().saturating_sub(OUTPUT_TAIL_BYTES))..].to_owned()
}

fn capture_pipe() -> io::Result<(io::PipeReader, io::PipeWriter, io::PipeWriter)> {
    io::pipe().and_then(|(reader, writer)| writer.try_clone().map(|child| (reader, writer, child)))
}

fn spawn_captured(
    mut command: Command,
    marker: EndMarker,
    reading: mpsc::Sender<()>,
) -> io::Result<(Child, [CapturedStream; 2], [io::PipeWriter; 2])> {
    capture_pipe().and_then(|stdout| capture_pipe().map(|stderr| (stdout, stderr))).and_then(
        |((stdout, stdout_writer, child_stdout), (stderr, stderr_writer, child_stderr))| {
            let child = command.stdout(child_stdout).stderr(child_stderr).spawn()?;
            Ok((
                child,
                [
                    CapturedStream::start(stdout, marker, reading.clone()),
                    CapturedStream::start(stderr, marker, reading),
                ],
                [stdout_writer, stderr_writer],
            ))
        },
    )
}

fn finish_capture(
    streams: [CapturedStream; 2],
    readers: &mpsc::Receiver<()>,
    timeout: Duration,
) -> [(Vec<u8>, bool); 2] {
    // The channel disconnects when both readers finish. Each records whether it saw the marker.
    let _ = readers.recv_timeout(timeout);
    streams.map(CapturedStream::finish)
}

fn captured_output(
    label: &str,
    status: Result<ExitStatus, String>,
    [(stdout, stdout_complete), (stderr, stderr_complete)]: [(Vec<u8>, bool); 2],
) -> Result<Output, String> {
    let complete = stdout_complete & stderr_complete;
    let mut error = match status {
        Ok(status) if complete => return Ok(Output { status, stdout, stderr }),
        Ok(status) => format!("`{label}` exited with {status}"),
        Err(err) => err,
    };
    if !complete {
        error = format!("{error}\n`{label}` output could not be read in full");
    }
    Err(format!("{error}\nstdout:\n{}\nstderr:\n{}", output_tail(&stdout), output_tail(&stderr)))
}

/// Centralized subprocess builder that unconditionally gives no input
/// (`Stdio::null()`) and enforces a bounded [`GateKind`] wall-clock timeout.
pub(crate) struct NullStdinCommand {
    program: OsString,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    envs: Vec<(OsString, Option<OsString>)>,
    gate: GateKind,
    suppress_stdio: bool,
}

impl NullStdinCommand {
    /// Start a new subprocess command bound to `gate`'s timeout policy.
    #[must_use]
    pub(crate) fn new(program: impl AsRef<OsStr>, gate: GateKind) -> Self {
        Self {
            program: program.as_ref().to_os_string(),
            args: Vec::new(),
            cwd: None,
            envs: Vec::new(),
            gate,
            suppress_stdio: false,
        }
    }

    /// Set the working directory for the subprocess.
    #[must_use]
    pub(crate) fn current_dir(mut self, dir: &Path) -> Self {
        self.cwd = Some(dir.to_path_buf());
        self
    }

    /// Append a single command-line argument.
    #[must_use]
    pub(crate) fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    /// Append multiple command-line arguments.
    #[must_use]
    pub(crate) fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for arg in args {
            self.args.push(arg.as_ref().to_os_string());
        }
        self
    }

    /// Set an environment variable for the subprocess.
    #[must_use]
    pub(crate) fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.envs.push((key.as_ref().to_os_string(), Some(value.as_ref().to_os_string())));
        self
    }

    /// Remove a variable inherited from the caller for this child only.
    #[must_use]
    pub(crate) fn env_remove(mut self, key: &str) -> Self {
        self.envs.push((key.into(), None));
        self
    }

    /// Redirect stdout and stderr to [`Stdio::null`] instead of inheriting them.
    #[must_use]
    pub(crate) fn suppress_stdio(mut self) -> Self {
        self.suppress_stdio = true;
        self
    }

    #[must_use]
    fn display_label(&self) -> String {
        let program = self.program.to_string_lossy();
        if self.args.is_empty() {
            program.into_owned()
        } else {
            let args: Vec<String> = self
                .args
                .iter()
                .map(|arg| crate::merge_pr::redact_remote_url(&arg.to_string_lossy()))
                .collect();
            format!("{program} {}", args.join(" "))
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "centralized xtask subprocess boundary forcing Stdio::null() stdin and bounded timeouts"
    )]
    fn build_command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args).stdin(Stdio::null());
        if let Some(dir) = &self.cwd {
            command.current_dir(dir);
        }
        // Git hooks can export repository paths that override the child's working directory.
        // Clear those paths before applying any explicit environment overrides.
        for key in [
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_COMMON_DIR",
            "GIT_CONFIG",
            "GIT_DIR",
            "GIT_GRAFT_FILE",
            "GIT_IMPLICIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_QUARANTINE_PATH",
            "GIT_REFERENCE_BACKEND",
            "GIT_SHALLOW_FILE",
            "GIT_WORK_TREE",
            // Prevent nested test or cargo subprocesses from writing into an outer CI telemetry dir.
            CI_TELEMETRY_DIR_ENV,
        ] {
            command.env_remove(key);
        }
        for (key, value) in &self.envs {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        command
    }

    /// Spawn the command with `Stdio::null()` stdin, wait up to `gate.timeout()`,
    /// and return its [`ExitStatus`].
    pub(crate) fn run_status(self, spawn_context: &str) -> Result<ExitStatus, String> {
        let timeout = self.gate.timeout().as_duration();
        self.run_status_with_timeout(spawn_context, timeout)
    }

    /// Spawn the command with `Stdio::null()` stdin, wait up to `timeout`,
    /// killing and reaping the child if it exceeds `timeout`.
    pub(crate) fn run_status_with_timeout(
        self,
        spawn_context: &str,
        timeout: Duration,
    ) -> Result<ExitStatus, String> {
        let label = self.display_label();
        let mut command = self.build_command();
        if self.suppress_stdio {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
        let child = command.spawn().map_err(|err| format!("{spawn_context}: {err}"))?;
        let mut child = ManagedChild { child, cleanup: Cleanup::Tree };
        wait_child_with_timeout_inner(&mut child, &label, timeout, DEFAULT_POLL_INTERVAL)
    }

    /// Spawn the command with `Stdio::null()` stdin and piped stdout/stderr,
    /// wait up to `gate.timeout()`, and return its complete captured [`Output`].
    pub(crate) fn run_output(self, spawn_context: &str) -> Result<Output, String> {
        let timeout = self.gate.timeout().as_duration();
        self.run_output_with_timeout(spawn_context, timeout)
    }

    /// Spawn the command with `Stdio::null()` stdin and piped stdout/stderr,
    /// wait up to `timeout`, killing and reaping the child if it exceeds `timeout`.
    /// Return an error if either stream cannot be read in full.
    pub(crate) fn run_output_with_timeout(
        self,
        spawn_context: &str,
        timeout: Duration,
    ) -> Result<Output, String> {
        self.run_captured(spawn_context, timeout, Cleanup::Tree)
    }

    fn run_captured(
        self,
        spawn_context: &str,
        timeout: Duration,
        cleanup: Cleanup,
    ) -> Result<Output, String> {
        let label = self.display_label();
        let marker = end_marker();
        let (reading, readers) = mpsc::channel();
        let (child, streams, writers) = spawn_captured(self.build_command(), marker, reading)
            .map_err(|err| format!("{spawn_context}: {err}"))?;
        let mut child = ManagedChild { child, cleanup };
        let status =
            wait_child_with_timeout_inner(&mut child, &label, timeout, DEFAULT_POLL_INTERVAL);
        for mut writer in writers {
            // A surviving process can hold the pipe open. The marker fits in one
            // atomic pipe write, which can block if the pipe is full.
            thread::spawn(move || drop(writer.write_all(&marker)));
        }
        captured_output(&label, status, finish_capture(streams, &readers, CAPTURE_TIMEOUT))
    }
}

fn resolve_rti_mutants_bin(repo_root: &Path, override_value: Option<String>) -> Option<String> {
    if let Some(value) = override_value.filter(|value| !value.trim().is_empty()) {
        return Some(value);
    }
    let parent = repo_root.parent()?;
    for profile in ["release", "debug"] {
        let candidate =
            parent.join("verus-mutants/target").join(profile).join("cargo-verus-mutants");
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

pub(crate) fn rti_env_vars_with(
    toolchain_override: Option<String>,
    mutants_bin: Option<String>,
) -> Vec<(&'static str, String)> {
    // Out-of-line `#[path = "../tests/property/<mod>.rs"]` modules make
    // `proptest`'s default `SourceParallel` failure persistence resolve
    // `proptest-regressions/../tests/property/<mod>.txt`, writing files into
    // `tests/property/` whenever a property test kills a mutant and causing
    // `rti`'s workspace watcher to abort as superseded.
    //
    // Also default `RTI_COVERAGE_TOOLCHAIN` to the workspace's pinned nightly
    // coverage toolchain (`>= 1.100.1` MSRV) so `rti`'s instrumented build does
    // not fall back to an older host nightly rejected by `rust-version`.
    let coverage_toolchain = toolchain_override
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| coverage::DEFAULT_COVERAGE_TOOLCHAIN.to_owned());
    let mut envs = vec![
        ("PROPTEST_DISABLE_FAILURE_PERSISTENCE", "1".to_owned()),
        ("RTI_COVERAGE_TOOLCHAIN", coverage_toolchain),
    ];
    if let Some(bin) = mutants_bin.filter(|value| !value.trim().is_empty()) {
        envs.push(("RTI_MUTANTS", bin));
    }
    envs
}

pub(crate) fn rti_env_vars(repo_root: &Path) -> Vec<(&'static str, String)> {
    let toolchain_override = env::var("RTI_COVERAGE_TOOLCHAIN").ok();
    let mutants_bin = resolve_rti_mutants_bin(repo_root, env::var("RTI_MUTANTS").ok());
    rti_env_vars_with(toolchain_override, mutants_bin)
}

pub(crate) fn rti_bin() -> String {
    env::var("RTI_BIN").unwrap_or_else(|_| "rti".to_owned())
}

pub(crate) fn run_rti(
    repo_root: &Path,
    all_functions: bool,
    extra_args: &[String],
) -> Result<ExitCode, String> {
    let rti_bin = rti_bin();
    let envs = rti_env_vars(repo_root);
    run_rti_with(repo_root, all_functions, extra_args, &rti_bin, &envs, &mut |r, g, p, a, e| {
        run_gate_status(r, g, p, a, e, 1)
    })
    .map(GateStepOutcome::into_exit_code)
}

fn run_rti_with(
    repo_root: &Path,
    all_functions: bool,
    extra_args: &[String],
    rti_bin: &str,
    envs: &[(&str, String)],
    runner: GateStatusRunner<'_>,
) -> Result<GateStepOutcome, String> {
    let extra: Vec<_> = extra_args.iter().map(String::as_str).collect();
    let args = rti_args(all_functions, &extra);
    runner(repo_root, GateKind::Mutation, rti_bin, &args, envs)
}

pub(crate) fn rti_args<'a>(all_functions: bool, extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = Vec::new();
    if !extra.contains(&"--fast") {
        args.extend(["--coverage", "--mutate"]);
    }
    if all_functions {
        args.push("--all-functions");
    }
    args.extend_from_slice(extra);
    args
}

pub(crate) fn run_status(
    repo_root: &Path,
    gate: GateKind,
    program: &str,
    args: &[&str],
    envs: &[(&str, String)],
) -> Result<(), String> {
    run_status_with_timeout(repo_root, program, args, envs, gate.timeout().as_duration())
}

fn run_status_raw(
    repo_root: &Path,
    program: &str,
    args: &[&str],
    envs: &[(&str, String)],
    timeout: Duration,
) -> Result<ExitStatus, String> {
    let mut command =
        NullStdinCommand::new(program, GateKind::LocalHelper).current_dir(repo_root).args(args);
    for (k, v) in envs {
        command = command.env(k, v);
    }
    command.run_status_with_timeout(&format!("failed to spawn `{program}`"), timeout)
}

fn classify_child_exit_status(
    program: &str,
    args: &[&str],
    status: ExitStatus,
    rejected_code: i32,
) -> Result<GateStepOutcome, String> {
    if status.success() {
        return Ok(GateStepOutcome::Passed);
    }
    let detail = format!("`{program} {}` exited with {status}", args.join(" "));
    if status.code() == Some(rejected_code) {
        eprintln!("xtask error: {detail}");
        return Ok(GateStepOutcome::Rejected);
    }
    Err(detail)
}

fn run_gate_status(
    repo_root: &Path,
    gate: GateKind,
    program: &str,
    args: &[&str],
    envs: &[(&str, String)],
    rejected_code: i32,
) -> Result<GateStepOutcome, String> {
    let status = run_status_raw(repo_root, program, args, envs, gate.timeout().as_duration())?;
    classify_child_exit_status(program, args, status, rejected_code)
}

/// Closed classification of a Cargo JSON error diagnostic for `cargo xtask check`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CargoDiagnosticClass {
    /// Sysroot or crate-metadata toolchain failure (`E0463` sysroot crate, `E0514`, `E0786`).
    ToolchainFatal,
    /// Source-attributed compiler error with a validated source span.
    SourceError,
    /// Unattributed linker/IO/disk-full error or error without a valid source span.
    Unattributed,
}

#[derive(serde::Deserialize)]
struct CargoJsonLine {
    #[serde(default)]
    reason: String,
    #[serde(default)]
    message: Option<CargoCompilerMessage>,
}

#[derive(serde::Deserialize)]
struct CargoDiagnosticCode {
    #[serde(default)]
    code: String,
}

#[derive(serde::Deserialize)]
struct CargoDiagnosticSpan {
    #[serde(default)]
    file_name: String,
    #[serde(default)]
    line_start: usize,
}

impl CargoDiagnosticSpan {
    fn is_valid_source_span(&self) -> bool {
        !self.file_name.trim().is_empty() && self.line_start > 0
    }
}

#[derive(serde::Deserialize)]
struct CargoCompilerMessage {
    #[serde(default)]
    level: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    code: Option<CargoDiagnosticCode>,
    #[serde(default)]
    spans: Vec<serde_json::Value>,
    #[serde(default)]
    rendered: Option<String>,
}

fn is_toolchain_fatal_error(msg: &CargoCompilerMessage) -> bool {
    match msg.code.as_ref().map(|code| code.code.as_str()) {
        Some("E0514" | "E0786") => true,
        Some("E0463") => ["`std`", "`core`", "`alloc`", "`proc_macro`", "`test`"]
            .iter()
            .any(|sysroot| msg.message.contains(sysroot)),
        _ => false,
    }
}

fn has_valid_source_span(msg: &CargoCompilerMessage) -> bool {
    msg.spans.iter().any(|raw| {
        serde_json::from_value::<CargoDiagnosticSpan>(raw.clone())
            .is_ok_and(|span| span.is_valid_source_span())
    })
}

fn classify_cargo_error_message(msg: &CargoCompilerMessage) -> CargoDiagnosticClass {
    if is_toolchain_fatal_error(msg) {
        CargoDiagnosticClass::ToolchainFatal
    } else if has_valid_source_span(msg) {
        CargoDiagnosticClass::SourceError
    } else {
        CargoDiagnosticClass::Unattributed
    }
}

pub(crate) fn extract_cargo_compiler_diagnostics(
    stdout: &[u8],
) -> Vec<(CargoDiagnosticClass, String)> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|line| {
            let parsed: CargoJsonLine = serde_json::from_str(line).ok()?;
            let msg = parsed.message?;
            if parsed.reason == "compiler-message" && msg.level == "error" {
                let class = classify_cargo_error_message(&msg);
                Some((class, msg.rendered.unwrap_or_default()))
            } else {
                None
            }
        })
        .collect()
}

pub(crate) fn extract_cargo_rendered_messages(stdout: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|line| {
            let parsed: CargoJsonLine = serde_json::from_str(line).ok()?;
            if parsed.reason == "compiler-message" {
                parsed.message.and_then(|msg| msg.rendered)
            } else {
                None
            }
        })
        .collect()
}

fn classify_cargo_check_output(
    program: &str,
    args: &[&str],
    output: &Output,
) -> Result<GateStepOutcome, String> {
    if output.status.success() {
        for rendered in extract_cargo_rendered_messages(&output.stdout) {
            eprint!("{rendered}");
        }
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        return Ok(GateStepOutcome::Passed);
    }
    let detail = format!("`{program} {}` exited with {}", args.join(" "), output.status);
    let diagnostics = extract_cargo_compiler_diagnostics(&output.stdout);
    for (_, rendered) in &diagnostics {
        eprint!("{rendered}");
    }
    let has_toolchain_fatal =
        diagnostics.iter().any(|(class, _)| *class == CargoDiagnosticClass::ToolchainFatal);
    let has_source_error =
        diagnostics.iter().any(|(class, _)| *class == CargoDiagnosticClass::SourceError);
    if output.status.code() == Some(101) && !has_toolchain_fatal && has_source_error {
        eprintln!("xtask error: {detail}");
        return Ok(GateStepOutcome::Rejected);
    }
    let rendered_joined = diagnostics
        .iter()
        .map(|(_, rendered)| rendered.trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let trimmed = stderr.trim();
    match (trimmed.is_empty(), rendered_joined.is_empty()) {
        (true, true) => Err(detail),
        (false, true) => Err(format!("{detail}: {trimmed}")),
        (true, false) => Err(format!("{detail}: {rendered_joined}")),
        (false, false) => Err(format!("{detail}: {trimmed}\n{rendered_joined}")),
    }
}

fn run_cargo_check_status(
    repo_root: &Path,
    gate: GateKind,
    program: &str,
    args: &[&str],
    envs: &[(&str, String)],
) -> Result<GateStepOutcome, String> {
    let mut command =
        NullStdinCommand::new(program, GateKind::LocalHelper).current_dir(repo_root).args(args);
    for (k, v) in envs {
        command = command.env(k, v);
    }
    let output = command.run_output_with_timeout(
        &format!("failed to spawn `{program}`"),
        gate.timeout().as_duration(),
    )?;
    classify_cargo_check_output(program, args, &output)
}

pub(crate) fn run_status_with_timeout(
    repo_root: &Path,
    program: &str,
    args: &[&str],
    envs: &[(&str, String)],
    timeout: Duration,
) -> Result<(), String> {
    let status = run_status_raw(repo_root, program, args, envs, timeout)?;
    if !status.success() {
        return Err(format!("`{program} {}` exited with {status}", args.join(" ")));
    }
    Ok(())
}

pub(crate) const UNIFIED_CHECK_FEATURES: &[&str] = &["proptest", "serde", "schemars", "routing"];
pub(crate) const ISOLATED_LIB_CHECK_FEATURES: &[&str] = &["serde", "schemars", "routing"];

pub(crate) fn run_check(repo_root: &Path) -> Result<ExitCode, String> {
    run_check_with(repo_root, &mut run_cargo_check_status).map(GateStepOutcome::into_exit_code)
}

fn run_check_with(
    repo_root: &Path,
    runner: GateStatusRunner<'_>,
) -> Result<GateStepOutcome, String> {
    if runner(
        repo_root,
        GateKind::Check,
        "cargo",
        &["check", "--workspace", "--all-targets", "--message-format=json"],
        &[],
    )? == GateStepOutcome::Rejected
    {
        return Ok(GateStepOutcome::Rejected);
    }
    let unified_features = discover_unified_check_features(repo_root)?;
    if !unified_features.is_empty() {
        let joined = unified_features.join(",");
        if runner(
            repo_root,
            GateKind::Check,
            "cargo",
            &[
                "check",
                "--workspace",
                "--all-targets",
                "--message-format=json",
                "--features",
                &joined,
            ],
            &[],
        )? == GateStepOutcome::Rejected
        {
            return Ok(GateStepOutcome::Rejected);
        }
    }
    for (package, feature) in discover_isolated_lib_feature_checks(repo_root)? {
        if runner(
            repo_root,
            GateKind::Check,
            "cargo",
            &[
                "check",
                "-p",
                &package,
                "--lib",
                "--no-default-features",
                "--message-format=json",
                "--features",
                feature,
            ],
            &[],
        )? == GateStepOutcome::Rejected
        {
            return Ok(GateStepOutcome::Rejected);
        }
    }
    runner(
        repo_root,
        GateKind::Check,
        "cargo",
        &["check", "--manifest-path", "xtask/Cargo.toml", "--all-targets", "--message-format=json"],
        &[],
    )
}

/// Type-check each library with one optional feature at a time.
///
/// `cargo xtask ci` runs only this part of `check`: `lint` already type-checks
/// the default, unified, and `xtask` builds, and Clippy cannot reuse the
/// workspace artifacts that `cargo check` produces.
#[cfg(test)]
pub(crate) fn run_isolated_check(repo_root: &Path) -> Result<(), String> {
    run_isolated_check_recorded(repo_root, &mut CiTelemetryRecorder::disabled())
}

pub(crate) fn run_isolated_check_recorded(
    repo_root: &Path,
    telemetry: &mut CiTelemetryRecorder,
) -> Result<(), String> {
    run_isolated_check_with_telemetry(repo_root, &mut run_status, telemetry)
}

#[cfg(test)]
fn run_isolated_check_with(repo_root: &Path, runner: StatusRunner<'_>) -> Result<(), String> {
    run_isolated_check_with_telemetry(repo_root, runner, &mut CiTelemetryRecorder::disabled())
}

fn run_isolated_check_with_telemetry(
    repo_root: &Path,
    runner: StatusRunner<'_>,
    telemetry: &mut CiTelemetryRecorder,
) -> Result<(), String> {
    for (package, feature) in discover_isolated_lib_feature_checks(repo_root)? {
        let step_name = format!("isolated-check:{package}:{feature}");
        telemetry.record_step(step_name, Some("isolated-check"), Some(&package), |_| {
            runner(
                repo_root,
                GateKind::Check,
                "cargo",
                &["check", "-p", &package, "--lib", "--no-default-features", "--features", feature],
                &[],
            )
        })?;
    }
    Ok(())
}

pub(crate) fn discover_package_dirs(repo_root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut dirs = Vec::new();
    for root in ["crates", "apps"] {
        let dir = repo_root.join(root);
        if !dir.is_dir() {
            continue;
        }
        for entry in crate::read_dir_entries(&dir)? {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

fn read_manifest_file(manifest_path: &Path) -> Result<String, String> {
    fs::read_to_string(manifest_path)
        .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))
}

pub(crate) fn discover_isolated_lib_feature_checks(
    repo_root: &Path,
) -> Result<Vec<(String, &'static str)>, String> {
    let mut checks = Vec::new();
    for pkg_dir in discover_package_dirs(repo_root)? {
        let manifest_path = pkg_dir.join("Cargo.toml");
        if !manifest_path.is_file() || !pkg_dir.join("src/lib.rs").is_file() {
            continue;
        }
        let content = read_manifest_file(&manifest_path)?;
        checks.extend(collect_isolated_manifest_features(&content, ISOLATED_LIB_CHECK_FEATURES)?);
    }
    checks.sort();
    Ok(checks)
}

pub(crate) fn discover_isolated_schemars_test_packages(
    repo_root: &Path,
) -> Result<Vec<String>, String> {
    let mut packages = Vec::new();
    for pkg_dir in discover_package_dirs(repo_root)? {
        let manifest_path = pkg_dir.join("Cargo.toml");
        let has_schema_tests = pkg_dir.join("tests/integration/schema_tests.rs").is_file()
            || pkg_dir.join("tests/schema_tests.rs").is_file();
        if !manifest_path.is_file() || !has_schema_tests {
            continue;
        }
        let content = read_manifest_file(&manifest_path)?;
        let table = parse_manifest_table(&content)
            .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
        if table_has_feature(&table, "schemars") {
            let name = table_package_name(&table)
                .ok_or_else(|| format!("missing package name in `{}`", manifest_path.display()))?;
            packages.push(name);
        }
    }
    packages.sort();
    Ok(packages)
}

pub(crate) fn collect_isolated_manifest_features(
    cargo_toml: &str,
    feature_names: &[&'static str],
) -> Result<Vec<(String, &'static str)>, String> {
    let table = parse_manifest_table(cargo_toml)?;
    let matching: Vec<&'static str> = feature_names
        .iter()
        .copied()
        .filter(|&feature| table_has_feature(&table, feature))
        .collect();
    if matching.is_empty() {
        return Ok(Vec::new());
    }
    let name = table_package_name(&table)
        .ok_or_else(|| "missing package name in workspace manifest".to_owned())?;
    Ok(matching.into_iter().map(|feature| (name.clone(), feature)).collect())
}

pub(crate) fn discover_unified_check_features(repo_root: &Path) -> Result<Vec<String>, String> {
    let mut flags = Vec::new();
    for pkg_dir in discover_package_dirs(repo_root)? {
        let manifest_path = pkg_dir.join("Cargo.toml");
        if !manifest_path.is_file() {
            continue;
        }
        let content = read_manifest_file(&manifest_path)?;
        flags.extend(collect_manifest_feature_flags(&content, UNIFIED_CHECK_FEATURES)?);
    }
    flags.sort();
    Ok(flags)
}

pub(crate) fn collect_manifest_feature_flags(
    cargo_toml: &str,
    feature_names: &[&str],
) -> Result<Vec<String>, String> {
    let table = parse_manifest_table(cargo_toml)?;
    let matching: Vec<&str> = feature_names
        .iter()
        .copied()
        .filter(|&feature| table_has_feature(&table, feature))
        .collect();
    if matching.is_empty() {
        return Ok(Vec::new());
    }
    let name = table_package_name(&table)
        .ok_or_else(|| "missing package name in workspace manifest".to_owned())?;
    Ok(matching.into_iter().map(|feature| format!("{name}/{feature}")).collect())
}

pub(crate) fn run_fmt_check(repo_root: &Path) -> Result<(), String> {
    run_fmt_check_with(repo_root, &mut run_status)
}

fn run_fmt_check_with(repo_root: &Path, runner: StatusRunner<'_>) -> Result<(), String> {
    runner(repo_root, GateKind::FmtCheck, "cargo", &["fmt", "--all", "--", "--check"], &[])?;
    runner(
        repo_root,
        GateKind::FmtCheck,
        "cargo",
        &["fmt", "--manifest-path", "xtask/Cargo.toml", "--", "--check"],
        &[],
    )
}

pub(crate) fn plan_lint_invocations(unified_features: &[String]) -> Vec<Vec<String>> {
    let mut commands = vec![vec![
        "clippy".to_owned(),
        "--workspace".to_owned(),
        "--all-targets".to_owned(),
        "--".to_owned(),
        "-D".to_owned(),
        "warnings".to_owned(),
    ]];
    if !unified_features.is_empty() {
        let joined = unified_features.join(",");
        commands.push(vec![
            "clippy".to_owned(),
            "--workspace".to_owned(),
            "--all-targets".to_owned(),
            "--features".to_owned(),
            joined,
            "--".to_owned(),
            "-D".to_owned(),
            "warnings".to_owned(),
        ]);
    }
    commands.push(vec![
        "clippy".to_owned(),
        "--manifest-path".to_owned(),
        "xtask/Cargo.toml".to_owned(),
        "--all-targets".to_owned(),
        "--".to_owned(),
        "-D".to_owned(),
        "warnings".to_owned(),
    ]);
    commands
}

fn classify_lint_invocation(args: &[String]) -> (&'static str, Option<&'static str>) {
    if args.iter().any(|arg| arg == "xtask/Cargo.toml") {
        ("lint:xtask", Some("xtask"))
    } else if args.iter().any(|arg| arg == "--features") {
        ("lint:workspace-unified", None)
    } else {
        ("lint:workspace", None)
    }
}

#[cfg(test)]
pub(crate) fn run_lint(repo_root: &Path) -> Result<(), String> {
    run_lint_recorded(repo_root, &mut CiTelemetryRecorder::disabled())
}

pub(crate) fn run_lint_recorded(
    repo_root: &Path,
    telemetry: &mut CiTelemetryRecorder,
) -> Result<(), String> {
    run_lint_with_telemetry(repo_root, &mut run_status, telemetry)
}

#[cfg(test)]
fn run_lint_with(repo_root: &Path, runner: StatusRunner<'_>) -> Result<(), String> {
    run_lint_with_telemetry(repo_root, runner, &mut CiTelemetryRecorder::disabled())
}

fn run_lint_with_telemetry(
    repo_root: &Path,
    runner: StatusRunner<'_>,
    telemetry: &mut CiTelemetryRecorder,
) -> Result<(), String> {
    let unified_features = discover_unified_check_features(repo_root)?;
    for args in plan_lint_invocations(&unified_features) {
        let (step_name, crate_name) = classify_lint_invocation(&args);
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        telemetry.record_step(step_name, Some("lint"), crate_name, |_| {
            runner(repo_root, GateKind::Lint, "cargo", &arg_refs, &[])
        })?;
    }
    Ok(())
}

fn has_library_crates(repo_root: &Path) -> bool {
    let crates_dir = repo_root.join("crates");
    fs::read_dir(&crates_dir).is_ok_and(|entries| {
        entries.flatten().any(|entry| entry.path().join("src/lib.rs").is_file())
    })
}

/// Plan the test commands with one workspace test pass and one doctest pass.
///
/// The unified features are added to the default ones, and no code or test
/// depends on one being off, so the unified pass contains every default-feature
/// test. `lint` still type-checks the default-feature build, and `coverage` still
/// runs its tests except doctests. Schema tests also run with only `schemars`.
pub(crate) fn plan_test_invocations(
    unified_features: &[String],
    isolated_schemars_packages: &[String],
    has_libs: bool,
) -> Vec<Vec<String>> {
    let feature_args = if unified_features.is_empty() {
        Vec::new()
    } else {
        vec!["--features".to_owned(), unified_features.join(",")]
    };
    let mut workspace_tests = vec![
        "nextest".to_owned(),
        "run".to_owned(),
        "--workspace".to_owned(),
        "--all-targets".to_owned(),
    ];
    workspace_tests.extend(feature_args.iter().cloned());
    let mut commands = vec![workspace_tests];
    for package in isolated_schemars_packages {
        commands.push(vec![
            "nextest".to_owned(),
            "run".to_owned(),
            "-p".to_owned(),
            package.clone(),
            "--no-default-features".to_owned(),
            "--features".to_owned(),
            "schemars".to_owned(),
            "--test".to_owned(),
            "schema_tests".to_owned(),
        ]);
    }
    if has_libs {
        let mut doctests = vec!["test".to_owned(), "--workspace".to_owned(), "--doc".to_owned()];
        doctests.extend(feature_args);
        commands.push(doctests);
    }
    commands.push(vec![
        "nextest".to_owned(),
        "run".to_owned(),
        "--manifest-path".to_owned(),
        "xtask/Cargo.toml".to_owned(),
        "--config-file".to_owned(),
        "xtask/.config/nextest.toml".to_owned(),
    ]);
    commands
}

struct TestInvocationMeta {
    step_name: String,
    crate_name: Option<String>,
    junit_source: Option<(bool, String)>,
}

fn classify_test_invocation(args: &[String]) -> TestInvocationMeta {
    if args.first().map(String::as_str) == Some("test") {
        return TestInvocationMeta {
            step_name: "test:doctests".to_owned(),
            crate_name: None,
            junit_source: None,
        };
    }
    if args.iter().any(|arg| arg == "xtask/Cargo.toml") {
        return TestInvocationMeta {
            step_name: "test:xtask".to_owned(),
            crate_name: Some("xtask".to_owned()),
            junit_source: Some((true, "test-xtask".to_owned())),
        };
    }
    if let Some(pkg) = args.windows(2).find_map(|pair| (pair[0] == "-p").then_some(&pair[1])) {
        return TestInvocationMeta {
            step_name: format!("test:schemars:{pkg}"),
            crate_name: Some(pkg.clone()),
            junit_source: Some((false, format!("test-schemars-{pkg}"))),
        };
    }
    TestInvocationMeta {
        step_name: "test:workspace".to_owned(),
        crate_name: None,
        junit_source: Some((false, "test-workspace".to_owned())),
    }
}

#[cfg(test)]
pub(crate) fn run_test(repo_root: &Path) -> Result<(), String> {
    run_test_recorded(repo_root, &mut CiTelemetryRecorder::disabled())
}

pub(crate) fn run_test_recorded(
    repo_root: &Path,
    telemetry: &mut CiTelemetryRecorder,
) -> Result<(), String> {
    let nextest_profile = env::var_os("NEXTEST_PROFILE");
    run_test_with_telemetry(repo_root, &mut run_status, telemetry, nextest_profile.as_deref())
}

#[cfg(test)]
fn run_test_with(repo_root: &Path, runner: StatusRunner<'_>) -> Result<(), String> {
    run_test_with_telemetry(repo_root, runner, &mut CiTelemetryRecorder::disabled(), None)
}

fn run_test_with_telemetry(
    repo_root: &Path,
    runner: StatusRunner<'_>,
    telemetry: &mut CiTelemetryRecorder,
    nextest_profile: Option<&OsStr>,
) -> Result<(), String> {
    let isolated_schemars = discover_isolated_schemars_test_packages(repo_root)?;
    let unified_features = discover_unified_check_features(repo_root)?;
    let has_libs = has_library_crates(repo_root);
    let junit_expected = is_junit_enabled_profile(nextest_profile);
    for args in plan_test_invocations(&unified_features, &isolated_schemars, has_libs) {
        let meta = classify_test_invocation(&args);
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        telemetry.record_step(meta.step_name, Some("test"), meta.crate_name.as_deref(), |rec| {
            let junit_target = meta.junit_source.as_ref().map(|(is_xtask, slug)| {
                (nextest_junit_path(repo_root, *is_xtask, nextest_profile), slug.as_str())
            });
            if let Some((junit_path, _)) = &junit_target {
                rec.prepare_junit_source(junit_path)?;
            }
            let run_result = runner(repo_root, GateKind::Test, "cargo", &arg_refs, &[]);
            if let Some((junit_path, slug)) = &junit_target {
                let require_present = junit_expected && run_result.is_ok();
                let archive_result = rec.archive_junit_xml(junit_path, slug, require_present);
                combine_primary_and_telemetry(run_result, archive_result)
            } else {
                run_result
            }
        })?;
    }
    Ok(())
}

pub(crate) fn run_docs(repo_root: &Path) -> Result<(), String> {
    run_status(repo_root, GateKind::Docs, "mado", &["check", "."], &[])
}

pub(crate) fn run_doc_build(repo_root: &Path) -> Result<(), String> {
    run_status(
        repo_root,
        GateKind::DocBuild,
        "cargo",
        &["doc", "--no-deps", "--workspace"],
        &[("RUSTDOCFLAGS", "-D warnings".to_owned())],
    )
}

const DENY_INVOCATIONS: &[(&str, Option<&str>, &[&str])] = &[
    ("deny:workspace", None, &["deny", "check"]),
    (
        "deny:xtask",
        Some("xtask"),
        &["deny", "--manifest-path", "xtask/Cargo.toml", "--config", ".cargo/deny.toml", "check"],
    ),
];

#[cfg(test)]
pub(crate) fn run_deny(repo_root: &Path) -> Result<(), String> {
    run_deny_recorded(repo_root, &mut CiTelemetryRecorder::disabled())
}

pub(crate) fn run_deny_recorded(
    repo_root: &Path,
    telemetry: &mut CiTelemetryRecorder,
) -> Result<(), String> {
    run_deny_with_dyn(repo_root, &mut run_status, telemetry)
}

#[cfg(test)]
pub(crate) fn run_deny_with<F>(repo_root: &Path, mut runner: F) -> Result<(), String>
where
    F: FnMut(&Path, GateKind, &str, &[&str], &[(&str, String)]) -> Result<(), String>,
{
    run_deny_with_dyn(repo_root, &mut runner, &mut CiTelemetryRecorder::disabled())
}

fn run_deny_with_dyn(
    repo_root: &Path,
    runner: StatusRunner<'_>,
    telemetry: &mut CiTelemetryRecorder,
) -> Result<(), String> {
    for &(step_name, crate_name, args) in DENY_INVOCATIONS {
        telemetry.record_step(step_name, Some("deny"), crate_name, |_| {
            runner(repo_root, GateKind::Deny, "cargo", args, &[])
        })?;
    }
    Ok(())
}

pub(crate) fn parse_manifest_table(cargo_toml: &str) -> Result<toml::Table, String> {
    toml::from_str(cargo_toml).map_err(|err| format!("invalid Cargo.toml: {err}"))
}

pub(crate) fn table_package_name(table: &toml::Table) -> Option<String> {
    table
        .get("package")
        .and_then(toml::Value::as_table)
        .and_then(|pkg| pkg.get("name"))
        .and_then(toml::Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

pub(crate) fn table_has_feature(table: &toml::Table, feature_name: &str) -> bool {
    table
        .get("features")
        .and_then(toml::Value::as_table)
        .is_some_and(|features| features.contains_key(feature_name))
}

pub(crate) fn table_has_verus_verify(table: &toml::Table) -> bool {
    table
        .get("package")
        .and_then(toml::Value::as_table)
        .and_then(|pkg| pkg.get("metadata"))
        .and_then(toml::Value::as_table)
        .and_then(|meta| meta.get("verus"))
        .and_then(toml::Value::as_table)
        .and_then(|verus| verus.get("verify"))
        .and_then(toml::Value::as_bool)
        == Some(true)
}

#[cfg(test)]
pub(crate) fn has_manifest_feature(cargo_toml: &str, feature_name: &str) -> bool {
    parse_manifest_table(cargo_toml).is_ok_and(|table| table_has_feature(&table, feature_name))
}

#[cfg(test)]
pub(crate) fn parse_package_name(cargo_toml: &str) -> Option<String> {
    parse_manifest_table(cargo_toml).ok().and_then(|table| table_package_name(&table))
}

#[cfg(test)]
#[path = "../tests/unit/runner/timeout_support.rs"]
mod timeout_support;

#[cfg(test)]
#[path = "../tests/unit/runner.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/runner.rs"]
mod proptests;
