//! `WorkerPort` implementation driving local `agy` and `codex` CLIs through [`ProcessRunner`].

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use symbiote_atlas::PatternId;
use symbiote_kernel::{FailureKind, JobId};
use symbiote_runtime::{
    ClockPort, DispatchedJob, EpochMillis, JobDeadlineTarget, MonotonicInstant, SessionBinding,
    SystemClock, WorkerError, WorkerJobOwnership, WorkerPort, WorkerReport, WorkerRetentionState,
    WorkerSessionError, WorkerSessionSlot,
};

use crate::envelope::parse_provider_response;
use crate::provider::{
    CliArg, CliGatewayError, CliProviderConfig, CliProviderKind, PromptText,
    build_command_spec_with_output_schema, extract_cli_assistant_text,
};
use crate::routing::{
    CapabilityTaskRouter, CliTaskRoute, SyntheticOutcome, TaskRoute, TaskRouteKey,
    UnroutedJobPolicy, render_routed_job_prompt_for_profile,
};
use crate::runner::{
    BoxedSpawnedProcess, CliTimeoutSecs, CommandSpec, FailedProcessExit, ProcessError, ProcessExit,
    ProcessFailure, ProcessOutput, ProcessRunner, ProcessSpawner, ProcessStopStatus,
    SpawnedProcess, ThreadedProcessSpawner,
};

/// Maximum UTF-8 byte length permitted in [`CliFailureSummary`] (`1024`).
pub const MAX_FAILURE_SUMMARY_BYTES: usize = 1024;

const MAX_RETAINED_FAILURE_DIAGNOSTICS: usize = 256;

/// Closed diagnostic classification for a CLI `Job` failure reported by
/// [`CliWorkerPort`] or [`ConcurrentCliWorkerPort`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CliFailureClass {
    /// Dispatched `Job` lacked an explicit [`TaskRoute`] under [`UnroutedJobPolicy::FailClosed`].
    #[verin(wire = "unrouted_job")]
    UnroutedJob,
    /// Rendered instruction payload exceeded [`PromptText`] byte bounds.
    #[verin(wire = "prompt_too_large")]
    PromptTooLarge,
    /// Spawning the local CLI subprocess failed with [`ProcessError::SpawnFailed`].
    #[verin(wire = "spawn_failed")]
    SpawnFailed,
    /// Subprocess stream I/O or child status polling failed with a [`ProcessError`].
    #[verin(wire = "poll_failed")]
    PollFailed,
    /// Subprocess terminated with a non-zero exit code or OS signal.
    #[verin(wire = "process_exit")]
    ProcessExit,
    /// Provider CLI output reported an explicit provider-side error.
    #[verin(wire = "provider_error")]
    ProviderError,
    /// Provider CLI emitted empty or whitespace-only standard output.
    #[verin(wire = "empty_output")]
    EmptyOutput,
    /// Provider CLI output failed JSON or JSONL gateway decoding.
    #[verin(wire = "malformed_output")]
    MalformedOutput,
    /// Provider CLI stream completed without emitting assistant text.
    #[verin(wire = "missing_assistant_text")]
    MissingAssistantText,
    /// Extracted assistant text failed `ProviderResponseDto` ACL validation.
    #[verin(wire = "validation_rejected")]
    ValidationRejected,
    /// Execution terminated due to cooperative cancellation.
    #[verin(wire = "cancelled")]
    Cancelled,
    /// Local CLI subprocess exceeded its bounded per-job wall-clock timeout.
    #[verin(wire = "timed_out")]
    TimedOut,
}

impl CliFailureClass {
    /// Return the kernel [`FailureKind`] corresponding to this [`CliFailureClass`].
    #[inline]
    #[must_use]
    pub const fn failure_kind(self) -> FailureKind {
        match self {
            Self::SpawnFailed | Self::PollFailed | Self::ProcessExit | Self::ProviderError => {
                FailureKind::CapabilityError
            }
            Self::UnroutedJob
            | Self::PromptTooLarge
            | Self::EmptyOutput
            | Self::MalformedOutput
            | Self::MissingAssistantText
            | Self::ValidationRejected => FailureKind::ValidationRejected,
            Self::Cancelled => FailureKind::Cancelled,
            Self::TimedOut => FailureKind::TimedOut,
        }
    }

    /// Return the concise default diagnostic summary for this [`CliFailureClass`].
    #[inline]
    #[must_use]
    pub const fn default_summary(self) -> &'static str {
        match self {
            Self::UnroutedJob => "dispatched job lacks an explicit task route",
            Self::PromptTooLarge => "rendered instruction payload exceeded prompt byte limit",
            Self::SpawnFailed => "failed to spawn local CLI subprocess",
            Self::PollFailed => "failed to poll local CLI subprocess",
            Self::ProcessExit => "local CLI subprocess exited unsuccessfully",
            Self::ProviderError => "local CLI provider reported an error",
            Self::EmptyOutput => "local CLI provider wrote empty stdout",
            Self::MalformedOutput => "local CLI provider emitted malformed output",
            Self::MissingAssistantText => "local CLI provider output lacked assistant text",
            Self::ValidationRejected => "provider response failed schema validation",
            Self::Cancelled => "local CLI job cancelled",
            Self::TimedOut => "local CLI subprocess exceeded wall-clock timeout",
        }
    }
}

/// Error returned when a [`CliFailureSummary`] contains an embedded line break
/// or control character.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SingleLineSummaryError;

impl core::fmt::Display for SingleLineSummaryError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("failure summary must be a single line without line breaks or control chars")
    }
}

impl core::error::Error for SingleLineSummaryError {}

/// Pure `verin` predicate rejecting embedded line breaks (`\n`, `\r`, `\u{0085}`,
/// `\u{2028}`, `\u{2029}`) and control characters in [`CliFailureSummary`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SingleLineSummary;

impl verin::Predicate<str> for SingleLineSummary {
    type Error = SingleLineSummaryError;

    fn check(value: &str) -> Result<(), Self::Error> {
        if value.chars().any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}')) {
            return Err(SingleLineSummaryError);
        }
        Ok(())
    }
}

/// Error returned when a [`CliFailureSummary`] fails byte-length or single-line validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CliFailureSummaryError {
    /// Trimmed summary was empty or exceeded 1024 UTF-8 bytes.
    ByteLen {
        /// Actual UTF-8 byte length after ASCII trimming.
        actual: usize,
    },
    /// Trimmed summary contained a control character or Unicode line separator.
    SingleLine(SingleLineSummaryError),
}

impl core::fmt::Display for CliFailureSummaryError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ByteLen { actual } => write!(
                f,
                "failure summary byte length {actual} is outside 1..={MAX_FAILURE_SUMMARY_BYTES}"
            ),
            Self::SingleLine(err) => err.fmt(f),
        }
    }
}

impl core::error::Error for CliFailureSummaryError {}

#[verin::domain(bytes(1..=1024), predicate(SingleLineSummary), error_copy)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct SingleLineSummaryText(String);

/// Bounded single-line UTF-8 diagnostic summary describing a CLI `Job` failure (`1..=1024` bytes).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CliFailureSummary(SingleLineSummaryText);

impl CliFailureSummary {
    /// Trim leading and trailing ASCII whitespace and construct a validated
    /// single-line [`CliFailureSummary`] (`1..=1024` UTF-8 bytes).
    ///
    /// # Errors
    ///
    /// Returns [`CliFailureSummaryError`] if the trimmed string is empty,
    /// exceeds 1024 UTF-8 bytes, or contains control characters or line breaks.
    pub fn try_new(raw: String) -> Result<Self, CliFailureSummaryError> {
        let trimmed = raw.trim_ascii();
        let normalized = if trimmed.len() == raw.len() { raw } else { trimmed.to_owned() };
        SingleLineSummaryText::try_new(normalized).map(Self).map_err(|err| match err {
            SingleLineSummaryTextError::ByteLen { actual } => {
                CliFailureSummaryError::ByteLen { actual }
            }
            SingleLineSummaryTextError::SingleLineSummary(e) => {
                CliFailureSummaryError::SingleLine(e)
            }
        })
    }

    /// Borrow the validated single-line summary text.
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Borrow the underlying validated [`String`].
    #[inline]
    #[must_use]
    pub fn as_inner(&self) -> &String {
        self.0.as_inner()
    }

    /// Consume this summary and return the underlying validated [`String`].
    #[inline]
    #[must_use]
    pub fn into_inner(self) -> String {
        self.0.into_inner()
    }
}

impl AsRef<str> for CliFailureSummary {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl core::str::FromStr for CliFailureSummary {
    type Err = CliFailureSummaryError;

    #[inline]
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::try_new(raw.to_owned())
    }
}

impl TryFrom<&str> for CliFailureSummary {
    type Error = CliFailureSummaryError;

    #[inline]
    fn try_from(raw: &str) -> Result<Self, Self::Error> {
        Self::try_new(raw.to_owned())
    }
}

impl TryFrom<String> for CliFailureSummary {
    type Error = CliFailureSummaryError;

    #[inline]
    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::try_new(raw)
    }
}

impl core::fmt::Display for CliFailureSummary {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Typed error returned when constructing a [`CliFailureDiagnostic`] with an
/// inconsistent `(CliFailureClass, Option<ProcessExit>)` combination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CliFailureDiagnosticError {
    /// [`CliFailureClass::ProcessExit`] requires a non-success [`ProcessExit`].
    MissingFailedProcessExit,
    /// [`CliFailureClass::ProcessExit`] cannot carry [`ProcessExit::SUCCESS`].
    SuccessfulProcessExit,
    /// A non-`ProcessExit` [`CliFailureClass`] cannot carry a [`ProcessExit`].
    UnexpectedProcessExit(CliFailureClass),
}

impl core::fmt::Display for CliFailureDiagnosticError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::MissingFailedProcessExit => {
                f.write_str("process_exit failure diagnostic requires a failed process exit")
            }
            Self::SuccessfulProcessExit => {
                f.write_str("process_exit failure diagnostic cannot carry exit code 0")
            }
            Self::UnexpectedProcessExit(class) => {
                write!(f, "failure class `{class}` cannot carry a process exit status")
            }
        }
    }
}

impl core::error::Error for CliFailureDiagnosticError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CliFailureKind {
    UnroutedJob,
    PromptTooLarge,
    SpawnFailed,
    PollFailed,
    ProcessExit(FailedProcessExit),
    ProviderError,
    EmptyOutput,
    MalformedOutput,
    MissingAssistantText,
    ValidationRejected,
    Cancelled,
    TimedOut,
}

impl CliFailureKind {
    const fn class(self) -> CliFailureClass {
        match self {
            Self::UnroutedJob => CliFailureClass::UnroutedJob,
            Self::PromptTooLarge => CliFailureClass::PromptTooLarge,
            Self::SpawnFailed => CliFailureClass::SpawnFailed,
            Self::PollFailed => CliFailureClass::PollFailed,
            Self::ProcessExit(_) => CliFailureClass::ProcessExit,
            Self::ProviderError => CliFailureClass::ProviderError,
            Self::EmptyOutput => CliFailureClass::EmptyOutput,
            Self::MalformedOutput => CliFailureClass::MalformedOutput,
            Self::MissingAssistantText => CliFailureClass::MissingAssistantText,
            Self::ValidationRejected => CliFailureClass::ValidationRejected,
            Self::Cancelled => CliFailureClass::Cancelled,
            Self::TimedOut => CliFailureClass::TimedOut,
        }
    }
}

/// Structured failure diagnostic recorded by [`CliWorkerPort`] or
/// [`ConcurrentCliWorkerPort`] when a `Job` terminates with `WorkerReport::Failed`.
///
/// Carries a [`FailedProcessExit`] exclusively on the [`CliFailureClass::ProcessExit`]
/// variant so contradictory `(class, exit)` pairs and successful zero exits are
/// unrepresentable by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliFailureDiagnostic {
    kind: CliFailureKind,
    detail: Option<CliFailureSummary>,
}

impl CliFailureDiagnostic {
    const fn from_kind(kind: CliFailureKind, detail: Option<CliFailureSummary>) -> Self {
        Self { kind, detail }
    }

    /// Construct a [`CliFailureDiagnostic`] for a non-zero or signaled child exit.
    #[inline]
    #[must_use]
    pub const fn process_exit(exit: FailedProcessExit, detail: Option<CliFailureSummary>) -> Self {
        Self { kind: CliFailureKind::ProcessExit(exit), detail }
    }

    /// Validate `(class, exit)` and construct a [`CliFailureDiagnostic`].
    ///
    /// # Errors
    ///
    /// Returns [`CliFailureDiagnosticError`] if:
    /// - `class` is [`CliFailureClass::ProcessExit`] and `exit` is `None` or [`ProcessExit::SUCCESS`];
    /// - `class` is not [`CliFailureClass::ProcessExit`] and `exit` is `Some(_)`.
    pub fn try_new(
        class: CliFailureClass,
        exit: Option<ProcessExit>,
        detail: Option<CliFailureSummary>,
    ) -> Result<Self, CliFailureDiagnosticError> {
        let kind = match class {
            CliFailureClass::ProcessExit => {
                let raw_exit = exit.ok_or(CliFailureDiagnosticError::MissingFailedProcessExit)?;
                let failed = raw_exit
                    .into_failed()
                    .ok_or(CliFailureDiagnosticError::SuccessfulProcessExit)?;
                CliFailureKind::ProcessExit(failed)
            }
            non_exit => {
                if exit.is_some() {
                    return Err(CliFailureDiagnosticError::UnexpectedProcessExit(non_exit));
                }
                match non_exit {
                    CliFailureClass::UnroutedJob => CliFailureKind::UnroutedJob,
                    CliFailureClass::PromptTooLarge => CliFailureKind::PromptTooLarge,
                    CliFailureClass::SpawnFailed => CliFailureKind::SpawnFailed,
                    CliFailureClass::PollFailed => CliFailureKind::PollFailed,
                    CliFailureClass::ProviderError => CliFailureKind::ProviderError,
                    CliFailureClass::EmptyOutput => CliFailureKind::EmptyOutput,
                    CliFailureClass::MalformedOutput => CliFailureKind::MalformedOutput,
                    CliFailureClass::MissingAssistantText => CliFailureKind::MissingAssistantText,
                    CliFailureClass::ValidationRejected => CliFailureKind::ValidationRejected,
                    CliFailureClass::Cancelled => CliFailureKind::Cancelled,
                    CliFailureClass::TimedOut => CliFailureKind::TimedOut,
                    CliFailureClass::ProcessExit => {
                        return Err(CliFailureDiagnosticError::MissingFailedProcessExit);
                    }
                }
            }
        };
        Ok(Self { kind, detail })
    }

    /// Return the kernel [`FailureKind`] implied by this failure class.
    #[inline]
    #[must_use]
    pub const fn reason(&self) -> FailureKind {
        self.class().failure_kind()
    }

    /// Return the closed [`CliFailureClass`] naming the adapter failure mode.
    #[inline]
    #[must_use]
    pub const fn class(&self) -> CliFailureClass {
        self.kind.class()
    }

    /// Return the failed child [`FailedProcessExit`] when failure came from a non-zero exit or signal.
    #[inline]
    #[must_use]
    pub const fn failed_exit(&self) -> Option<FailedProcessExit> {
        match self.kind {
            CliFailureKind::ProcessExit(exit) => Some(exit),
            _ => None,
        }
    }

    /// Return the child [`ProcessExit`] when failure came from a non-zero exit or signal.
    #[inline]
    #[must_use]
    pub fn exit(&self) -> Option<ProcessExit> {
        self.failed_exit().map(FailedProcessExit::into_process_exit)
    }

    /// Return the optional bounded [`CliFailureSummary`] detail captured from the failure.
    #[inline]
    #[must_use]
    pub const fn detail(&self) -> Option<&CliFailureSummary> {
        self.detail.as_ref()
    }

    /// Return a concise single-line diagnostic summary, falling back to
    /// [`CliFailureClass::default_summary`] when no detail was captured.
    #[inline]
    #[must_use]
    pub fn summary(&self) -> &str {
        match &self.detail {
            Some(detail) => detail.as_str(),
            None => self.class().default_summary(),
        }
    }
}

fn sanitize_single_line(raw: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        let needed = usize::from(pending_space) + ch.len_utf8();
        if out.len() + needed > max_bytes {
            break;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    out
}

fn make_summary_detail(raw: &str) -> Option<CliFailureSummary> {
    CliFailureSummary::try_new(sanitize_single_line(raw, MAX_FAILURE_SUMMARY_BYTES)).ok()
}

fn diagnostic_from_process_error(err: &ProcessError) -> CliFailureDiagnostic {
    let kind = match err {
        ProcessError::SpawnFailed { .. } => CliFailureKind::SpawnFailed,
        ProcessError::TimedOut { .. } => CliFailureKind::TimedOut,
        ProcessError::IoFailed(_)
        | ProcessError::UnconfirmedTermination(_)
        | ProcessError::NoScriptedResponse => CliFailureKind::PollFailed,
    };
    CliFailureDiagnostic::from_kind(kind, None)
}

#[derive(Debug, Default)]
struct FailureDiagnosticCache {
    entries: BTreeMap<JobId, CliFailureDiagnostic>,
    order: VecDeque<JobId>,
}

impl FailureDiagnosticCache {
    const fn new() -> Self {
        Self { entries: BTreeMap::new(), order: VecDeque::new() }
    }

    fn get(&self, job: JobId) -> Option<&CliFailureDiagnostic> {
        self.entries.get(&job)
    }

    fn record(&mut self, job: JobId, diagnostic: CliFailureDiagnostic) {
        if self.entries.contains_key(&job) {
            self.order.retain(|existing| *existing != job);
        } else if self.entries.len() >= MAX_RETAINED_FAILURE_DIAGNOSTICS
            && let Some(oldest) = self.order.pop_front()
        {
            drop(self.entries.remove(&oldest));
        }
        self.order.push_back(job);
        drop(self.entries.insert(job, diagnostic));
    }
}

static NEXT_CODEX_SCHEMA_ID: AtomicU64 = AtomicU64::new(1);
static PROCESS_CODEX_SCHEMA_NONCE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

const CODEX_SCHEMA_DIR_PREFIX: &str = "symbiote-codex-schema-";
const CODEX_SCHEMA_FILE_NAME: &str = "provider-response.schema.json";
const MAX_STALE_SCHEMA_SWEEP_ENTRIES: usize = 256;
const MAX_SCHEMA_DIR_ALLOC_ATTEMPTS: usize = 256;

struct ActiveSchemaSweep {
    base: PathBuf,
    iter: fs::ReadDir,
}

struct SchemaSweepCursor {
    state: std::sync::Mutex<Option<ActiveSchemaSweep>>,
}

impl SchemaSweepCursor {
    const fn new() -> Self {
        Self { state: std::sync::Mutex::new(None) }
    }
}

static STALE_SCHEMA_SWEEP_CURSOR: SchemaSweepCursor = SchemaSweepCursor::new();

fn fresh_codex_schema_nonce(pid: u32, salt: u64) -> u64 {
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher as _;

    RandomState::new().hash_one((pid, salt))
}

fn process_codex_schema_nonce() -> u64 {
    *PROCESS_CODEX_SCHEMA_NONCE.get_or_init(|| fresh_codex_schema_nonce(std::process::id(), 0))
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_hex_nonce(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_codex_schema_dir_pid(dir_name: &str) -> Option<u32> {
    let rest = dir_name.strip_prefix(CODEX_SCHEMA_DIR_PREFIX)?;
    let mut parts = rest.split('-');
    let pid_str = parts.next()?;
    let second = parts.next()?;
    let third = parts.next();
    if parts.next().is_some() || !is_ascii_digits(pid_str) {
        return None;
    }
    let valid_suffix = match third {
        // Legacy 2-part: `<pid>-<seq>`
        None => is_ascii_digits(second),
        // Current 3-part: `<pid>-<16hex-nonce>-<seq>` or legacy 3-part: `<pid>-<seq>-<nanos>`
        Some(third_str) => {
            (is_hex_nonce(second) || is_ascii_digits(second)) && is_ascii_digits(third_str)
        }
    };
    if !valid_suffix {
        return None;
    }
    pid_str.parse::<u32>().ok().filter(|&pid| pid > 0)
}

fn is_process_dead(pid: u32) -> bool {
    #[cfg(unix)]
    {
        use std::process::{Command, Stdio};

        let pid_str = pid.to_string();
        let Ok(output) = Command::new("/bin/kill")
            .env_clear()
            .args(["-0", &pid_str])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
        else {
            return false;
        };
        if output.status.success() {
            return false;
        }
        String::from_utf8_lossy(&output.stderr).contains("No such process")
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SchemaSweepStats {
    scanned: usize,
    inspected: usize,
    removed: usize,
}

fn try_remove_stale_schema_dir(dir_path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir_path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    let schema_path = dir_path.join(CODEX_SCHEMA_FILE_NAME);
    if let Ok(file_meta) = fs::symlink_metadata(&schema_path)
        && !file_meta.file_type().is_symlink()
        && file_meta.is_file()
    {
        drop(fs::remove_file(&schema_path));
    }
    fs::remove_dir(dir_path).is_ok()
}

fn sweep_stale_schema_entries<I>(
    entries: &mut I,
    current_pid: u32,
    scan_budget: usize,
    pid_dead_cache: &mut BTreeMap<u32, bool>,
    stats: &mut SchemaSweepStats,
) -> bool
where
    I: Iterator<Item = io::Result<(std::ffi::OsString, PathBuf)>>,
{
    while stats.scanned < scan_budget {
        match entries.next() {
            None => return true,
            Some(Err(_)) => {
                stats.scanned += 1;
            }
            Some(Ok((name, path))) => {
                stats.scanned += 1;
                stats.inspected += 1;

                let Some(name_str) = name.to_str() else {
                    continue;
                };
                let Some(entry_pid) = parse_codex_schema_dir_pid(name_str) else {
                    continue;
                };
                if entry_pid == current_pid {
                    continue;
                }
                let dead =
                    *pid_dead_cache.entry(entry_pid).or_insert_with(|| is_process_dead(entry_pid));
                if dead && try_remove_stale_schema_dir(&path) {
                    stats.removed += 1;
                }
            }
        }
    }
    false
}

fn sweep_stale_schema_dirs_with_cursor(
    base: &Path,
    current_pid: u32,
    cursor: &SchemaSweepCursor,
) -> SchemaSweepStats {
    let mut stats = SchemaSweepStats::default();
    let mut pid_dead_cache = BTreeMap::<u32, bool>::new();
    let Ok(mut guard) = cursor.state.lock() else {
        return stats;
    };

    if guard.as_ref().is_some_and(|active| active.base != base) {
        *guard = None;
    }

    if guard.is_none() {
        let Ok(iter) = fs::read_dir(base) else {
            return stats;
        };
        *guard = Some(ActiveSchemaSweep { base: base.to_path_buf(), iter });
    }

    let hit_eof = if let Some(active) = guard.as_mut() {
        let mut mapped = (&mut active.iter)
            .map(|entry| entry.map(|dir_entry| (dir_entry.file_name(), dir_entry.path())));
        sweep_stale_schema_entries(
            &mut mapped,
            current_pid,
            MAX_STALE_SCHEMA_SWEEP_ENTRIES,
            &mut pid_dead_cache,
            &mut stats,
        )
    } else {
        true
    };

    if hit_eof {
        *guard = None;
    }

    stats
}

fn sweep_stale_schema_dirs(base: &Path, current_pid: u32) {
    let _ = sweep_stale_schema_dirs_with_cursor(base, current_pid, &STALE_SCHEMA_SWEEP_CURSOR);
}

/// Exclusively created RAII JSON Schema file passed to `codex exec --output-schema`.
///
/// Allocates a fresh directory via atomic `fs::create_dir` using a monotonic
/// process-scoped counter (zero wall-clock dependency), sweeps stale schema
/// directories left behind by dead PIDs after abnormal exits, and creates the
/// schema file via `OpenOptions::create_new(true)` so pre-existing files are
/// never overwritten or removed. Removes only its own file and directory on drop.
#[derive(Debug)]
struct CodexSchemaTempFile {
    dir: PathBuf,
    file: PathBuf,
    arg: CliArg,
}

impl CodexSchemaTempFile {
    fn create() -> io::Result<Self> {
        let schema_json = CliProviderKind::Codex.schema_profile().json_schema().to_string();
        Self::create_in(&std::env::temp_dir(), &schema_json)
    }

    fn create_in(base: &Path, schema_json: &str) -> io::Result<Self> {
        let pid = std::process::id();
        sweep_stale_schema_dirs(base, pid);
        Self::create_in_with_nonce(base, schema_json, pid, process_codex_schema_nonce())
    }

    fn create_in_with_nonce(
        base: &Path,
        schema_json: &str,
        pid: u32,
        initial_nonce: u64,
    ) -> io::Result<Self> {
        let mut nonce = initial_nonce;
        for attempt in 0..MAX_SCHEMA_DIR_ALLOC_ATTEMPTS {
            let seq = NEXT_CODEX_SCHEMA_ID.fetch_add(1, AtomicOrdering::Relaxed);
            if attempt > 0 {
                nonce = fresh_codex_schema_nonce(pid, seq);
            }
            let dir = base.join(format!("{CODEX_SCHEMA_DIR_PREFIX}{pid}-{nonce:016x}-{seq}"));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    let canonical_dir = match fs::canonicalize(&dir) {
                        Ok(path) => path,
                        Err(err) => {
                            drop(fs::remove_dir(&dir));
                            return Err(err);
                        }
                    };
                    let file = canonical_dir.join(CODEX_SCHEMA_FILE_NAME);
                    return Self::write_exclusive(canonical_dir.clone(), file, schema_json)
                        .inspect_err(|_| {
                            drop(fs::remove_dir(&canonical_dir));
                        });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted attempts to allocate exclusive codex output-schema temp directory",
        ))
    }

    fn write_exclusive(dir: PathBuf, file: PathBuf, schema_json: &str) -> io::Result<Self> {
        let mut file_created = false;
        let write_result = (|| -> io::Result<CliArg> {
            let mut handle = OpenOptions::new().write(true).create_new(true).open(&file)?;
            file_created = true;
            handle.write_all(schema_json.as_bytes())?;
            handle.flush()?;
            let raw_path = file.to_str().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "codex output-schema temp path is not valid UTF-8",
                )
            })?;
            CliArg::try_new(raw_path.to_owned())
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))
        })();

        match write_result {
            Ok(arg) => Ok(Self { dir, file, arg }),
            Err(err) => {
                if file_created {
                    drop(fs::remove_file(&file));
                }
                Err(err)
            }
        }
    }

    const fn arg(&self) -> &CliArg {
        &self.arg
    }
}

impl Drop for CodexSchemaTempFile {
    fn drop(&mut self) {
        drop(fs::remove_file(&self.file));
        drop(fs::remove_dir(&self.dir));
    }
}

#[derive(Debug)]
enum ResolvedCliRoute {
    Synthetic(SyntheticOutcome),
    Cli(Option<CliTaskRoute>),
    UnroutedFailClosed,
}

fn resolve_cli_route(
    task_router: &CapabilityTaskRouter,
    job: &DispatchedJob<String>,
) -> ResolvedCliRoute {
    match task_router.get_for_job(job) {
        Some(TaskRoute::Synthetic(outcome)) => ResolvedCliRoute::Synthetic(outcome.clone()),
        Some(TaskRoute::Cli(route)) => ResolvedCliRoute::Cli(Some(route.clone())),
        None => {
            if task_router.unrouted_policy() == UnroutedJobPolicy::FailClosed {
                ResolvedCliRoute::UnroutedFailClosed
            } else {
                ResolvedCliRoute::Cli(None)
            }
        }
    }
}

enum PreparedCliJob {
    Synthetic(SyntheticOutcome),
    Command { spec: CommandSpec, schema_file: Option<CodexSchemaTempFile> },
}

fn prepare_cli_job_with_route(
    config: &CliProviderConfig,
    catalog_ids: &[PatternId],
    route: &ResolvedCliRoute,
    job: &DispatchedJob<String>,
) -> Result<PreparedCliJob, CliFailureDiagnostic> {
    let (instructions, working_dir_override) = match route {
        ResolvedCliRoute::Synthetic(outcome) => {
            return Ok(PreparedCliJob::Synthetic(outcome.clone()));
        }
        ResolvedCliRoute::Cli(Some(cli_route)) => {
            (cli_route.instructions(), cli_route.working_dir())
        }
        ResolvedCliRoute::Cli(None) => (None, None),
        ResolvedCliRoute::UnroutedFailClosed => {
            return Err(CliFailureDiagnostic::from_kind(CliFailureKind::UnroutedJob, None));
        }
    };

    let Ok(prompt) = PromptText::try_new(render_routed_job_prompt_for_profile(
        job,
        catalog_ids,
        instructions,
        config.provider.schema_profile(),
    )) else {
        return Err(CliFailureDiagnostic::from_kind(CliFailureKind::PromptTooLarge, None));
    };

    let schema_file = match config.provider {
        CliProviderKind::Codex => Some(CodexSchemaTempFile::create().map_err(|err| {
            diagnostic_from_process_error(&ProcessError::IoFailed(err.to_string()))
        })?),
        CliProviderKind::Agy => None,
    };

    let mut spec = build_command_spec_with_output_schema(
        config,
        &prompt,
        schema_file.as_ref().map(CodexSchemaTempFile::arg),
    );
    if let Some(dir) = working_dir_override {
        spec.working_dir = Some(dir.clone());
    }
    Ok(PreparedCliJob::Command { spec, schema_file })
}

fn prepare_cli_job(
    config: &CliProviderConfig,
    catalog_ids: &[PatternId],
    task_router: &CapabilityTaskRouter,
    job: &DispatchedJob<String>,
) -> Result<PreparedCliJob, CliFailureDiagnostic> {
    let route = resolve_cli_route(task_router, job);
    prepare_cli_job_with_route(config, catalog_ids, &route, job)
}

fn synthetic_report(job_id: JobId, synthetic: &SyntheticOutcome) -> WorkerReport<String> {
    WorkerReport::Succeeded {
        job: job_id,
        outcome: synthetic.outcome(),
        context_delta: synthetic.context_delta().items().to_vec(),
        expansion: None,
    }
}

fn translate_cli_output(
    provider: CliProviderKind,
    job_id: JobId,
    output: &ProcessOutput,
) -> (WorkerReport<String>, Option<CliFailureDiagnostic>) {
    if let Some(failed_exit) = output.exit.into_failed() {
        let detail = make_summary_detail(&failed_exit.to_string());
        let diag = CliFailureDiagnostic::process_exit(failed_exit, detail);
        return (WorkerReport::Failed { job: job_id, reason: diag.reason() }, Some(diag));
    }

    let assistant_text = match extract_cli_assistant_text(provider, &output.stdout) {
        Ok(text) => text,
        Err(CliGatewayError::ProviderReportedError(_)) => {
            let diag = CliFailureDiagnostic::from_kind(CliFailureKind::ProviderError, None);
            return (WorkerReport::Failed { job: job_id, reason: diag.reason() }, Some(diag));
        }
        Err(CliGatewayError::EmptyOutput) => {
            let diag = CliFailureDiagnostic::from_kind(CliFailureKind::EmptyOutput, None);
            return (WorkerReport::Failed { job: job_id, reason: diag.reason() }, Some(diag));
        }
        Err(CliGatewayError::MalformedProviderOutput(detail)) => {
            let diag = CliFailureDiagnostic::from_kind(
                CliFailureKind::MalformedOutput,
                make_summary_detail(&detail),
            );
            return (WorkerReport::Failed { job: job_id, reason: diag.reason() }, Some(diag));
        }
        Err(CliGatewayError::MissingAssistantText) => {
            let diag = CliFailureDiagnostic::from_kind(CliFailureKind::MissingAssistantText, None);
            return (WorkerReport::Failed { job: job_id, reason: diag.reason() }, Some(diag));
        }
    };

    match parse_provider_response(&assistant_text) {
        Ok(parsed) => (
            WorkerReport::Succeeded {
                job: job_id,
                outcome: parsed.outcome,
                context_delta: parsed.context_delta.items().to_vec(),
                expansion: parsed.expansion,
            },
            None,
        ),
        Err(err) => {
            let detail = make_summary_detail(&err.redacted_summary());
            let diag = CliFailureDiagnostic::from_kind(CliFailureKind::ValidationRejected, detail);
            (WorkerReport::Failed { job: job_id, reason: diag.reason() }, Some(diag))
        }
    }
}

fn effective_cli_timeout(
    config_timeout: CliTimeoutSecs,
    runner_cap: Option<CliTimeoutSecs>,
) -> CliTimeoutSecs {
    match runner_cap {
        Some(cap) if cap < config_timeout => cap,
        _ => config_timeout,
    }
}

fn timeout_secs_for_remaining_ms(remaining_ms: u64, ceiling: CliTimeoutSecs) -> CliTimeoutSecs {
    let ceiling_secs = ceiling.as_u16();
    let ceil_secs_u64 = remaining_ms.saturating_add(999) / 1_000;
    let clamped = u16::try_from(ceil_secs_u64).unwrap_or(ceiling_secs).clamp(1, ceiling_secs);
    core::num::NonZeroU16::new(clamped)
        .and_then(|nz| CliTimeoutSecs::try_new(nz).ok())
        .unwrap_or(ceiling)
}

struct UnconfirmedProcessSlot(Option<BoxedSpawnedProcess>);

impl core::fmt::Debug for UnconfirmedProcessSlot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("UnconfirmedProcessSlot").field(&self.0.is_some()).finish()
    }
}

fn split_process_failure(
    failure: ProcessFailure,
) -> Result<ProcessError, (ProcessError, Option<BoxedSpawnedProcess>)> {
    match failure {
        ProcessFailure::Unconfirmed { error, stop_handle } => Err((error, stop_handle)),
        ProcessFailure::Terminal(err @ ProcessError::UnconfirmedTermination(_)) => Err((err, None)),
        ProcessFailure::Terminal(err) => Ok(err),
    }
}

#[derive(Debug)]
struct UnconfirmedCliStop {
    handle: UnconfirmedProcessSlot,
    diagnostic: CliFailureDiagnostic,
    _schema_file: Option<CodexSchemaTempFile>,
}

impl UnconfirmedCliStop {
    fn poll_confirmed(
        &mut self,
        job_id: JobId,
    ) -> Option<(WorkerReport<String>, CliFailureDiagnostic)> {
        let handle = self.handle.0.as_mut()?;
        match handle.poll_stop_status() {
            ProcessStopStatus::ConfirmedStopped(_)
            | ProcessStopStatus::ConfirmedWithOutput { .. } => {
                let diag = self.diagnostic.clone();
                let report = WorkerReport::Failed { job: job_id, reason: diag.reason() };
                Some((report, diag))
            }
            ProcessStopStatus::StillRunning | ProcessStopStatus::Inconclusive => None,
        }
    }
}

#[derive(Debug)]
struct PendingCliJob {
    job: DispatchedJob<String>,
    route: ResolvedCliRoute,
    cancelled: bool,
}

/// [`WorkerPort`] adapter that executes atomic `Job`s synchronously through a local CLI provider.
///
/// Defers subprocess invocation until [`WorkerPort::poll_report`] drains the
/// queued `Started` report so pre-execution [`WorkerPort::send_cancel`] calls
/// emit `CancelAcknowledged` and `Failed(Cancelled)` without spawning any child
/// process.
#[derive(Debug)]
pub struct CliWorkerPort<R, C = SystemClock> {
    config: CliProviderConfig,
    runner: R,
    clock: C,
    catalog_ids: Vec<PatternId>,
    task_router: CapabilityTaskRouter,
    session: WorkerSessionSlot,
    pending: VecDeque<PendingCliJob>,
    unconfirmed_stops: BTreeMap<JobId, UnconfirmedCliStop>,
    reports: VecDeque<WorkerReport<String>>,
    unacked_report: Option<WorkerReport<String>>,
    failure_diagnostics: FailureDiagnosticCache,
}

impl<R> CliWorkerPort<R, SystemClock> {
    /// Construct a [`CliWorkerPort`] with provider configuration, runner, and catalog IDs.
    #[must_use]
    pub const fn new(config: CliProviderConfig, runner: R, catalog_ids: Vec<PatternId>) -> Self {
        Self::with_clock(config, runner, SystemClock::new(), catalog_ids)
    }
}

impl<R, C> CliWorkerPort<R, C> {
    /// Construct a [`CliWorkerPort`] with an explicit [`ClockPort`] driving
    /// durable and per-job execution deadlines.
    #[must_use]
    pub const fn with_clock(
        config: CliProviderConfig,
        runner: R,
        clock: C,
        catalog_ids: Vec<PatternId>,
    ) -> Self {
        Self {
            config,
            runner,
            clock,
            catalog_ids,
            task_router: CapabilityTaskRouter::new(),
            session: WorkerSessionSlot::new(),
            pending: VecDeque::new(),
            unconfirmed_stops: BTreeMap::new(),
            reports: VecDeque::new(),
            unacked_report: None,
            failure_diagnostics: FailureDiagnosticCache::new(),
        }
    }

    /// Borrow the active [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }

    /// Attach a per-capability [`CapabilityTaskRouter`] to this worker port.
    #[must_use]
    pub fn with_task_router(mut self, task_router: CapabilityTaskRouter) -> Self {
        self.task_router = task_router;
        self
    }

    /// Borrow the active [`CliProviderConfig`].
    #[inline]
    #[must_use]
    pub const fn config(&self) -> &CliProviderConfig {
        &self.config
    }

    /// Borrow the injected [`ProcessRunner`].
    #[inline]
    #[must_use]
    pub const fn runner(&self) -> &R {
        &self.runner
    }

    /// Mutably borrow the injected [`ProcessRunner`].
    #[inline]
    #[must_use]
    pub const fn runner_mut(&mut self) -> &mut R {
        &mut self.runner
    }

    /// Return the registered `PatternId` list advertised in rendered prompts.
    #[inline]
    #[must_use]
    pub fn catalog_ids(&self) -> &[PatternId] {
        &self.catalog_ids
    }

    /// Replace the advertised `PatternId` list included in subsequent prompts.
    pub fn set_catalog_ids(&mut self, catalog_ids: Vec<PatternId>) {
        self.catalog_ids = catalog_ids;
    }

    /// Borrow the active [`CapabilityTaskRouter`].
    #[inline]
    #[must_use]
    pub const fn task_router(&self) -> &CapabilityTaskRouter {
        &self.task_router
    }

    /// Mutably borrow the active [`CapabilityTaskRouter`].
    #[inline]
    #[must_use]
    pub const fn task_router_mut(&mut self) -> &mut CapabilityTaskRouter {
        &mut self.task_router
    }

    /// Return the number of dispatched `Job`s still waiting to execute.
    #[inline]
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Return the structured [`CliFailureDiagnostic`] recorded for a failed `Job`, if any.
    #[inline]
    #[must_use]
    pub fn failure_diagnostic(&self, job: JobId) -> Option<&CliFailureDiagnostic> {
        self.failure_diagnostics.get(job)
    }
}

impl<R: ProcessRunner, C: ClockPort> CliWorkerPort<R, C> {
    fn run_spec_with_policy(
        &mut self,
        spec: &CommandSpec,
        run_timeout: CliTimeoutSecs,
        budget_ms: Option<u64>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.runner.run_with_env_policy(
            spec,
            &self.config.env_policy,
            Some(run_timeout),
            budget_ms,
            None,
        )
    }

    fn execute_job(
        &mut self,
        job: &DispatchedJob<String>,
        route: &ResolvedCliRoute,
    ) -> Option<WorkerReport<String>> {
        let (spec, schema_file) =
            match prepare_cli_job_with_route(&self.config, &self.catalog_ids, route, job) {
                Ok(PreparedCliJob::Synthetic(outcome)) => {
                    return Some(synthetic_report(job.job_id, &outcome));
                }
                Ok(PreparedCliJob::Command { spec, schema_file }) => (spec, schema_file),
                Err(diag) => {
                    let reason = diag.reason();
                    self.failure_diagnostics.record(job.job_id, diag);
                    return Some(WorkerReport::Failed { job: job.job_id, reason });
                }
            };

        let effective_timeout =
            effective_cli_timeout(self.config.timeout_secs, self.runner.max_timeout());
        let start_mono = self.clock.now();
        let (run_timeout, budget_ms, live_deadline) = match job.deadline_epoch_ms {
            Some(deadline_epoch) => {
                let now_epoch = self.clock.now_epoch_millis();
                if now_epoch.has_reached(deadline_epoch) {
                    self.failure_diagnostics.record(
                        job.job_id,
                        CliFailureDiagnostic::from_kind(CliFailureKind::TimedOut, None),
                    );
                    return Some(WorkerReport::Failed {
                        job: job.job_id,
                        reason: FailureKind::TimedOut,
                    });
                }
                let remaining_ms = deadline_epoch
                    .as_millis()
                    .saturating_sub(now_epoch.as_millis())
                    .min(effective_timeout.as_millis());
                let run_timeout = timeout_secs_for_remaining_ms(remaining_ms, effective_timeout);
                let live_deadline = start_mono.saturating_add_millis(remaining_ms);
                (run_timeout, Some(remaining_ms), live_deadline)
            }
            None => (
                effective_timeout,
                None,
                start_mono.saturating_add_millis(effective_timeout.as_millis()),
            ),
        };

        let run_result = self.run_spec_with_policy(&spec, run_timeout, budget_ms);
        let output = match run_result {
            Ok(Some(output)) => output,
            Ok(None) => {
                let diag = diagnostic_from_process_error(&ProcessError::IoFailed(
                    "process completed without captured output".to_owned(),
                ));
                let reason = diag.reason();
                self.failure_diagnostics.record(job.job_id, diag);
                return Some(WorkerReport::Failed { job: job.job_id, reason });
            }
            Err(failure) => match split_process_failure(failure) {
                Err((err, unconfirmed_stop)) => {
                    let expired = self.clock.now().has_reached(live_deadline)
                        || job.deadline_epoch_ms.is_some_and(|deadline| {
                            self.clock.now_epoch_millis().has_reached(deadline)
                        });
                    let diagnostic = if expired {
                        CliFailureDiagnostic::from_kind(CliFailureKind::TimedOut, None)
                    } else {
                        diagnostic_from_process_error(&err)
                    };
                    drop(self.unconfirmed_stops.insert(
                        job.job_id,
                        UnconfirmedCliStop {
                            handle: UnconfirmedProcessSlot(unconfirmed_stop),
                            diagnostic,
                            _schema_file: schema_file,
                        },
                    ));
                    return None;
                }
                Ok(err) => {
                    let diag = diagnostic_from_process_error(&err);
                    let reason = diag.reason();
                    self.failure_diagnostics.record(job.job_id, diag);
                    return Some(WorkerReport::Failed { job: job.job_id, reason });
                }
            },
        };

        let expired_after_run = self.clock.now().has_reached(live_deadline)
            || job
                .deadline_epoch_ms
                .is_some_and(|deadline| self.clock.now_epoch_millis().has_reached(deadline));
        if expired_after_run {
            self.failure_diagnostics.record(
                job.job_id,
                CliFailureDiagnostic::from_kind(CliFailureKind::TimedOut, None),
            );
            return Some(WorkerReport::Failed { job: job.job_id, reason: FailureKind::TimedOut });
        }

        let (report, diagnostic) = translate_cli_output(self.config.provider, job.job_id, &output);
        if let Some(diag) = diagnostic {
            self.failure_diagnostics.record(job.job_id, diag);
        }
        Some(report)
    }

    fn poll_unconfirmed_stops(&mut self) -> Option<WorkerReport<String>> {
        let mut confirmed: Option<(JobId, WorkerReport<String>, CliFailureDiagnostic)> = None;
        for (&job_id, stop) in &mut self.unconfirmed_stops {
            if let Some((report, diag)) = stop.poll_confirmed(job_id) {
                confirmed = Some((job_id, report, diag));
                break;
            }
        }
        let (job_id, report, diag) = confirmed?;
        drop(self.unconfirmed_stops.remove(&job_id));
        self.failure_diagnostics.record(job_id, diag);
        Some(report)
    }
}

impl<R: ProcessRunner, C: ClockPort> WorkerPort<String> for CliWorkerPort<R, C> {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        let route = resolve_cli_route(&self.task_router, &job);
        self.reports.push_back(WorkerReport::Started { job: job.job_id });
        self.pending.push_back(PendingCliJob { job, route, cancelled: false });
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId) {
        for entry in &mut self.pending {
            if entry.job.job_id == job {
                entry.cancelled = true;
            }
        }
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.unacked_report.take() {
            return Some(report);
        }
        if let Some(report) = self.reports.pop_front() {
            return Some(report);
        }
        if let Some(report) = self.poll_unconfirmed_stops() {
            return Some(report);
        }

        let entry = self.pending.pop_front()?;
        if entry.cancelled {
            self.failure_diagnostics.record(
                entry.job.job_id,
                CliFailureDiagnostic::from_kind(CliFailureKind::Cancelled, None),
            );
            self.reports.push_back(WorkerReport::Failed {
                job: entry.job.job_id,
                reason: FailureKind::Cancelled,
            });
            return Some(WorkerReport::CancelAcknowledged { job: entry.job.job_id });
        }

        self.execute_job(&entry.job, &entry.route)
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.unacked_report.as_ref() {
            return Some(report.clone());
        }
        let next = self.poll_report()?;
        self.unacked_report = Some(next.clone());
        Some(next)
    }

    fn acknowledge_report(&mut self, job: JobId) {
        if self.unacked_report.as_ref().is_some_and(|report| report.job_id() == job) {
            self.unacked_report = None;
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacked_report.clone()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.unacked_report.as_ref().is_some_and(|report| report.job_id() == job)
            || self.reports.iter().any(|report| report.job_id() == job)
            || self.pending.iter().any(|entry| entry.job.job_id == job)
            || self.unconfirmed_stops.contains_key(&job)
        {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn retention_state(&self) -> WorkerRetentionState {
        if self.unacked_report.is_some()
            || !self.reports.is_empty()
            || !self.pending.is_empty()
            || !self.unconfirmed_stops.is_empty()
        {
            WorkerRetentionState::RetainingWork
        } else {
            WorkerRetentionState::Clean
        }
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_with_state(binding, retention)
    }

    fn next_job_deadline(&self, target: JobDeadlineTarget) -> Option<EpochMillis> {
        if matches!(
            self.task_router.get(TaskRouteKey::new(
                target.scope,
                target.transition,
                target.capability
            )),
            Some(TaskRoute::Synthetic(_))
        ) {
            return None;
        }
        let effective = effective_cli_timeout(self.config.timeout_secs, self.runner.max_timeout());
        Some(self.clock.now_epoch_millis().saturating_add_millis(effective.as_millis()))
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        Some(self.clock.now_epoch_millis())
    }
}

const MAX_STOPPING_KILL_ATTEMPTS: u16 = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
enum StopReason {
    Cancelled,
    TimedOut,
    PollFailure(CliFailureDiagnostic),
}

impl StopReason {
    fn into_confirmed_completion(self, job_id: JobId) -> CompletedCliJob {
        match self {
            Self::Cancelled => CompletedCliJob {
                job_id,
                report: WorkerReport::CancelAcknowledged { job: job_id },
                follow_up: Some(WorkerReport::Failed {
                    job: job_id,
                    reason: FailureKind::Cancelled,
                }),
                diagnostic: Some(CliFailureDiagnostic::from_kind(CliFailureKind::Cancelled, None)),
            },
            Self::TimedOut => CompletedCliJob {
                job_id,
                report: WorkerReport::Failed { job: job_id, reason: FailureKind::TimedOut },
                follow_up: None,
                diagnostic: Some(CliFailureDiagnostic::from_kind(CliFailureKind::TimedOut, None)),
            },
            Self::PollFailure(diag) => {
                let failure_reason = diag.reason();
                CompletedCliJob {
                    job_id,
                    report: WorkerReport::Failed { job: job_id, reason: failure_reason },
                    follow_up: None,
                    diagnostic: Some(diag),
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LiveProcessState {
    Running,
    Stopping { reason: StopReason, attempts_remaining: u16 },
    UnconfirmedStop { reason: StopReason },
}

#[derive(Debug)]
struct CompletedCliJob {
    job_id: JobId,
    report: WorkerReport<String>,
    follow_up: Option<WorkerReport<String>>,
    diagnostic: Option<CliFailureDiagnostic>,
}

#[derive(Debug)]
struct LiveProcess<H> {
    handle: H,
    state: LiveProcessState,
    deadline: MonotonicInstant,
    deadline_epoch_ms: Option<EpochMillis>,
    _schema_file: Option<Box<dyn core::any::Any + Send>>,
}

impl<H: SpawnedProcess> LiveProcess<H> {
    fn is_expired<C: ClockPort>(
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
        clock: &C,
    ) -> bool {
        clock.now().has_reached(deadline)
            || deadline_epoch_ms
                .is_some_and(|epoch_deadline| clock.now_epoch_millis().has_reached(epoch_deadline))
    }

    fn poll_step<C: ClockPort>(
        &mut self,
        job_id: JobId,
        provider: CliProviderKind,
        clock: &C,
    ) -> Option<CompletedCliJob> {
        match &self.state {
            LiveProcessState::Running => self.poll_running(job_id, provider, clock),
            LiveProcessState::Stopping { .. } => self.poll_stopping(job_id, provider, clock),
            LiveProcessState::UnconfirmedStop { .. } => {
                self.poll_unconfirmed_stop(job_id, provider, clock)
            }
        }
    }

    fn poll_running<C: ClockPort>(
        &mut self,
        job_id: JobId,
        provider: CliProviderKind,
        clock: &C,
    ) -> Option<CompletedCliJob> {
        if Self::is_expired(self.deadline, self.deadline_epoch_ms, clock) {
            if self.handle.kill().is_ok() {
                return Some(StopReason::TimedOut.into_confirmed_completion(job_id));
            }
            self.state = LiveProcessState::Stopping {
                reason: StopReason::TimedOut,
                attempts_remaining: MAX_STOPPING_KILL_ATTEMPTS,
            };
            return None;
        }

        match self.handle.try_wait() {
            Ok(Some(output)) => {
                if Self::is_expired(self.deadline, self.deadline_epoch_ms, clock) {
                    return Some(StopReason::TimedOut.into_confirmed_completion(job_id));
                }
                let (report, diagnostic) = translate_cli_output(provider, job_id, &output);
                Some(CompletedCliJob { job_id, report, follow_up: None, diagnostic })
            }
            Ok(None) => None,
            Err(err) => {
                let is_timeout = matches!(err, ProcessError::TimedOut { .. });
                let diag = diagnostic_from_process_error(&err);
                if self.handle.kill().is_ok() {
                    let reason = diag.reason();
                    Some(CompletedCliJob {
                        job_id,
                        report: WorkerReport::Failed { job: job_id, reason },
                        follow_up: None,
                        diagnostic: Some(diag),
                    })
                } else {
                    let stop_reason = if is_timeout {
                        StopReason::TimedOut
                    } else {
                        StopReason::PollFailure(diag)
                    };
                    self.state = LiveProcessState::Stopping {
                        reason: stop_reason,
                        attempts_remaining: MAX_STOPPING_KILL_ATTEMPTS,
                    };
                    None
                }
            }
        }
    }

    fn poll_stopping<C: ClockPort>(
        &mut self,
        job_id: JobId,
        provider: CliProviderKind,
        clock: &C,
    ) -> Option<CompletedCliJob> {
        let LiveProcessState::Stopping { reason, attempts_remaining } = &mut self.state else {
            return None;
        };

        if self.handle.kill().is_ok() {
            return Some(Self::complete_after_confirmed_stop(
                job_id,
                reason,
                clock,
                self.deadline,
                self.deadline_epoch_ms,
            ));
        }

        match self.handle.poll_stop_status() {
            ProcessStopStatus::ConfirmedWithOutput { output, .. } => {
                return Some(Self::complete_after_confirmed_exit(
                    job_id,
                    provider,
                    reason,
                    &output,
                    clock,
                    self.deadline,
                    self.deadline_epoch_ms,
                ));
            }
            ProcessStopStatus::ConfirmedStopped(_) => {
                return Some(Self::complete_after_confirmed_stop(
                    job_id,
                    reason,
                    clock,
                    self.deadline,
                    self.deadline_epoch_ms,
                ));
            }
            ProcessStopStatus::StillRunning | ProcessStopStatus::Inconclusive => {}
        }

        *attempts_remaining = attempts_remaining.saturating_sub(1);
        if *attempts_remaining == 0 {
            let parked_reason = reason.clone();
            self.state = LiveProcessState::UnconfirmedStop { reason: parked_reason };
        }
        None
    }

    fn poll_unconfirmed_stop<C: ClockPort>(
        &mut self,
        job_id: JobId,
        provider: CliProviderKind,
        clock: &C,
    ) -> Option<CompletedCliJob> {
        let LiveProcessState::UnconfirmedStop { reason } = &self.state else {
            return None;
        };

        match self.handle.poll_stop_status() {
            ProcessStopStatus::ConfirmedWithOutput { output, .. } => {
                Some(Self::complete_after_confirmed_exit(
                    job_id,
                    provider,
                    reason,
                    &output,
                    clock,
                    self.deadline,
                    self.deadline_epoch_ms,
                ))
            }
            ProcessStopStatus::ConfirmedStopped(_) => Some(Self::complete_after_confirmed_stop(
                job_id,
                reason,
                clock,
                self.deadline,
                self.deadline_epoch_ms,
            )),
            ProcessStopStatus::StillRunning | ProcessStopStatus::Inconclusive => None,
        }
    }

    fn complete_after_confirmed_stop<C: ClockPort>(
        job_id: JobId,
        reason: &StopReason,
        clock: &C,
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
    ) -> CompletedCliJob {
        match reason {
            StopReason::Cancelled => {
                if Self::is_expired(deadline, deadline_epoch_ms, clock) {
                    StopReason::TimedOut.into_confirmed_completion(job_id)
                } else {
                    StopReason::Cancelled.into_confirmed_completion(job_id)
                }
            }
            StopReason::TimedOut | StopReason::PollFailure(_) => {
                reason.clone().into_confirmed_completion(job_id)
            }
        }
    }

    fn complete_after_confirmed_exit<C: ClockPort>(
        job_id: JobId,
        provider: CliProviderKind,
        reason: &StopReason,
        output: &ProcessOutput,
        clock: &C,
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
    ) -> CompletedCliJob {
        match reason {
            StopReason::Cancelled => {
                if Self::is_expired(deadline, deadline_epoch_ms, clock) {
                    StopReason::TimedOut.into_confirmed_completion(job_id)
                } else {
                    let (report, diagnostic) = translate_cli_output(provider, job_id, output);
                    CompletedCliJob { job_id, report, follow_up: None, diagnostic }
                }
            }
            StopReason::TimedOut | StopReason::PollFailure(_) => {
                reason.clone().into_confirmed_completion(job_id)
            }
        }
    }
}

#[derive(Debug)]
enum InFlightCliJob<H> {
    Process(LiveProcess<H>),
    UnconfirmedInitStop(UnconfirmedCliStop),
    Synthetic(SyntheticOutcome),
}

/// Non-blocking [`WorkerPort`] adapter executing atomic `Job`s concurrently
/// through an injectable [`ProcessSpawner`] and monotonic [`ClockPort`].
///
/// [`WorkerPort::dispatch`] queues `Started` and starts background execution
/// immediately without waiting for completion. [`WorkerPort::poll_report`]
/// drains queued lifecycle reports, enforces per-job wall-clock deadlines via
/// [`ClockPort`], and polls active handles via [`SpawnedProcess::try_wait`]
/// without blocking, returning `None` while all spawned processes remain active
/// so `Coordinator` can admit parallel work up to `Capacity(N)` or report
/// `TickOutcome::Blocked`. [`WorkerPort::send_cancel`] terminates the active
/// handle via [`SpawnedProcess::kill`]. When termination succeeds it removes
/// the job and queues `CancelAcknowledged` followed by `Failed(Cancelled)`.
/// When termination returns an error it keeps the job tracked in flight without
/// fabricating cancellation reports and retries [`SpawnedProcess::kill`] up to
/// a bounded retry ceiling on subsequent [`WorkerPort::poll_report`] calls. If
/// termination still cannot be confirmed after the retry ceiling, the handle
/// remains retained in flight so scheduler capacity is never released until
/// process exit is actually confirmed.
#[derive(Debug)]
pub struct ConcurrentCliWorkerPort<S: ProcessSpawner, C = SystemClock> {
    config: CliProviderConfig,
    spawner: S,
    clock: C,
    catalog_ids: Vec<PatternId>,
    task_router: CapabilityTaskRouter,
    session: WorkerSessionSlot,
    in_flight: BTreeMap<JobId, InFlightCliJob<S::Handle>>,
    reports: VecDeque<WorkerReport<String>>,
    unacked_report: Option<WorkerReport<String>>,
    failure_diagnostics: FailureDiagnosticCache,
}

impl<S: ProcessSpawner> ConcurrentCliWorkerPort<S, SystemClock> {
    /// Construct a [`ConcurrentCliWorkerPort`] with provider configuration,
    /// spawner, catalog IDs, and the real-OS [`SystemClock`].
    #[must_use]
    pub const fn new(config: CliProviderConfig, spawner: S, catalog_ids: Vec<PatternId>) -> Self {
        Self::with_clock(config, spawner, SystemClock::new(), catalog_ids)
    }
}

impl<S: ProcessSpawner, C> ConcurrentCliWorkerPort<S, C> {
    /// Construct a [`ConcurrentCliWorkerPort`] with an explicit [`ClockPort`]
    /// driving per-job wall-clock deadlines.
    ///
    /// Clock injection is construction-only so active in-flight deadlines can
    /// never be shifted across unrelated clock origins.
    #[must_use]
    pub const fn with_clock(
        config: CliProviderConfig,
        spawner: S,
        clock: C,
        catalog_ids: Vec<PatternId>,
    ) -> Self {
        Self {
            config,
            spawner,
            clock,
            catalog_ids,
            task_router: CapabilityTaskRouter::new(),
            session: WorkerSessionSlot::new(),
            in_flight: BTreeMap::new(),
            reports: VecDeque::new(),
            unacked_report: None,
            failure_diagnostics: FailureDiagnosticCache::new(),
        }
    }

    /// Borrow the active [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }

    /// Attach a per-capability [`CapabilityTaskRouter`] to this worker port.
    #[must_use]
    pub fn with_task_router(mut self, task_router: CapabilityTaskRouter) -> Self {
        self.task_router = task_router;
        self
    }

    /// Borrow the active [`CliProviderConfig`].
    #[inline]
    #[must_use]
    pub const fn config(&self) -> &CliProviderConfig {
        &self.config
    }

    /// Borrow the injected [`ProcessSpawner`].
    #[inline]
    #[must_use]
    pub const fn spawner(&self) -> &S {
        &self.spawner
    }

    /// Mutably borrow the injected [`ProcessSpawner`].
    #[inline]
    #[must_use]
    pub const fn spawner_mut(&mut self) -> &mut S {
        &mut self.spawner
    }

    /// Return the registered `PatternId` list advertised in rendered instructions.
    #[inline]
    #[must_use]
    pub fn catalog_ids(&self) -> &[PatternId] {
        &self.catalog_ids
    }

    /// Replace the advertised `PatternId` list included in subsequent instructions.
    pub fn set_catalog_ids(&mut self, catalog_ids: Vec<PatternId>) {
        self.catalog_ids = catalog_ids;
    }

    /// Borrow the active [`CapabilityTaskRouter`].
    #[inline]
    #[must_use]
    pub const fn task_router(&self) -> &CapabilityTaskRouter {
        &self.task_router
    }

    /// Mutably borrow the active [`CapabilityTaskRouter`].
    #[inline]
    #[must_use]
    pub const fn task_router_mut(&mut self) -> &mut CapabilityTaskRouter {
        &mut self.task_router
    }

    /// Return the count of currently active in-flight `Job`s.
    #[inline]
    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    /// Return the structured [`CliFailureDiagnostic`] recorded for a failed `Job`, if any.
    #[inline]
    #[must_use]
    pub fn failure_diagnostic(&self, job: JobId) -> Option<&CliFailureDiagnostic> {
        self.failure_diagnostics.get(job)
    }

    fn enqueue_completed_job(&mut self, done: CompletedCliJob) {
        if let Some(diag) = done.diagnostic {
            self.failure_diagnostics.record(done.job_id, diag);
        }
        self.reports.push_back(done.report);
        if let Some(follow_up) = done.follow_up {
            self.reports.push_back(follow_up);
        }
    }
}

impl<R: ProcessRunner + Clone + Send + 'static>
    ConcurrentCliWorkerPort<ThreadedProcessSpawner<R>, SystemClock>
{
    /// Construct a [`ConcurrentCliWorkerPort`] wrapping a cloneable [`ProcessRunner`]
    /// in a [`ThreadedProcessSpawner`].
    #[must_use]
    pub fn from_runner(config: CliProviderConfig, runner: R, catalog_ids: Vec<PatternId>) -> Self {
        Self::new(config, ThreadedProcessSpawner::new(runner), catalog_ids)
    }
}

impl<S: ProcessSpawner, C: ClockPort> WorkerPort<String> for ConcurrentCliWorkerPort<S, C> {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        if self.in_flight.contains_key(&job.job_id) {
            return Err(WorkerError::DispatchRejected(format!(
                "job {} is already in flight",
                job.job_id
            )));
        }

        let in_flight_job =
            match prepare_cli_job(&self.config, &self.catalog_ids, &self.task_router, &job) {
                Ok(PreparedCliJob::Synthetic(outcome)) => InFlightCliJob::Synthetic(outcome),
                Ok(PreparedCliJob::Command { spec, schema_file }) => {
                    let effective_timeout =
                        effective_cli_timeout(self.config.timeout_secs, self.spawner.max_timeout());
                    let start_mono = self.clock.now();
                    let (spawn_timeout, budget_ms, live_deadline) = match job.deadline_epoch_ms {
                        Some(deadline_epoch) => {
                            let now_epoch = self.clock.now_epoch_millis();
                            if now_epoch.has_reached(deadline_epoch) {
                                self.failure_diagnostics.record(
                                    job.job_id,
                                    CliFailureDiagnostic::from_kind(CliFailureKind::TimedOut, None),
                                );
                                self.reports.push_back(WorkerReport::Failed {
                                    job: job.job_id,
                                    reason: FailureKind::TimedOut,
                                });
                                return Ok(());
                            }
                            let remaining_ms = deadline_epoch
                                .as_millis()
                                .saturating_sub(now_epoch.as_millis())
                                .min(effective_timeout.as_millis());
                            let spawn_timeout =
                                timeout_secs_for_remaining_ms(remaining_ms, effective_timeout);
                            let live_deadline = start_mono.saturating_add_millis(remaining_ms);
                            (spawn_timeout, Some(remaining_ms), live_deadline)
                        }
                        None => (
                            effective_timeout,
                            None,
                            start_mono.saturating_add_millis(effective_timeout.as_millis()),
                        ),
                    };

                    let spawn_result = self.spawner.spawn_with_env_policy(
                        &spec,
                        &self.config.env_policy,
                        Some(spawn_timeout),
                        budget_ms,
                    );
                    match spawn_result {
                        Ok(mut handle) => {
                            let retained_schema =
                                schema_file.and_then(|file| handle.retain_resource(Box::new(file)));
                            InFlightCliJob::Process(LiveProcess {
                                handle,
                                state: LiveProcessState::Running,
                                deadline: live_deadline,
                                deadline_epoch_ms: job.deadline_epoch_ms,
                                _schema_file: retained_schema,
                            })
                        }
                        Err(failure) => match split_process_failure(failure) {
                            Err((err, unconfirmed_stop)) => {
                                let diagnostic = diagnostic_from_process_error(&err);
                                InFlightCliJob::UnconfirmedInitStop(UnconfirmedCliStop {
                                    handle: UnconfirmedProcessSlot(unconfirmed_stop),
                                    diagnostic,
                                    _schema_file: schema_file,
                                })
                            }
                            Ok(err) => {
                                let diag = diagnostic_from_process_error(&err);
                                let reason = diag.reason();
                                self.failure_diagnostics.record(job.job_id, diag);
                                self.reports
                                    .push_back(WorkerReport::Failed { job: job.job_id, reason });
                                return Ok(());
                            }
                        },
                    }
                }
                Err(diag) => {
                    let reason = diag.reason();
                    self.failure_diagnostics.record(job.job_id, diag);
                    self.reports.push_back(WorkerReport::Failed { job: job.job_id, reason });
                    return Ok(());
                }
            };

        self.reports.push_back(WorkerReport::Started { job: job.job_id });
        drop(self.in_flight.insert(job.job_id, in_flight_job));
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId) {
        let Some(in_flight_job) = self.in_flight.get_mut(&job) else {
            return;
        };
        let done = match in_flight_job {
            InFlightCliJob::UnconfirmedInitStop(_) => return,
            InFlightCliJob::Synthetic(_) => StopReason::Cancelled.into_confirmed_completion(job),
            InFlightCliJob::Process(live) => {
                match live.state {
                    LiveProcessState::Stopping {
                        reason: StopReason::PollFailure(_) | StopReason::TimedOut,
                        ..
                    }
                    | LiveProcessState::UnconfirmedStop { .. } => return,
                    LiveProcessState::Stopping {
                        reason: StopReason::Cancelled,
                        ref mut attempts_remaining,
                    } => {
                        if live.handle.kill().is_err() {
                            *attempts_remaining = attempts_remaining.saturating_sub(1);
                            if *attempts_remaining == 0 {
                                live.state = LiveProcessState::UnconfirmedStop {
                                    reason: StopReason::Cancelled,
                                };
                            }
                            return;
                        }
                    }
                    LiveProcessState::Running => {
                        if live.handle.kill().is_err() {
                            live.state = LiveProcessState::Stopping {
                                reason: StopReason::Cancelled,
                                attempts_remaining: MAX_STOPPING_KILL_ATTEMPTS,
                            };
                            return;
                        }
                    }
                }
                LiveProcess::<S::Handle>::complete_after_confirmed_stop(
                    job,
                    &StopReason::Cancelled,
                    &self.clock,
                    live.deadline,
                    live.deadline_epoch_ms,
                )
            }
        };
        drop(self.in_flight.remove(&job));
        self.enqueue_completed_job(done);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.unacked_report.take() {
            return Some(report);
        }
        if let Some(report) = self.reports.pop_front() {
            return Some(report);
        }

        let mut completed: Option<(JobId, CompletedCliJob)> = None;
        for (&job_id, in_flight_job) in &mut self.in_flight {
            let maybe_done = match in_flight_job {
                InFlightCliJob::Synthetic(outcome) => Some(CompletedCliJob {
                    job_id,
                    report: synthetic_report(job_id, outcome),
                    follow_up: None,
                    diagnostic: None,
                }),
                InFlightCliJob::Process(live) => {
                    live.poll_step(job_id, self.config.provider, &self.clock)
                }
                InFlightCliJob::UnconfirmedInitStop(stop) => {
                    stop.poll_confirmed(job_id).map(|(report, diag)| CompletedCliJob {
                        job_id,
                        report,
                        follow_up: None,
                        diagnostic: Some(diag),
                    })
                }
            };
            if let Some(done) = maybe_done {
                completed = Some((job_id, done));
                break;
            }
        }

        let (job_id, done) = completed?;
        drop(self.in_flight.remove(&job_id));
        self.enqueue_completed_job(done);
        self.reports.pop_front()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.unacked_report.as_ref() {
            return Some(report.clone());
        }
        let next = self.poll_report()?;
        self.unacked_report = Some(next.clone());
        Some(next)
    }

    fn acknowledge_report(&mut self, job: JobId) {
        if self.unacked_report.as_ref().is_some_and(|report| report.job_id() == job) {
            self.unacked_report = None;
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacked_report.clone()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.unacked_report.as_ref().is_some_and(|report| report.job_id() == job)
            || self.reports.iter().any(|report| report.job_id() == job)
            || self.in_flight.contains_key(&job)
        {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn retention_state(&self) -> WorkerRetentionState {
        if self.unacked_report.is_some() || !self.reports.is_empty() || !self.in_flight.is_empty() {
            WorkerRetentionState::RetainingWork
        } else {
            WorkerRetentionState::Clean
        }
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_with_state(binding, retention)
    }

    fn next_job_deadline(&self, target: JobDeadlineTarget) -> Option<EpochMillis> {
        if matches!(
            self.task_router.get(TaskRouteKey::new(
                target.scope,
                target.transition,
                target.capability
            )),
            Some(TaskRoute::Synthetic(_))
        ) {
            return None;
        }
        let effective = effective_cli_timeout(self.config.timeout_secs, self.spawner.max_timeout());
        Some(self.clock.now_epoch_millis().saturating_add_millis(effective.as_millis()))
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        Some(self.clock.now_epoch_millis())
    }
}

#[cfg(test)]
mod tests {
    use core::str::FromStr;
    use std::collections::VecDeque;
    use std::sync::{Arc, Barrier, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use symbiote_atlas::{PatternId, sequence};
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID, ScopeInstanceId};
    use symbiote_petri::{GuardTag, TransitionId};
    use symbiote_runtime::{
        ClockPort, DispatchedJob, ExpansionProposal, ManualClock, MonotonicInstant, WorkerError,
        WorkerJobOwnership, WorkerPort, WorkerReport,
    };

    use super::{
        CliFailureClass, CliFailureDiagnostic, CliFailureSummary, CliWorkerPort,
        ConcurrentCliWorkerPort, MAX_FAILURE_SUMMARY_BYTES, MAX_STOPPING_KILL_ATTEMPTS,
    };
    use crate::provider::{CliProviderConfig, CliProviderKind, PromptText};
    use crate::routing::{
        CapabilityTaskRouter, CliTaskRoute, SyntheticOutcome, TaskRoute, TaskRouteKey,
        UnroutedJobPolicy,
    };
    use crate::runner::{
        CliTimeoutSecs, CommandSpec, ExitCode, FakeProcessRunner, ProcessError, ProcessExit,
        ProcessOutput, ProcessRunner, ProcessSpawner, SpawnedProcess, WorkingDir,
    };

    mod cli_failure_class {
        use verin::ClosedSet;

        use super::*;

        #[test]
        fn round_trips_closed_set_failure_kind_and_default_summaries() {
            assert_eq!(CliFailureClass::members().len(), 12);
            for (idx, &class) in CliFailureClass::members().iter().enumerate() {
                assert_eq!(class.index(), idx);
                assert_eq!(*class.refined_index().as_inner(), idx);
                assert_eq!(CliFailureClass::verus_from_index(idx), Some(class));
                assert_eq!(
                    CliFailureClass::verus_parse_bytes(class.as_str().as_bytes()),
                    Some(class)
                );
                assert_eq!(CliFailureClass::parse(class.as_str()), Ok(class));
                assert_eq!(CliFailureClass::from_str(class.as_str()), Ok(class));
                assert_eq!(class.to_string(), class.as_str());
                assert_ne!(class.default_summary(), "");
                assert!(!class.default_summary().contains('\n'));
            }
            assert_eq!(CliFailureClass::SpawnFailed.failure_kind(), FailureKind::CapabilityError);
            assert_eq!(CliFailureClass::PollFailed.failure_kind(), FailureKind::CapabilityError);
            assert_eq!(CliFailureClass::ProcessExit.failure_kind(), FailureKind::CapabilityError);
            assert_eq!(CliFailureClass::ProviderError.failure_kind(), FailureKind::CapabilityError);
            assert_eq!(
                CliFailureClass::UnroutedJob.failure_kind(),
                FailureKind::ValidationRejected
            );
            assert_eq!(
                CliFailureClass::PromptTooLarge.failure_kind(),
                FailureKind::ValidationRejected
            );
            assert_eq!(
                CliFailureClass::EmptyOutput.failure_kind(),
                FailureKind::ValidationRejected
            );
            assert_eq!(
                CliFailureClass::MalformedOutput.failure_kind(),
                FailureKind::ValidationRejected
            );
            assert_eq!(
                CliFailureClass::MissingAssistantText.failure_kind(),
                FailureKind::ValidationRejected
            );
            assert_eq!(
                CliFailureClass::ValidationRejected.failure_kind(),
                FailureKind::ValidationRejected
            );
            assert_eq!(CliFailureClass::Cancelled.failure_kind(), FailureKind::Cancelled);
            assert_eq!(CliFailureClass::TimedOut.failure_kind(), FailureKind::TimedOut);
            assert_eq!(CliFailureClass::verus_from_index(12), None);
            assert!(CliFailureClass::parse("unknown").is_err());
        }
    }

    mod cli_failure_diagnostic {
        use super::*;

        #[test]
        fn exposes_accessors_and_falls_back_to_default_summary() {
            let empty_diag =
                CliFailureDiagnostic::try_new(CliFailureClass::EmptyOutput, None, None);
            assert!(empty_diag.is_ok());
            if let Ok(empty_diag) = empty_diag {
                assert_eq!(empty_diag.class(), CliFailureClass::EmptyOutput);
                assert_eq!(empty_diag.reason(), FailureKind::ValidationRejected);
                assert_eq!(empty_diag.exit(), None);
                assert_eq!(empty_diag.failed_exit(), None);
                assert_eq!(empty_diag.detail(), None);
                assert_eq!(empty_diag.summary(), CliFailureClass::EmptyOutput.default_summary());
            }

            // Contradictory (class, exit) states must be rejected by try_new.
            assert_eq!(
                CliFailureDiagnostic::try_new(CliFailureClass::ProcessExit, None, None),
                Err(super::super::CliFailureDiagnosticError::MissingFailedProcessExit)
            );
            assert_eq!(
                CliFailureDiagnostic::try_new(
                    CliFailureClass::ProcessExit,
                    Some(ProcessExit::SUCCESS),
                    None,
                ),
                Err(super::super::CliFailureDiagnosticError::SuccessfulProcessExit)
            );
        }

        #[test]
        fn rejects_contradictory_class_exit_combinations_and_displays_errors() {
            for class in CliFailureClass::members() {
                if *class == CliFailureClass::ProcessExit {
                    continue;
                }
                for exit in [
                    ProcessExit::SUCCESS,
                    ProcessExit::Exited(ExitCode::const_new::<1>()),
                    ProcessExit::Signaled,
                ] {
                    assert_eq!(
                        CliFailureDiagnostic::try_new(*class, Some(exit), None),
                        Err(super::super::CliFailureDiagnosticError::UnexpectedProcessExit(*class))
                    );
                }
                assert!(CliFailureDiagnostic::try_new(*class, None, None).is_ok());
            }
            for err in [
                super::super::CliFailureDiagnosticError::MissingFailedProcessExit,
                super::super::CliFailureDiagnosticError::SuccessfulProcessExit,
                super::super::CliFailureDiagnosticError::UnexpectedProcessExit(
                    CliFailureClass::Cancelled,
                ),
            ] {
                assert_ne!(err.to_string(), "");
                let dyn_err: &dyn core::error::Error = &err;
                assert_eq!(dyn_err.to_string(), err.to_string());
            }
        }

        #[test]
        fn validates_summary_lines_and_process_exit_accessors() {
            let detail = CliFailureSummary::try_new("  exit code 2: unknown flag  ".to_owned());
            assert_eq!(
                detail.as_ref().map(CliFailureSummary::as_str),
                Ok("exit code 2: unknown flag")
            );
            assert!(CliFailureSummary::try_new(String::new()).is_err());
            assert!(CliFailureSummary::try_new("x".repeat(MAX_FAILURE_SUMMARY_BYTES + 1)).is_err());
            for bad in [
                "line1\nline2",
                "line1\rline2",
                "line1\r\nline2",
                "tab\tinside",
                "nel\u{0085}line",
                "lsep\u{2028}line",
                "psep\u{2029}line",
                "nul\0inside",
            ] {
                let err = CliFailureSummary::try_new(bad.to_owned());
                assert!(err.as_ref().is_err_and(|e| !e.to_string().is_empty()));
                if let Err(e) = err {
                    let dyn_err: &dyn core::error::Error = &e;
                    assert_eq!(dyn_err.to_string(), e.to_string());
                }
            }
            assert_eq!(
                CliFailureSummary::try_new("invalid token ‘foo’".to_owned())
                    .as_ref()
                    .map(CliFailureSummary::as_str),
                Ok("invalid token ‘foo’")
            );
            let single_err = super::super::SingleLineSummaryError;
            let dyn_single_err: &dyn core::error::Error = &single_err;
            assert_eq!(dyn_single_err.to_string(), single_err.to_string());
            if let Ok(summary) = detail {
                let diag = CliFailureDiagnostic::try_new(
                    CliFailureClass::ProcessExit,
                    Some(ProcessExit::Exited(ExitCode::const_new::<2>())),
                    Some(summary.clone()),
                );
                assert!(diag.is_ok());
                if let Ok(diag) = diag {
                    assert_eq!(diag.class(), CliFailureClass::ProcessExit);
                    assert_eq!(diag.reason(), FailureKind::CapabilityError);
                    assert_eq!(diag.exit(), Some(ProcessExit::Exited(ExitCode::const_new::<2>())));
                    assert_eq!(
                        diag.failed_exit(),
                        Some(crate::runner::FailedProcessExit::Exited(
                            crate::runner::NonZeroExitCode::const_new::<2>()
                        ))
                    );
                    assert_eq!(diag.detail(), Some(&summary));
                    assert_eq!(diag.summary(), "exit code 2: unknown flag");
                }
                let sig_diag = CliFailureDiagnostic::process_exit(
                    crate::runner::FailedProcessExit::Signaled,
                    None,
                );
                assert_eq!(sig_diag.class(), CliFailureClass::ProcessExit);
                assert_eq!(sig_diag.exit(), Some(ProcessExit::Signaled));
                assert_eq!(
                    sig_diag.failed_exit(),
                    Some(crate::runner::FailedProcessExit::Signaled)
                );
            }
        }
    }

    mod cli_failure_summary {
        use super::*;

        mod try_new {
            use super::*;

            #[test]
            fn trims_ascii_whitespace_and_rejects_empty_or_multiline_inputs() {
                let parsed = CliFailureSummary::try_new("  ok summary  ".to_owned());
                assert_eq!(parsed.as_ref().map(CliFailureSummary::as_str), Ok("ok summary"));
                assert!(CliFailureSummary::try_new(String::new()).is_err());
                assert!(CliFailureSummary::try_new("bad\nline".to_owned()).is_err());
                assert!(CliFailureSummary::try_new("bad\rline".to_owned()).is_err());
            }
        }

        mod as_str {
            use super::*;

            #[test]
            fn returns_validated_summary_slice() {
                let summary = CliFailureSummary::try_new("  ok summary  ".to_owned());
                assert_eq!(summary.as_ref().map(CliFailureSummary::as_str), Ok("ok summary"));
            }
        }

        mod as_inner {
            use super::*;

            #[test]
            fn borrows_underlying_validated_string() {
                let summary = CliFailureSummary::try_new("  ok summary  ".to_owned());
                assert_eq!(summary.as_ref().map(|item| item.as_inner().as_str()), Ok("ok summary"));
            }
        }

        mod into_inner {
            use super::*;

            #[test]
            fn returns_owned_validated_string() {
                let summary = CliFailureSummary::try_new("  ok summary  ".to_owned());
                assert_eq!(summary.map(CliFailureSummary::into_inner), Ok("ok summary".to_owned()));
            }
        }

        mod as_ref {
            use super::*;

            mod str {
                use super::*;

                #[test]
                fn returns_validated_str_reference() {
                    let summary = CliFailureSummary::try_new("  ok summary  ".to_owned());
                    assert_eq!(summary.as_ref().map(AsRef::as_ref), Ok("ok summary"));
                }
            }
        }

        mod core {
            use super::*;

            mod str {
                use super::*;

                mod from_str {
                    use super::*;

                    #[test]
                    fn parses_trimmed_single_line_and_rejects_invalid_strings() {
                        let parsed = "  ok summary  ".parse::<CliFailureSummary>();
                        assert_eq!(
                            parsed.as_ref().map(CliFailureSummary::as_str),
                            Ok("ok summary")
                        );
                        assert!(CliFailureSummary::from_str("").is_err());
                        assert!(CliFailureSummary::from_str("bad\nline").is_err());
                    }
                }
            }

            mod fmt {
                use super::*;

                mod display {
                    use super::*;

                    mod fmt {
                        use super::*;

                        #[test]
                        fn formats_validated_summary_text() {
                            let summary = CliFailureSummary::try_new("  ok summary  ".to_owned());
                            assert_eq!(
                                summary.as_ref().map(ToString::to_string),
                                Ok("ok summary".to_owned())
                            );
                        }
                    }
                }
            }
        }

        mod try_from {
            use super::*;

            mod str {
                use super::*;

                #[test]
                fn converts_str_inputs_with_validation() {
                    let from_ref = CliFailureSummary::try_from("  from str  ");
                    assert_eq!(from_ref.as_ref().map(CliFailureSummary::as_str), Ok("from str"));
                    assert!(CliFailureSummary::try_from("").is_err());
                }
            }

            mod string {
                use super::*;

                #[test]
                fn converts_string_inputs_with_validation() {
                    let from_owned = CliFailureSummary::try_from("  from string  ".to_owned());
                    assert_eq!(
                        from_owned.as_ref().map(CliFailureSummary::as_str),
                        Ok("from string")
                    );
                    assert!(CliFailureSummary::try_from("bad\rline".to_owned()).is_err());
                }
            }
        }
    }

    fn make_job(
        job_id: JobId,
        capability: CapabilityId,
        items: Vec<&str>,
    ) -> DispatchedJob<String> {
        let ctx = Context::try_new(items.into_iter().map(ToOwned::to_owned).collect())
            .unwrap_or_default();
        DispatchedJob {
            job_id,
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(capability, ctx),
            deadline_epoch_ms: None,
        }
    }

    mod cli_worker_port {
        use super::*;

        #[test]
        fn exposes_accessors_and_updates_catalog_ids() {
            let mut port =
                CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
            assert_eq!(port.config().provider, CliProviderKind::Agy);
            assert_eq!(port.runner().remaining(), 0);
            port.runner_mut().push_stdout("ok");
            assert_eq!(port.runner().remaining(), 1);
            assert_eq!(port.catalog_ids(), &[]);
            assert_eq!(port.pending_count(), 0);

            if let Ok(pid) = PatternId::try_new("core/expand".to_owned()) {
                port.set_catalog_ids(vec![pid.clone()]);
                assert_eq!(port.catalog_ids(), &[pid]);
            }
        }

        mod worker_port {
            use super::*;

            #[test]
            fn executes_agy_and_codex_success_with_inline_expansion() {
                let wf = sequence(vec![CapabilityId::const_new::<9>()]);
                let checked = wf.ok().and_then(|workflow| {
                    let wf_json = serde_json::to_value(&workflow).ok()?;
                    let payload = serde_json::json!({
                        "outcome": 1,
                        "context_delta": ["step-done"],
                        "expansion": { "InlineWorkflow": wf_json }
                    });
                    let agy_receipt = serde_json::json!({
                        "status": "SUCCESS",
                        "conversation_id": "conv-1",
                        "structured_output": payload
                    });

                    let mut runner = FakeProcessRunner::new();
                    runner.push_stdout(agy_receipt.to_string());
                    let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());

                    let job = make_job(
                        JobId::const_new::<1>(),
                        CapabilityId::const_new::<2>(),
                        vec!["seed"],
                    );
                    assert_eq!(port.dispatch(job), Ok(()));
                    assert_eq!(port.pending_count(), 1);
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Started { job: JobId::const_new::<1>() })
                    );
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Succeeded {
                            job: JobId::const_new::<1>(),
                            outcome: GuardTag::const_new::<1>(),
                            context_delta: vec!["step-done".to_owned()],
                            expansion: Some(ExpansionProposal::Inline(workflow)),
                        })
                    );
                    assert_eq!(port.poll_report(), None);
                    assert_eq!(port.runner().recorded().len(), 1);
                    Some(())
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn parses_fenced_json_inside_agy_receipt_response_end_to_end() {
                let agy_receipt = serde_json::json!({
                    "status": "SUCCESS",
                    "conversation_id": "conv-fenced",
                    "response": "Completed edits.\n```json\n{\"outcome\":1,\"context_delta\":[\"edited-ok\"]}\n```"
                });
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(agy_receipt.to_string());
                let mut port = CliWorkerPort::new(
                    CliProviderConfig::agy()
                        .with_execution_mode(crate::provider::CliExecutionMode::WorkspaceWrite),
                    runner,
                    Vec::new(),
                );

                let job = make_job(JobId::const_new::<7>(), CapabilityId::const_new::<2>(), vec![]);
                assert_eq!(port.dispatch(job), Ok(()));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Started { job: JobId::const_new::<7>() })
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Succeeded {
                        job: JobId::const_new::<7>(),
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec!["edited-ok".to_owned()],
                        expansion: None,
                    })
                );
                assert_eq!(port.runner().recorded().len(), 1);
                assert_eq!(
                    &port.runner().recorded()[0].args.as_slice()[..5],
                    &["--sandbox", "--output-format", "json", "--mode", "auto"]
                );
            }

            #[test]
            fn maps_spawn_nonzero_provider_error_and_validation_failures_accurately() {
                let mut runner = FakeProcessRunner::new();
                // Job 1: spawn failure -> CapabilityError.
                runner.push_error(ProcessError::SpawnFailed {
                    program: "codex".to_owned(),
                    detail: "missing".to_owned(),
                });
                // Job 2: non-zero exit -> CapabilityError.
                runner.push_output(ProcessOutput::new(
                    ProcessExit::Exited(ExitCode::const_new::<1>()),
                    String::new(),
                    "failed".to_owned(),
                ));
                // Job 3: provider-reported error in JSONL -> CapabilityError.
                runner.push_stdout(r#"{"type":"error","message":"quota exceeded"}"#);
                // Job 4: empty stdout -> ValidationRejected.
                runner.push_stdout("   ");
                // Job 5: malformed ProviderResponseDto JSON -> ValidationRejected.
                runner.push_stdout(
                    r#"{"type":"item.completed","item":{"type":"agent_message","text":"{\"outcome\":0,\"context_delta\":[]}"}}"#,
                );

                let mut port = CliWorkerPort::new(CliProviderConfig::codex(), runner, Vec::new());
                let expected = [
                    (JobId::const_new::<1>(), FailureKind::CapabilityError),
                    (JobId::const_new::<2>(), FailureKind::CapabilityError),
                    (JobId::const_new::<3>(), FailureKind::CapabilityError),
                    (JobId::const_new::<4>(), FailureKind::ValidationRejected),
                    (JobId::const_new::<5>(), FailureKind::ValidationRejected),
                ];

                for (job_id, reason) in expected {
                    assert_eq!(
                        port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                        Ok(())
                    );
                    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Failed { job: job_id, reason })
                    );
                }
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.runner().recorded().len(), 5);
                assert_eq!(
                    port.failure_diagnostic(JobId::const_new::<1>())
                        .map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::SpawnFailed)
                );
                assert_eq!(
                    port.failure_diagnostic(JobId::const_new::<2>())
                        .map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::ProcessExit)
                );
                assert_eq!(
                    port.failure_diagnostic(JobId::const_new::<2>())
                        .and_then(CliFailureDiagnostic::exit),
                    Some(ProcessExit::Exited(ExitCode::const_new::<1>()))
                );
                assert!(port.failure_diagnostic(JobId::const_new::<2>()).is_some_and(|d| {
                    d.summary() == "exit code 1" && !d.summary().contains("failed")
                }));
                assert_eq!(
                    port.failure_diagnostic(JobId::const_new::<3>())
                        .map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::ProviderError)
                );
                assert!(port.failure_diagnostic(JobId::const_new::<3>()).is_some_and(|d| {
                    d.summary() == CliFailureClass::ProviderError.default_summary()
                        && !d.summary().contains("quota exceeded")
                }));
                assert_eq!(
                    port.failure_diagnostic(JobId::const_new::<4>())
                        .map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::EmptyOutput)
                );
                assert_eq!(
                    port.failure_diagnostic(JobId::const_new::<5>())
                        .map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::ValidationRejected)
                );
            }

            #[test]
            fn records_detailed_diagnostics_for_exit_gateway_prompt_limit_and_eviction() {
                let mut runner = FakeProcessRunner::new();
                // Job 1: signaled exit with empty stderr falls back to stdout excerpt.
                runner.push_output(ProcessOutput::new(
                    ProcessExit::Signaled,
                    "  killed\nby\tsignal  ".to_owned(),
                    "   ".to_owned(),
                ));
                // Job 2: non-zero exit with empty stdout and stderr uses exit display.
                runner.push_output(ProcessOutput::new(
                    ProcessExit::Exited(ExitCode::const_new::<42>()),
                    String::new(),
                    String::new(),
                ));
                // Job 3: malformed JSON receipt.
                runner.push_stdout("{not-json");
                // Job 4: missing assistant text.
                runner.push_stdout(r#"{"status":"SUCCESS","response":"   "}"#);
                // Job 5: rejected payload containing sensitive text reports structured error without echoing raw payload.
                let secret_marker = "TOKEN=super-secret-payload-value";
                let long_prose = format!("line1\n{secret_marker}\t{}", "z".repeat(400));
                runner.push_stdout(
                    serde_json::json!({ "status": "SUCCESS", "response": long_prose }).to_string(),
                );

                let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());
                let cases = [
                    (JobId::const_new::<1>(), CliFailureClass::ProcessExit),
                    (JobId::const_new::<2>(), CliFailureClass::ProcessExit),
                    (JobId::const_new::<3>(), CliFailureClass::MalformedOutput),
                    (JobId::const_new::<4>(), CliFailureClass::MissingAssistantText),
                    (JobId::const_new::<5>(), CliFailureClass::ValidationRejected),
                ];
                for (job_id, expected_class) in cases {
                    assert_eq!(
                        port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                        Ok(())
                    );
                    drop(port.poll_report());
                    let rep = port.poll_report();
                    assert!(matches!(rep, Some(WorkerReport::Failed { job, .. }) if job == job_id));
                    let diag = port.failure_diagnostic(job_id);
                    assert_eq!(diag.map(CliFailureDiagnostic::class), Some(expected_class));
                    assert!(diag.is_some_and(|d| !d.summary().contains('\n')));
                }
                assert!(port.failure_diagnostic(JobId::const_new::<5>()).is_some_and(|d| {
                    d.summary().contains("json syntax error at line 1 column 1")
                        && !d.summary().contains(secret_marker)
                        && !d.summary().contains("TOKEN=")
                }));
                assert!(port.failure_diagnostic(JobId::const_new::<1>()).is_some_and(|d| {
                    d.summary() == "terminated by signal"
                        && !d.summary().contains("killed by signal")
                }));
                assert!(
                    port.failure_diagnostic(JobId::const_new::<2>())
                        .is_some_and(|d| d.summary() == "exit code 42")
                );

                // Job 6: oversized context triggers PromptTooLarge without invoking runner.
                let huge = "x".repeat(crate::provider::MAX_PROMPT_BYTES + 16);
                let huge_job = make_job(
                    JobId::const_new::<6>(),
                    CapabilityId::const_new::<1>(),
                    vec![huge.as_str()],
                );
                assert_eq!(port.dispatch(huge_job), Ok(()));
                drop(port.poll_report());
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed {
                        job: JobId::const_new::<6>(),
                        reason: FailureKind::ValidationRejected,
                    })
                );
                assert_eq!(
                    port.failure_diagnostic(JobId::const_new::<6>())
                        .map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::PromptTooLarge)
                );

                // Bounded retention evicts oldest diagnostic past 256 failed jobs.
                for raw in 10u64..=270 {
                    if let Ok(job_id) = JobId::try_new(raw) {
                        let job =
                            make_job(job_id, CapabilityId::const_new::<1>(), vec![huge.as_str()]);
                        assert_eq!(port.dispatch(job), Ok(()));
                        drop(port.poll_report());
                        drop(port.poll_report());
                    }
                }
                assert_eq!(port.failure_diagnostic(JobId::const_new::<1>()), None);
                assert_eq!(
                    port.failure_diagnostic(JobId::const_new::<270>())
                        .map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::PromptTooLarge)
                );
            }

            #[test]
            fn validation_diagnostics_redact_raw_json_values_and_pattern_ids() {
                let secret = "TOKEN=super-secret-payload-value";
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(
                    serde_json::json!({
                        "status": "SUCCESS",
                        "response": format!(r#"{{"outcome":"{secret}","context_delta":[]}}"#)
                    })
                    .to_string(),
                );
                runner.push_stdout(
                    serde_json::json!({
                        "status": "SUCCESS",
                        "response": format!(
                            r#"{{"outcome":1,"context_delta":[],"expansion":{{"PatternRef":{{"id":"{secret}"}}}}}}"#
                        )
                    })
                    .to_string(),
                );
                let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());
                for (job_id, expected_fragment) in [
                    (JobId::const_new::<1>(), "json data error at line 1 column"),
                    (JobId::const_new::<2>(), "invalid pattern identifier"),
                ] {
                    assert_eq!(
                        port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                        Ok(())
                    );
                    drop(port.poll_report());
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Failed {
                            job: job_id,
                            reason: FailureKind::ValidationRejected,
                        })
                    );
                    let diag = port.failure_diagnostic(job_id);
                    assert_eq!(
                        diag.map(CliFailureDiagnostic::class),
                        Some(CliFailureClass::ValidationRejected)
                    );
                    assert!(diag.is_some_and(|d| {
                        d.summary().contains(expected_fragment)
                            && !d.summary().contains(secret)
                            && !d.summary().contains("TOKEN=")
                    }));
                }
            }

            #[test]
            fn fail_closed_unrouted_policy_rejects_unmatched_jobs_without_spawning() {
                let router =
                    CapabilityTaskRouter::new().with_unrouted_policy(UnroutedJobPolicy::FailClosed);

                let mut sync_port = CliWorkerPort::new(
                    CliProviderConfig::agy(),
                    FakeProcessRunner::new(),
                    Vec::new(),
                )
                .with_task_router(router.clone());
                let job =
                    make_job(JobId::const_new::<41>(), CapabilityId::const_new::<7>(), vec![]);
                assert_eq!(sync_port.dispatch(job.clone()), Ok(()));
                assert_eq!(
                    sync_port.poll_report(),
                    Some(WorkerReport::Started { job: JobId::const_new::<41>() })
                );
                assert_eq!(
                    sync_port.poll_report(),
                    Some(WorkerReport::Failed {
                        job: JobId::const_new::<41>(),
                        reason: FailureKind::ValidationRejected,
                    })
                );
                assert_eq!(sync_port.runner().recorded(), []);
                assert_eq!(
                    sync_port
                        .failure_diagnostic(JobId::const_new::<41>())
                        .map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::UnroutedJob)
                );

                let mut conc_port = ConcurrentCliWorkerPort::from_runner(
                    CliProviderConfig::agy(),
                    FakeProcessRunner::new(),
                    Vec::new(),
                )
                .with_task_router(router);
                assert_eq!(conc_port.dispatch(job), Ok(()));
                assert_eq!(
                    conc_port.poll_report(),
                    Some(WorkerReport::Failed {
                        job: JobId::const_new::<41>(),
                        reason: FailureKind::ValidationRejected,
                    })
                );
                assert_eq!(
                    conc_port
                        .failure_diagnostic(JobId::const_new::<41>())
                        .map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::UnroutedJob)
                );
            }

            #[test]
            fn evicts_failure_diagnostics_in_fifo_order_not_lowest_job_id() {
                let huge = "x".repeat(crate::provider::MAX_PROMPT_BYTES + 16);
                let mut sync_port =
                    CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), vec![]);
                let mut conc_port = ConcurrentCliWorkerPort::from_runner(
                    CliProviderConfig::agy(),
                    FakeProcessRunner::new(),
                    vec![],
                );

                // Record 2..=256 (255 entries), then 1 (256th), then 257 (257th -> evicts 2).
                let sequence: Vec<u64> = (2u64..=256).chain([1u64, 257u64]).collect();
                for raw in sequence {
                    if let Ok(job_id) = JobId::try_new(raw) {
                        let job =
                            make_job(job_id, CapabilityId::const_new::<1>(), vec![huge.as_str()]);
                        assert_eq!(sync_port.dispatch(job.clone()), Ok(()));
                        drop(sync_port.poll_report());
                        drop(sync_port.poll_report());

                        assert_eq!(conc_port.dispatch(job), Ok(()));
                        drop(conc_port.poll_report());
                        drop(conc_port.poll_report());
                    }
                }

                // Oldest recorded JobId (2) must be evicted while later-recorded JobId (1) survives.
                assert_eq!(sync_port.failure_diagnostic(JobId::const_new::<2>()), None);
                assert_eq!(
                    sync_port
                        .failure_diagnostic(JobId::const_new::<1>())
                        .map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::PromptTooLarge)
                );
                assert_eq!(
                    sync_port
                        .failure_diagnostic(JobId::const_new::<3>())
                        .map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::PromptTooLarge)
                );
                assert_eq!(
                    sync_port
                        .failure_diagnostic(JobId::const_new::<257>())
                        .map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::PromptTooLarge)
                );

                assert_eq!(conc_port.failure_diagnostic(JobId::const_new::<2>()), None);
                assert_eq!(
                    conc_port
                        .failure_diagnostic(JobId::const_new::<1>())
                        .map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::PromptTooLarge)
                );
                assert_eq!(
                    conc_port
                        .failure_diagnostic(JobId::const_new::<3>())
                        .map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::PromptTooLarge)
                );
                assert_eq!(
                    conc_port
                        .failure_diagnostic(JobId::const_new::<257>())
                        .map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::PromptTooLarge)
                );

                // Re-recording JobId 3 refreshes its recency so 4 becomes oldest next.
                let refresh_job = make_job(
                    JobId::const_new::<3>(),
                    CapabilityId::const_new::<1>(),
                    vec![huge.as_str()],
                );
                assert_eq!(sync_port.dispatch(refresh_job), Ok(()));
                drop(sync_port.poll_report());
                drop(sync_port.poll_report());

                let next_job = make_job(
                    JobId::const_new::<258>(),
                    CapabilityId::const_new::<1>(),
                    vec![huge.as_str()],
                );
                assert_eq!(sync_port.dispatch(next_job), Ok(()));
                drop(sync_port.poll_report());
                drop(sync_port.poll_report());

                assert_eq!(sync_port.failure_diagnostic(JobId::const_new::<4>()), None);
                assert_eq!(
                    sync_port
                        .failure_diagnostic(JobId::const_new::<3>())
                        .map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::PromptTooLarge)
                );
            }

            #[test]
            fn pre_execution_cancel_emits_cancel_acknowledged_and_failed_without_spawning() {
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(
                    r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[]}"}"#,
                );
                let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());

                let job_id = JobId::const_new::<11>();
                assert_eq!(
                    port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                    Ok(())
                );
                port.send_cancel(job_id);

                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: job_id })
                );
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled })
                );
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.runner().recorded(), []);
                assert_eq!(port.runner().remaining(), 1);
            }

            #[test]
            fn applies_per_capability_cli_routes_and_synthetic_outcomes() {
                let setup = PromptText::from_str("Work in task worktree A.")
                    .ok()
                    .zip(WorkingDir::from_str("/workspace/wt-task-a").ok())
                    .zip(Context::try_new(vec!["joined-ok".to_owned()]).ok());

                let checked = setup.map(|((instr, dir), delta)| {
                    let mut router = CapabilityTaskRouter::new();
                    assert_eq!(
                        router.insert(
                            TaskRouteKey::root(
                                TransitionId::const_new::<1>(),
                                CapabilityId::const_new::<10>(),
                            ),
                            TaskRoute::Cli(
                                CliTaskRoute::with_instructions(instr)
                                    .with_working_dir_override(dir.clone()),
                            ),
                        ),
                        Ok(None)
                    );
                    assert_eq!(
                        router.insert(
                            TaskRouteKey::root(
                                TransitionId::const_new::<1>(),
                                CapabilityId::const_new::<20>(),
                            ),
                            TaskRoute::Synthetic(SyntheticOutcome::new(
                                GuardTag::const_new::<3>(),
                                delta,
                            )),
                        ),
                        Ok(None)
                    );

                    let mut runner = FakeProcessRunner::new();
                    runner.push_stdout(
                        r#"{"type":"item.completed","item":{"type":"agent_message","text":"{\"outcome\":1,\"context_delta\":[\"cli-done\"]}"}}"#,
                    );
                    let mut port = CliWorkerPort::new(CliProviderConfig::codex(), runner, Vec::new())
                        .with_task_router(router);
                    assert_eq!(port.task_router().len(), 2);
                    assert_eq!(port.task_router_mut().len(), 2);

                    // Routed CLI capability gets custom instructions and WorkingDir override.
                    let cli_job = make_job(
                        JobId::const_new::<1>(),
                        CapabilityId::const_new::<10>(),
                        vec!["seed"],
                    );
                    assert_eq!(port.dispatch(cli_job), Ok(()));
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Started { job: JobId::const_new::<1>() })
                    );
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Succeeded {
                            job: JobId::const_new::<1>(),
                            outcome: GuardTag::const_new::<1>(),
                            context_delta: vec!["cli-done".to_owned()],
                            expansion: None,
                        })
                    );

                    // Routed Synthetic capability resolves without spawning any process.
                    let syn_job = make_job(
                        JobId::const_new::<2>(),
                        CapabilityId::const_new::<20>(),
                        vec![],
                    );
                    assert_eq!(port.dispatch(syn_job), Ok(()));
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Started { job: JobId::const_new::<2>() })
                    );
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Succeeded {
                            job: JobId::const_new::<2>(),
                            outcome: GuardTag::const_new::<3>(),
                            context_delta: vec!["joined-ok".to_owned()],
                            expansion: None,
                        })
                    );
                    assert_eq!(port.poll_report(), None);

                    let recorded = port.runner().recorded();
                    assert_eq!(recorded.len(), 1);
                    assert_eq!(recorded[0].working_dir, Some(dir));
                    assert!(recorded[0].stdin.contains("Work in task worktree A."));
                    assert!(recorded[0].stdin.contains("seed"));
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn isolates_root_routes_from_child_scopes_and_spliced_transitions() {
                let setup = PromptText::from_str("Work in task worktree A.")
                    .ok()
                    .zip(WorkingDir::from_str("/workspace/wt-task-a").ok())
                    .zip(Context::try_new(vec!["joined-ok".to_owned()]).ok());

                let checked = setup.map(|((instr, dir), delta)| {
                    let mut router = CapabilityTaskRouter::new();
                    assert_eq!(
                        router.insert(
                            TaskRouteKey::root(
                                TransitionId::const_new::<1>(),
                                CapabilityId::const_new::<10>(),
                            ),
                            TaskRoute::Cli(
                                CliTaskRoute::with_instructions(instr)
                                    .with_working_dir_override(dir),
                            ),
                        ),
                        Ok(None)
                    );
                    assert_eq!(
                        router.insert(
                            TaskRouteKey::root(
                                TransitionId::const_new::<1>(),
                                CapabilityId::const_new::<20>(),
                            ),
                            TaskRoute::Synthetic(SyntheticOutcome::new(
                                GuardTag::const_new::<3>(),
                                delta,
                            )),
                        ),
                        Ok(None)
                    );

                    let mut runner = FakeProcessRunner::new();
                    runner.push_stdout(
                        r#"{"type":"item.completed","item":{"type":"agent_message","text":"{\"outcome\":1,\"context_delta\":[\"child-cli\"]}"}}"#,
                    );
                    runner.push_stdout(
                        r#"{"type":"item.completed","item":{"type":"agent_message","text":"{\"outcome\":1,\"context_delta\":[\"spliced-cli\"]}"}}"#,
                    );
                    let mut port = CliWorkerPort::new(CliProviderConfig::codex(), runner, Vec::new())
                        .with_task_router(router);

                    // Child-scope job with colliding synthetic capability must NOT forge synthetic outcome.
                    let child_syn_collide = DispatchedJob {
                        job_id: JobId::const_new::<3>(),
                        scope: ScopeInstanceId::const_new::<2>(),
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(
                            CapabilityId::const_new::<20>(),
                            Context::empty(),
                        ),
                        deadline_epoch_ms: None,
                    };
                    assert_eq!(port.dispatch(child_syn_collide), Ok(()));
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Started { job: JobId::const_new::<3>() })
                    );
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Succeeded {
                            job: JobId::const_new::<3>(),
                            outcome: GuardTag::const_new::<1>(),
                            context_delta: vec!["child-cli".to_owned()],
                            expansion: None,
                        })
                    );

                    // Root-spliced transition with colliding CLI capability must NOT hijack worktree/instructions.
                    let spliced_cli_collide = DispatchedJob {
                        job_id: JobId::const_new::<4>(),
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<9>(),
                        input: EffectiveInput::new(
                            CapabilityId::const_new::<10>(),
                            Context::empty(),
                        ),
                        deadline_epoch_ms: None,
                    };
                    assert_eq!(port.dispatch(spliced_cli_collide), Ok(()));
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Started { job: JobId::const_new::<4>() })
                    );
                    assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Succeeded {
                            job: JobId::const_new::<4>(),
                            outcome: GuardTag::const_new::<1>(),
                            context_delta: vec!["spliced-cli".to_owned()],
                            expansion: None,
                        })
                    );
                    assert_eq!(port.poll_report(), None);

                    let recorded = port.runner().recorded();
                    assert_eq!(recorded.len(), 2);
                    for spec in recorded {
                        assert_eq!(spec.working_dir, None);
                        assert!(!spec.stdin.contains("Work in task worktree A."));
                    }
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn retains_unacknowledged_reports_and_tracks_job_ownership() {
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(
                    r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"cli-ok\"]}"}"#,
                );
                let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());
                let j1 = JobId::const_new::<1>();
                let other = JobId::const_new::<99>();

                assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Unknown);
                assert_eq!(port.poll_durable_report(), None);
                port.acknowledge_report(j1);

                assert_eq!(
                    port.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec!["seed"])),
                    Ok(())
                );
                assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);
                assert_eq!(port.job_ownership(other), WorkerJobOwnership::Unknown);

                let started = WorkerReport::Started { job: j1 };
                assert_eq!(port.poll_durable_report(), Some(started.clone()));
                assert_eq!(port.poll_durable_report(), Some(started.clone()));
                port.acknowledge_report(other);
                assert_eq!(port.poll_durable_report(), Some(started));
                port.acknowledge_report(j1);
                assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);

                let succeeded = WorkerReport::Succeeded {
                    job: j1,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec!["cli-ok".to_owned()],
                    expansion: None,
                };
                assert_eq!(port.poll_durable_report(), Some(succeeded.clone()));
                assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);
                assert_eq!(port.poll_durable_report(), Some(succeeded.clone()));
                // Direct poll_report drains any unacknowledged report cleanly.
                assert_eq!(port.poll_report(), Some(succeeded));
                assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Unknown);
                assert_eq!(port.poll_durable_report(), None);
                assert_eq!(port.runner().recorded().len(), 1);
            }

            #[test]
            fn enforces_propagated_deadline_budget_and_runner_timeout_clamp() {
                use symbiote_runtime::{EpochMillis, JobDeadlineTarget};

                struct BudgetRecordingRunner {
                    cap: Option<CliTimeoutSecs>,
                    clock: Arc<ManualClock>,
                    advance_on_run_ms: u64,
                    observed_budgets: Vec<(CliTimeoutSecs, u64)>,
                    invocations: usize,
                }

                impl ProcessRunner for BudgetRecordingRunner {
                    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
                        self.cap
                    }

                    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                        self.invocations += 1;
                        let _ = self.clock.advance_millis(self.advance_on_run_ms);
                        Ok(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"late\"]}"}"#,
                            String::new(),
                        ))
                    }

                    fn run_with_budget(
                        &mut self,
                        spec: &CommandSpec,
                        timeout: CliTimeoutSecs,
                        budget_ms: u64,
                    ) -> Result<ProcessOutput, ProcessError> {
                        self.observed_budgets.push((timeout, budget_ms));
                        self.run(spec)
                    }
                }

                let origin = EpochMillis::from_millis(1_700_000_000_000);
                let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
                let mut config = CliProviderConfig::agy();
                config.timeout_secs = CliTimeoutSecs::const_new::<10>();
                let cap = CliTimeoutSecs::const_new::<1>();
                let runner = BudgetRecordingRunner {
                    cap: Some(cap),
                    clock: Arc::clone(&clock),
                    advance_on_run_ms: 300,
                    observed_budgets: Vec::new(),
                    invocations: 0,
                };
                let mut port =
                    CliWorkerPort::with_clock(config, runner, Arc::clone(&clock), Vec::new());
                let target = JobDeadlineTarget {
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1>(),
                };
                // Durable deadline clamps 10 s config against 1 s runner cap -> origin + 1_000 ms.
                let durable_deadline = port.next_job_deadline(target);
                assert_eq!(durable_deadline, Some(origin.saturating_add_millis(1_000)));
                assert_eq!(port.current_epoch_millis(), Some(origin));

                // 800 ms elapse before execution starts -> runner gets 200 ms remaining budget;
                // returning after +300 ms (1_100 ms total) crosses deadline -> TimedOut.
                let j1 = JobId::const_new::<1>();
                let mut job1 = make_job(j1, CapabilityId::const_new::<1>(), vec!["seed"]);
                job1.deadline_epoch_ms = durable_deadline;
                assert_eq!(port.dispatch(job1), Ok(()));
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));
                let _ = clock.advance_millis(800);
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut })
                );
                assert_eq!(port.runner().observed_budgets, vec![(cap, 200)]);
                assert_eq!(port.runner().invocations, 1);

                // Already-expired deadline at execution time fails TimedOut without running.
                let j2 = JobId::const_new::<2>();
                let mut job2 = make_job(j2, CapabilityId::const_new::<1>(), vec!["expired"]);
                job2.deadline_epoch_ms = Some(origin.saturating_add_millis(1_000));
                assert_eq!(port.dispatch(job2), Ok(()));
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j2 }));
                assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed { job: j2, reason: FailureKind::TimedOut })
                );
                assert_eq!(port.runner().invocations, 1);
            }
        }
    }

    mod concurrent_cli_worker_port {
        use super::*;

        #[derive(Clone)]
        struct BarrierCliRunner {
            barrier: Arc<Barrier>,
            gate_rx: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
        }

        impl ProcessRunner for BarrierCliRunner {
            fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                let _ = self.barrier.wait();
                if let Ok(guard) = self.gate_rx.lock()
                    && let Some(rx) = guard.as_ref()
                {
                    let _ = rx.recv();
                }
                let tag = if spec.stdin.contains("CapabilityId: 1") { "job-1" } else { "job-2" };
                Ok(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    format!(
                        "{{\"type\":\"item.completed\",\"item\":{{\"type\":\"agent_message\",\"text\":\"{{\\\"outcome\\\":1,\\\"context_delta\\\":[\\\"{tag}\\\"]}}\"}}}}"
                    ),
                    String::new(),
                ))
            }
        }

        #[derive(Debug)]
        struct ScriptedHandle {
            ready: Option<Result<ProcessOutput, ProcessError>>,
            killed: Arc<std::sync::atomic::AtomicBool>,
            kill_results: VecDeque<Result<(), ProcessError>>,
        }

        impl ScriptedHandle {
            fn new(
                ready: Option<Result<ProcessOutput, ProcessError>>,
                killed: Arc<std::sync::atomic::AtomicBool>,
            ) -> Self {
                Self { ready, killed, kill_results: VecDeque::new() }
            }
        }

        impl SpawnedProcess for ScriptedHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                match self.ready.take() {
                    Some(res) => res.map(Some),
                    None => Ok(None),
                }
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                if let Some(res) = self.kill_results.pop_front() {
                    if res.is_ok() {
                        self.killed.store(true, std::sync::atomic::Ordering::Release);
                    }
                    return res;
                }
                self.killed.store(true, std::sync::atomic::Ordering::Release);
                Ok(())
            }
        }

        #[derive(Debug, Default)]
        struct ScriptedSpawner {
            next: VecDeque<Result<ScriptedHandle, ProcessError>>,
        }

        impl ProcessSpawner for ScriptedSpawner {
            type Handle = ScriptedHandle;

            fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                self.next.pop_front().unwrap_or(Err(ProcessError::NoScriptedResponse))
            }
        }

        fn poll_next_report<W: WorkerPort<String>>(
            port: &mut W,
            timeout: Duration,
        ) -> Option<WorkerReport<String>> {
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(report) = port.poll_report() {
                    return Some(report);
                }
                if Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }

        #[test]
        fn exposes_accessors_and_rejects_duplicate_in_flight_job_id() {
            let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut spawner = ScriptedSpawner::default();
            spawner.next.push_back(Ok(ScriptedHandle::new(None, Arc::clone(&killed))));

            let mut port =
                ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new());
            assert_eq!(port.config().provider, CliProviderKind::Agy);
            assert_eq!(port.catalog_ids(), &[]);
            assert_eq!(port.task_router().len(), 0);
            assert_eq!(port.task_router_mut().len(), 0);
            assert_eq!(port.in_flight_count(), 0);
            let _ = port.spawner();
            let _ = port.spawner_mut();

            if let Ok(pid) = PatternId::try_new("core/async".to_owned()) {
                port.set_catalog_ids(vec![pid.clone()]);
                assert_eq!(port.catalog_ids(), &[pid]);
            }

            let job = make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
            assert_eq!(port.dispatch(job.clone()), Ok(()));
            assert_eq!(port.in_flight_count(), 1);
            assert!(matches!(port.dispatch(job), Err(WorkerError::DispatchRejected(_))));

            // Cancel unknown job is a no-op.
            port.send_cancel(JobId::const_new::<99>());
            assert!(!killed.load(std::sync::atomic::Ordering::Acquire));

            // Cancel active job calls kill() and duplicate cancel is a no-op.
            port.send_cancel(JobId::const_new::<1>());
            port.send_cancel(JobId::const_new::<1>());
            assert!(killed.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(port.in_flight_count(), 0);

            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<1>() })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::CancelAcknowledged { job: JobId::const_new::<1>() })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed {
                    job: JobId::const_new::<1>(),
                    reason: FailureKind::Cancelled,
                })
            );
            assert_eq!(port.poll_report(), None);
            assert_eq!(
                port.failure_diagnostic(JobId::const_new::<1>()).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::Cancelled)
            );
        }

        #[test]
        fn completes_jobs_out_of_order_and_cancels_remaining_in_flight_job() {
            let mut spawner = ScriptedSpawner::default();
            let killed_1 = Arc::new(std::sync::atomic::AtomicBool::new(false));
            spawner.next.push_back(Ok(ScriptedHandle::new(None, Arc::clone(&killed_1))));
            spawner.next.push_back(Ok(ScriptedHandle::new(
                Some(Ok(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"second-first\"]}"}"#,
                    String::new(),
                ))),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )));

            let mut port =
                ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new());

            assert_eq!(
                port.dispatch(make_job(
                    JobId::const_new::<1>(),
                    CapabilityId::const_new::<1>(),
                    vec![]
                )),
                Ok(())
            );
            assert_eq!(
                port.dispatch(make_job(
                    JobId::const_new::<2>(),
                    CapabilityId::const_new::<1>(),
                    vec![]
                )),
                Ok(())
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<1>() })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<2>() })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Succeeded {
                    job: JobId::const_new::<2>(),
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec!["second-first".to_owned()],
                    expansion: None,
                })
            );
            assert_eq!(port.poll_report(), None);

            port.send_cancel(JobId::const_new::<1>());
            assert!(killed_1.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::CancelAcknowledged { job: JobId::const_new::<1>() })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed {
                    job: JobId::const_new::<1>(),
                    reason: FailureKind::Cancelled,
                })
            );
            assert_eq!(port.poll_report(), None);
            assert_eq!(
                port.failure_diagnostic(JobId::const_new::<1>()).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::Cancelled)
            );
        }

        #[test]
        fn handles_spawn_error_poll_error_and_synthetic_route() {
            let mut spawner = ScriptedSpawner::default();
            spawner.next.push_back(Err(ProcessError::SpawnFailed {
                program: "agy".to_owned(),
                detail: "missing".to_owned(),
            }));
            spawner.next.push_back(Ok(ScriptedHandle::new(
                Some(Err(ProcessError::IoFailed("pipe broken".to_owned()))),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )));

            let mut router = CapabilityTaskRouter::new();
            assert_eq!(
                router.insert(
                    TaskRouteKey::root(
                        TransitionId::const_new::<1>(),
                        CapabilityId::const_new::<50>(),
                    ),
                    TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<2>())),
                ),
                Ok(None)
            );

            let mut port =
                ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new())
                    .with_task_router(router);

            // Job 3 fails during spawn: emits Failed directly without a spurious Started report.
            assert_eq!(
                port.dispatch(make_job(
                    JobId::const_new::<3>(),
                    CapabilityId::const_new::<1>(),
                    vec![]
                )),
                Ok(())
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed {
                    job: JobId::const_new::<3>(),
                    reason: FailureKind::CapabilityError,
                })
            );
            for (job_id, cap_id) in [
                (JobId::const_new::<4>(), CapabilityId::const_new::<1>()),
                (JobId::const_new::<5>(), CapabilityId::const_new::<50>()),
            ] {
                assert_eq!(port.dispatch(make_job(job_id, cap_id, vec![])), Ok(()));
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
            }
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed {
                    job: JobId::const_new::<4>(),
                    reason: FailureKind::CapabilityError,
                })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Succeeded {
                    job: JobId::const_new::<5>(),
                    outcome: GuardTag::const_new::<2>(),
                    context_delta: Vec::new(),
                    expansion: None,
                })
            );
            assert_eq!(port.poll_report(), None);
            assert_eq!(
                port.failure_diagnostic(JobId::const_new::<3>()).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::SpawnFailed)
            );
            assert_eq!(
                port.failure_diagnostic(JobId::const_new::<4>()).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::PollFailed)
            );
            assert_eq!(port.failure_diagnostic(JobId::const_new::<5>()), None);
        }

        #[test]
        fn classifies_process_errors_identically_across_sync_threaded_and_spawner_ports() {
            let errors = [
                (
                    JobId::const_new::<1>(),
                    ProcessError::SpawnFailed {
                        program: "codex".to_owned(),
                        detail: "missing sk-spawn-secret".to_owned(),
                    },
                    CliFailureClass::SpawnFailed,
                ),
                (
                    JobId::const_new::<2>(),
                    ProcessError::IoFailed("broken pipe Bearer sk-io-secret".to_owned()),
                    CliFailureClass::PollFailed,
                ),
                (
                    JobId::const_new::<3>(),
                    ProcessError::NoScriptedResponse,
                    CliFailureClass::PollFailed,
                ),
            ];

            let mut sync_runner = FakeProcessRunner::new();
            let mut threaded_runner = FakeProcessRunner::new();
            let mut direct_spawner = ScriptedSpawner::default();
            for (_, err, _) in &errors {
                sync_runner.push_error(err.clone());
                threaded_runner.push_error(err.clone());
                direct_spawner.next.push_back(Err(err.clone()));
            }

            let mut sync_port =
                CliWorkerPort::new(CliProviderConfig::codex(), sync_runner, Vec::new());
            let mut threaded_port = ConcurrentCliWorkerPort::from_runner(
                CliProviderConfig::codex(),
                threaded_runner,
                Vec::new(),
            );
            let mut spawner_port = ConcurrentCliWorkerPort::new(
                CliProviderConfig::codex(),
                direct_spawner,
                Vec::new(),
            );

            for (job_id, _, expected_class) in &errors {
                let job = make_job(*job_id, CapabilityId::const_new::<1>(), vec![]);

                assert_eq!(sync_port.dispatch(job.clone()), Ok(()));
                assert_eq!(sync_port.poll_report(), Some(WorkerReport::Started { job: *job_id }));
                assert_eq!(
                    sync_port.poll_report(),
                    Some(WorkerReport::Failed {
                        job: *job_id,
                        reason: FailureKind::CapabilityError,
                    })
                );

                assert_eq!(threaded_port.dispatch(job.clone()), Ok(()));
                assert_eq!(
                    threaded_port.poll_report(),
                    Some(WorkerReport::Started { job: *job_id })
                );
                assert_eq!(
                    poll_next_report(&mut threaded_port, Duration::from_secs(5)),
                    Some(WorkerReport::Failed {
                        job: *job_id,
                        reason: FailureKind::CapabilityError,
                    })
                );

                assert_eq!(spawner_port.dispatch(job), Ok(()));
                assert_eq!(
                    spawner_port.poll_report(),
                    Some(WorkerReport::Failed {
                        job: *job_id,
                        reason: FailureKind::CapabilityError,
                    })
                );

                let sync_diag = sync_port.failure_diagnostic(*job_id);
                let threaded_diag = threaded_port.failure_diagnostic(*job_id);
                let spawner_diag = spawner_port.failure_diagnostic(*job_id);
                assert_eq!(sync_diag.map(CliFailureDiagnostic::class), Some(*expected_class));
                assert_eq!(sync_diag.and_then(CliFailureDiagnostic::detail), None);
                assert_eq!(
                    sync_diag.map(CliFailureDiagnostic::summary),
                    Some(expected_class.default_summary())
                );
                assert!(sync_diag.is_some_and(|d| {
                    !d.summary().contains("sk-spawn-secret")
                        && !d.summary().contains("sk-io-secret")
                }));
                assert_eq!(sync_diag, threaded_diag);
                assert_eq!(sync_diag, spawner_diag);
            }
        }

        #[test]
        fn executes_two_barrier_synchronized_jobs_concurrently_without_blocking_poll() {
            let barrier = Arc::new(Barrier::new(2));
            let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
            let runner = BarrierCliRunner { barrier, gate_rx: Arc::new(Mutex::new(Some(gate_rx))) };

            let mut port = ConcurrentCliWorkerPort::from_runner(
                CliProviderConfig::codex(),
                runner,
                Vec::new(),
            );

            assert_eq!(
                port.dispatch(make_job(
                    JobId::const_new::<1>(),
                    CapabilityId::const_new::<1>(),
                    vec![]
                )),
                Ok(())
            );
            assert_eq!(
                port.dispatch(make_job(
                    JobId::const_new::<2>(),
                    CapabilityId::const_new::<2>(),
                    vec![]
                )),
                Ok(())
            );

            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<1>() })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<2>() })
            );
            assert_eq!(port.in_flight_count(), 2);
            // Non-blocking poll returns None while both jobs remain gated.
            assert_eq!(port.poll_report(), None);

            // Release gate: both threads already met at the 2-party barrier.
            drop(gate_tx);

            let first = poll_next_report(&mut port, Duration::from_secs(5));
            let second = poll_next_report(&mut port, Duration::from_secs(5));
            let mut finished_jobs = Vec::new();
            for report in [first, second] {
                if let Some(WorkerReport::Succeeded { job, outcome, .. }) = report {
                    assert_eq!(outcome, GuardTag::const_new::<1>());
                    finished_jobs.push(job);
                }
            }
            finished_jobs.sort();
            assert_eq!(finished_jobs, vec![JobId::const_new::<1>(), JobId::const_new::<2>()]);
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(port.poll_report(), None);
        }

        #[test]
        fn failed_kill_keeps_job_in_flight_and_retries_during_poll_report() {
            let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut spawner = ScriptedSpawner::default();
            spawner.next.push_back(Ok(ScriptedHandle {
                ready: None,
                killed: Arc::clone(&killed),
                kill_results: VecDeque::from([
                    Err(ProcessError::IoFailed("permission denied".to_owned())),
                    Err(ProcessError::IoFailed("still busy".to_owned())),
                    Ok(()),
                ]),
            }));

            let mut port =
                ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new());
            let job_id = JobId::const_new::<7>();
            assert_eq!(
                port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

            // First cancel fails kill(): job remains in flight and no cancellation is emitted.
            port.send_cancel(job_id);
            assert!(!killed.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(port.in_flight_count(), 1);

            // First poll retries kill(), still fails transiently, and keeps job in flight.
            assert_eq!(port.poll_report(), None);
            assert!(!killed.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(port.in_flight_count(), 1);

            // Next poll retries kill() without another send_cancel(), succeeds, and emits cancellation.
            assert_eq!(port.poll_report(), Some(WorkerReport::CancelAcknowledged { job: job_id }));
            assert!(killed.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled })
            );
            assert_eq!(port.poll_report(), None);
            assert_eq!(
                port.failure_diagnostic(job_id).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::Cancelled)
            );
        }

        #[test]
        fn failed_kill_emits_natural_outcome_when_child_exits_before_retry_succeeds() {
            let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut spawner = ScriptedSpawner::default();
            spawner.next.push_back(Ok(ScriptedHandle {
                ready: Some(Ok(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"natural\"]}"}"#,
                    String::new(),
                ))),
                killed: Arc::clone(&killed),
                kill_results: VecDeque::from([
                    Err(ProcessError::IoFailed("EPERM".to_owned())),
                    Err(ProcessError::IoFailed("EPERM".to_owned())),
                ]),
            }));

            let mut port =
                ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new());
            let job_id = JobId::const_new::<8>();
            assert_eq!(
                port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

            port.send_cancel(job_id);
            assert_eq!(port.in_flight_count(), 1);

            // Retry kill() still fails, so poll_report() observes natural completion.
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Succeeded {
                    job: job_id,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec!["natural".to_owned()],
                    expansion: None,
                })
            );
            assert!(!killed.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.failure_diagnostic(job_id), None);
        }

        #[test]
        fn failed_kill_plus_poll_io_error_retains_handle_until_termination_confirmed() {
            let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut spawner = ScriptedSpawner::default();
            spawner.next.push_back(Ok(ScriptedHandle {
                ready: Some(Err(ProcessError::IoFailed("wait unavailable".to_owned()))),
                killed: Arc::clone(&killed),
                kill_results: VecDeque::from([
                    Err(ProcessError::IoFailed("stop refused".to_owned())),
                    Err(ProcessError::IoFailed("stop refused again".to_owned())),
                    Ok(()),
                ]),
            }));

            let mut port =
                ConcurrentCliWorkerPort::new(CliProviderConfig::codex(), spawner, Vec::new());
            let job_id = JobId::const_new::<9>();
            assert_eq!(
                port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

            // First cancel fails kill(): handle enters Stopping(Cancelled).
            port.send_cancel(job_id);
            assert_eq!(port.in_flight_count(), 1);
            assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);

            // First poll fails kill() AND try_wait() returns IoFailed: MUST NOT emit terminal Failed!
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.in_flight_count(), 1);
            assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
            assert_eq!(port.failure_diagnostic(job_id), None);

            // Second poll retries kill(), succeeds, and only then emits CancelAcknowledged + Failed.
            assert_eq!(port.poll_report(), Some(WorkerReport::CancelAcknowledged { job: job_id }));
            assert!(killed.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled })
            );
            assert_eq!(port.poll_report(), None);
            assert_eq!(
                port.failure_diagnostic(job_id).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::Cancelled)
            );
        }

        #[test]
        fn running_poll_io_error_with_failed_kill_retains_handle_until_stop_succeeds() {
            let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut spawner = ScriptedSpawner::default();
            spawner.next.push_back(Ok(ScriptedHandle {
                ready: Some(Err(ProcessError::IoFailed("transient wait error".to_owned()))),
                killed: Arc::clone(&killed),
                kill_results: VecDeque::from([
                    Err(ProcessError::IoFailed("EPERM".to_owned())),
                    Err(ProcessError::IoFailed("EPERM".to_owned())),
                    Ok(()),
                ]),
            }));

            let mut port =
                ConcurrentCliWorkerPort::new(CliProviderConfig::codex(), spawner, Vec::new());
            let job_id = JobId::const_new::<10>();
            assert_eq!(
                port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

            // Running try_wait() errors AND cleanup kill() fails: transitions to Stopping(PollFailure).
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.in_flight_count(), 1);
            assert_eq!(port.failure_diagnostic(job_id), None);

            // Next poll still fails kill(): stays in flight.
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.in_flight_count(), 1);

            // Third poll succeeds kill(): now confirms termination and emits Failed(PollFailed).
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: job_id, reason: FailureKind::CapabilityError })
            );
            assert!(killed.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(
                port.failure_diagnostic(job_id).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::PollFailed)
            );
        }

        #[test]
        fn stopping_poll_failure_preserves_failure_even_when_late_output_arrives() {
            struct PollErrorThenLateSuccessHandle {
                polls: VecDeque<Result<Option<ProcessOutput>, ProcessError>>,
            }

            impl SpawnedProcess for PollErrorThenLateSuccessHandle {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    self.polls.pop_front().unwrap_or(Ok(None))
                }

                fn kill(&mut self) -> Result<(), ProcessError> {
                    Err(ProcessError::IoFailed("EPERM".to_owned()))
                }
            }

            struct SingleHandleSpawner(Option<PollErrorThenLateSuccessHandle>);

            impl ProcessSpawner for SingleHandleSpawner {
                type Handle = PollErrorThenLateSuccessHandle;

                fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                    self.0.take().ok_or(ProcessError::NoScriptedResponse)
                }
            }

            let handle = PollErrorThenLateSuccessHandle {
                polls: VecDeque::from([
                    Err(ProcessError::IoFailed("stream exceeded byte limit".to_owned())),
                    Ok(Some(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"late\"]}"}"#,
                        String::new(),
                    ))),
                ]),
            };
            let mut port = ConcurrentCliWorkerPort::new(
                CliProviderConfig::agy(),
                SingleHandleSpawner(Some(handle)),
                Vec::new(),
            );
            let job_id = JobId::const_new::<19>();
            assert_eq!(
                port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

            // First poll hits IoFailed and kill() fails -> Stopping(PollFailure).
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.in_flight_count(), 1);

            // Second poll: kill() still fails, late Ok(Some(output)) arrives,
            // MUST preserve PollFailure rather than returning Succeeded.
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: job_id, reason: FailureKind::CapabilityError })
            );
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(
                port.failure_diagnostic(job_id).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::PollFailed)
            );
        }

        #[test]
        fn send_cancel_does_not_overwrite_stopping_poll_failure_state() {
            struct ScriptedPollFailureHandle {
                polls: VecDeque<Result<Option<ProcessOutput>, ProcessError>>,
                kills: VecDeque<Result<(), ProcessError>>,
            }

            impl SpawnedProcess for ScriptedPollFailureHandle {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    self.polls.pop_front().unwrap_or(Ok(None))
                }

                fn kill(&mut self) -> Result<(), ProcessError> {
                    self.kills.pop_front().unwrap_or(Ok(()))
                }
            }

            struct OneShotSpawner(Option<ScriptedPollFailureHandle>);

            impl ProcessSpawner for OneShotSpawner {
                type Handle = ScriptedPollFailureHandle;

                fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                    self.0.take().ok_or(ProcessError::NoScriptedResponse)
                }
            }

            // Case 1: send_cancel arrives after Stopping(PollFailure), kill keeps failing,
            // late Ok(Some(output)) arrives -> MUST still emit PollFailure, never Succeeded.
            let handle_late = ScriptedPollFailureHandle {
                polls: VecDeque::from([
                    Err(ProcessError::IoFailed("stream exceeded byte limit".to_owned())),
                    Ok(Some(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"late\"]}"}"#,
                        String::new(),
                    ))),
                ]),
                kills: VecDeque::from([
                    Err(ProcessError::IoFailed("EPERM".to_owned())),
                    Err(ProcessError::IoFailed("EPERM".to_owned())),
                ]),
            };
            let mut port_late = ConcurrentCliWorkerPort::new(
                CliProviderConfig::agy(),
                OneShotSpawner(Some(handle_late)),
                Vec::new(),
            );
            let job_late = JobId::const_new::<21>();
            assert_eq!(
                port_late.dispatch(make_job(job_late, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port_late.poll_report(), Some(WorkerReport::Started { job: job_late }));
            assert_eq!(port_late.poll_report(), None);
            port_late.send_cancel(job_late);
            assert_eq!(
                port_late.poll_report(),
                Some(WorkerReport::Failed { job: job_late, reason: FailureKind::CapabilityError })
            );
            assert_eq!(port_late.poll_report(), None);
            assert_eq!(
                port_late.failure_diagnostic(job_late).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::PollFailed)
            );

            // Case 2: send_cancel arrives after Stopping(PollFailure), next poll's kill succeeds
            // -> MUST emit PollFailure, never CancelAcknowledged or Cancelled.
            let handle_kill = ScriptedPollFailureHandle {
                polls: VecDeque::from([Err(ProcessError::IoFailed("pipe error".to_owned()))]),
                kills: VecDeque::from([Err(ProcessError::IoFailed("EPERM".to_owned())), Ok(())]),
            };
            let mut port_kill = ConcurrentCliWorkerPort::new(
                CliProviderConfig::agy(),
                OneShotSpawner(Some(handle_kill)),
                Vec::new(),
            );
            let job_kill = JobId::const_new::<22>();
            assert_eq!(
                port_kill.dispatch(make_job(job_kill, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port_kill.poll_report(), Some(WorkerReport::Started { job: job_kill }));
            assert_eq!(port_kill.poll_report(), None);
            port_kill.send_cancel(job_kill);
            assert_eq!(
                port_kill.poll_report(),
                Some(WorkerReport::Failed { job: job_kill, reason: FailureKind::CapabilityError })
            );
            assert_eq!(port_kill.poll_report(), None);
            assert_eq!(
                port_kill.failure_diagnostic(job_kill).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::PollFailed)
            );
        }

        #[test]
        fn codex_sync_worker_writes_and_cleans_exclusive_output_schema() {
            struct SchemaInspectingRunner {
                observed_path: Arc<Mutex<Option<std::path::PathBuf>>>,
                observed_schema: Arc<Mutex<Option<serde_json::Value>>>,
            }

            impl ProcessRunner for SchemaInspectingRunner {
                fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    let schema_path = spec
                        .args
                        .windows(2)
                        .find_map(|pair| (pair[0] == "--output-schema").then(|| pair[1].clone()));
                    if let Some(raw_path) = schema_path {
                        let path = std::path::PathBuf::from(raw_path);
                        if let Ok(text) = std::fs::read_to_string(&path)
                            && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text)
                            && let Ok(mut guard) = self.observed_schema.lock()
                        {
                            *guard = Some(parsed);
                        }
                        if let Ok(mut guard) = self.observed_path.lock() {
                            *guard = Some(path);
                        }
                    }
                    Ok(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        r#"{"outcome":1,"context_delta":["schema-ok"],"expansion":null}"#,
                        String::new(),
                    ))
                }
            }

            let expected_schema = crate::envelope::provider_response_openai_strict_schema();
            let sync_path = Arc::new(Mutex::new(None));
            let sync_schema = Arc::new(Mutex::new(None));
            let mut sync_port = CliWorkerPort::new(
                CliProviderConfig::codex(),
                SchemaInspectingRunner {
                    observed_path: Arc::clone(&sync_path),
                    observed_schema: Arc::clone(&sync_schema),
                },
                Vec::new(),
            );
            let job1 = make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
            assert_eq!(sync_port.dispatch(job1), Ok(()));
            assert_eq!(
                sync_port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<1>() })
            );
            assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Succeeded { .. })));
            assert_eq!(sync_schema.lock().ok().and_then(|g| g.clone()), Some(expected_schema));
            let captured_sync_path = sync_path.lock().ok().and_then(|g| g.clone());
            assert!(captured_sync_path.is_some());
            if let Some(path) = captured_sync_path {
                assert!(!path.exists(), "sync temp schema file must be cleaned up");
                assert!(
                    path.parent().is_some_and(|dir| !dir.exists()),
                    "sync temp schema directory must be cleaned up"
                );
            }
        }

        #[test]
        fn codex_concurrent_worker_retains_output_schema_until_exit_and_never_clobbers() {
            struct HoldingSchemaSpawner {
                observed_path: Arc<Mutex<Option<std::path::PathBuf>>>,
                ready: Arc<std::sync::atomic::AtomicBool>,
            }
            struct HoldingHandle {
                ready: Arc<std::sync::atomic::AtomicBool>,
            }
            impl SpawnedProcess for HoldingHandle {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    if self.ready.load(std::sync::atomic::Ordering::Acquire) {
                        Ok(Some(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            r#"{"outcome":1,"context_delta":["conc-schema"],"expansion":null}"#,
                            String::new(),
                        )))
                    } else {
                        Ok(None)
                    }
                }
                fn kill(&mut self) -> Result<(), ProcessError> {
                    Ok(())
                }
            }
            impl ProcessSpawner for HoldingSchemaSpawner {
                type Handle = HoldingHandle;
                fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                    if let Some(raw) = spec
                        .args
                        .windows(2)
                        .find_map(|pair| (pair[0] == "--output-schema").then(|| pair[1].clone()))
                        && let Ok(mut guard) = self.observed_path.lock()
                    {
                        *guard = Some(std::path::PathBuf::from(raw));
                    }
                    Ok(HoldingHandle { ready: Arc::clone(&self.ready) })
                }
            }

            let expected_schema = crate::envelope::provider_response_openai_strict_schema();
            let conc_path = Arc::new(Mutex::new(None));
            let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut conc_port = ConcurrentCliWorkerPort::new(
                CliProviderConfig::codex(),
                HoldingSchemaSpawner {
                    observed_path: Arc::clone(&conc_path),
                    ready: Arc::clone(&ready),
                },
                Vec::new(),
            );
            let job2 = make_job(JobId::const_new::<2>(), CapabilityId::const_new::<1>(), vec![]);
            assert_eq!(conc_port.dispatch(job2), Ok(()));
            assert_eq!(
                conc_port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<2>() })
            );
            assert_eq!(conc_port.poll_report(), None);

            let captured_conc_path = conc_path.lock().ok().and_then(|g| g.clone());
            assert!(captured_conc_path.is_some());
            if let Some(path) = captured_conc_path {
                assert!(path.is_file());
                let parsed = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
                assert_eq!(parsed, Some(expected_schema));

                ready.store(true, std::sync::atomic::Ordering::Release);
                assert!(matches!(conc_port.poll_report(), Some(WorkerReport::Succeeded { .. })));
                assert!(!path.exists(), "concurrent temp schema file must be cleaned up");
                assert!(
                    path.parent().is_some_and(|dir| !dir.exists()),
                    "concurrent temp schema directory must be cleaned up"
                );
            }

            // Exclusive creation never overwrites or deletes a pre-existing file.
            let collision_base = super::super::CodexSchemaTempFile::create();
            assert!(collision_base.is_ok());
            if let Ok(guard) = collision_base {
                let existing_file = guard.file.clone();
                let original = std::fs::read_to_string(&existing_file).ok();
                let collision = super::super::CodexSchemaTempFile::write_exclusive(
                    guard.dir.clone(),
                    existing_file.clone(),
                    "{\"clobber\":true}",
                );
                assert!(collision.is_err());
                assert!(existing_file.is_file(), "pre-existing file must not be deleted");
                assert_eq!(std::fs::read_to_string(&existing_file).ok(), original);
            }
        }

        #[test]
        fn codex_schema_temp_file_canonicalizes_relative_base_and_guards_cleanup() {
            use std::path::{Component, Path, PathBuf};

            // Build a genuinely relative path pointing at std::env::temp_dir() so
            // no temporary directory is created inside the repository worktree.
            let checked = std::env::current_dir()
                .ok()
                .zip(std::fs::canonicalize(std::env::temp_dir()).ok())
                .map(|(cwd, abs_tmp)| {
                    let mut rel_base = PathBuf::new();
                    for comp in cwd.components() {
                        if matches!(comp, Component::Normal(_)) {
                            rel_base.push("..");
                        }
                    }
                    for comp in abs_tmp.components() {
                        if let Component::Normal(seg) = comp {
                            rel_base.push(seg);
                        }
                    }
                    assert!(!rel_base.is_absolute());

                    let created = super::super::CodexSchemaTempFile::create_in(
                        &rel_base,
                        r#"{"type":"object"}"#,
                    );
                    assert!(created.is_ok());
                    if let Ok(guard) = created {
                        let arg_path = Path::new(guard.arg().as_str());
                        assert!(arg_path.is_absolute(), "schema arg path must be absolute");
                        assert!(arg_path.is_file());
                        let owned_dir = guard.dir.clone();
                        let owned_file = guard.file.clone();
                        drop(guard);
                        assert!(!owned_file.exists());
                        assert!(!owned_dir.exists());
                    }

                    // If write_exclusive fails AFTER exclusive file creation (e.g. newline
                    // rejected by CliArg), it cleans up the newly created file.
                    let scratch = super::super::CodexSchemaTempFile::create();
                    assert!(scratch.is_ok());
                    if let Ok(holder) = scratch {
                        let bad_name = holder.dir.join("bad\nschema.json");
                        let err = super::super::CodexSchemaTempFile::write_exclusive(
                            holder.dir.clone(),
                            bad_name.clone(),
                            "{}",
                        );
                        assert!(err.is_err());
                        assert!(!bad_name.exists(), "exclusively created file must be cleaned up");
                        assert!(holder.file.is_file(), "sibling file must remain untouched");
                    }
                });
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn codex_schema_temp_file_sweeps_stale_dead_pid_dirs_and_preserves_live_or_unrelated_dirs()
        {
            use std::process::Command;

            // Obtain a guaranteed-dead PID by spawning and reaping a trivial child.
            let dead_pid = Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().ok().and_then(
                |mut child| {
                    let pid = child.id();
                    child.wait().ok().map(|_| pid)
                },
            );
            assert!(dead_pid.is_some());
            if let Some(dead_pid) = dead_pid {
                let sandbox = std::env::temp_dir().join(format!(
                    "symbiote-schema-sweep-test-{}-{}",
                    std::process::id(),
                    super::super::NEXT_CODEX_SCHEMA_ID
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                ));
                assert!(std::fs::create_dir(&sandbox).is_ok());

                let stale_new = sandbox.join(format!("symbiote-codex-schema-{dead_pid}-1"));
                let stale_legacy = sandbox.join(format!("symbiote-codex-schema-{dead_pid}-2-999"));
                let stale_extra = sandbox.join(format!("symbiote-codex-schema-{dead_pid}-3"));
                let live_dir =
                    sandbox.join(format!("symbiote-codex-schema-{}-999999", std::process::id()));
                let unrelated_dir = sandbox.join("other-dir");

                for dir in [&stale_new, &stale_legacy, &stale_extra, &live_dir, &unrelated_dir] {
                    assert!(std::fs::create_dir(dir).is_ok());
                }
                assert!(
                    std::fs::write(stale_new.join("provider-response.schema.json"), "{}").is_ok()
                );
                assert!(
                    std::fs::write(stale_legacy.join("provider-response.schema.json"), "{}")
                        .is_ok()
                );
                assert!(
                    std::fs::write(stale_extra.join("provider-response.schema.json"), "{}").is_ok()
                );
                assert!(std::fs::write(stale_extra.join("keep-me.txt"), "keep").is_ok());
                assert!(
                    std::fs::write(live_dir.join("provider-response.schema.json"), "{}").is_ok()
                );

                let created =
                    super::super::CodexSchemaTempFile::create_in(&sandbox, r#"{"type":"object"}"#);
                assert!(created.is_ok());
                assert!(!stale_new.exists(), "dead-PID schema dir must be swept");
                assert!(!stale_legacy.exists(), "legacy dead-PID schema dir must be swept");
                assert!(
                    stale_extra.join("keep-me.txt").is_file(),
                    "unexpected file inside stale dir must never be deleted"
                );
                assert!(
                    live_dir.join("provider-response.schema.json").is_file(),
                    "live current-PID schema dir must never be swept"
                );
                assert!(unrelated_dir.is_dir(), "unrelated dir must never be swept");

                drop(created);
                drop(std::fs::remove_dir_all(&sandbox));
            }
        }

        #[test]
        fn codex_schema_temp_file_survives_pid_reuse_with_70_stale_dirs() {
            let pid = std::process::id();
            let nonce = 0xdead_beef_cafe_babe_u64;
            let sandbox = std::env::temp_dir().join(format!(
                "symbiote-schema-pid-reuse-test-{pid}-{}",
                super::super::NEXT_CODEX_SCHEMA_ID
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            assert!(std::fs::create_dir(&sandbox).is_ok());

            // Pre-populate 70 stale legacy directories AND pre-collide the next
            // sequence values for `nonce` under the exact same PID.
            let next_seq =
                super::super::NEXT_CODEX_SCHEMA_ID.load(std::sync::atomic::Ordering::Relaxed);
            for offset in 0..70u64 {
                assert!(
                    std::fs::create_dir(
                        sandbox.join(format!("symbiote-codex-schema-{pid}-{}", offset + 1))
                    )
                    .is_ok()
                );
                assert!(
                    std::fs::create_dir(sandbox.join(format!(
                        "symbiote-codex-schema-{pid}-{nonce:016x}-{}",
                        next_seq + offset
                    )))
                    .is_ok()
                );
            }

            // Parser accepts new hex-nonce format as well as legacy formats.
            assert_eq!(
                super::super::parse_codex_schema_dir_pid(&format!(
                    "symbiote-codex-schema-{pid}-{nonce:016x}-1"
                )),
                Some(pid)
            );
            assert_eq!(
                super::super::parse_codex_schema_dir_pid(&format!("symbiote-codex-schema-{pid}-1")),
                Some(pid)
            );
            assert_eq!(
                super::super::parse_codex_schema_dir_pid("symbiote-codex-schema-42-nothex-1"),
                None
            );

            let created = super::super::CodexSchemaTempFile::create_in_with_nonce(
                &sandbox,
                r#"{"type":"object"}"#,
                pid,
                nonce,
            );
            assert!(created.is_ok(), "PID reuse with 70 stale dirs must never exhaust startup");
            drop(created);
            drop(std::fs::remove_dir_all(&sandbox));
        }

        #[cfg(unix)]
        #[test]
        fn codex_schema_sweep_bounds_total_entries_and_rotates_past_256_live_dirs() {
            use std::process::Command;

            let dead_pid = Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().ok().and_then(
                |mut child| {
                    let pid = child.id();
                    child.wait().ok().map(|_| pid)
                },
            );
            assert!(dead_pid.is_some());
            if let Some(dead_pid) = dead_pid {
                let current_pid = std::process::id();
                let sandbox = std::env::temp_dir().join(format!(
                    "symbiote-schema-bounded-sweep-{current_pid}-{}",
                    super::super::NEXT_CODEX_SCHEMA_ID
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                ));
                assert!(std::fs::create_dir(&sandbox).is_ok());

                // Populate 270 live current-PID dirs + 130 unrelated files + 6 stale dead-PID dirs.
                for idx in 0..270u64 {
                    assert!(
                        std::fs::create_dir(
                            sandbox.join(format!("symbiote-codex-schema-{current_pid}-{idx}"))
                        )
                        .is_ok()
                    );
                }
                for idx in 0..130u64 {
                    assert!(
                        std::fs::write(sandbox.join(format!("unrelated-{idx}.tmp")), "x").is_ok()
                    );
                }
                let mut stale_dirs = Vec::new();
                for idx in 0..6u64 {
                    let stale = sandbox.join(format!("symbiote-codex-schema-{dead_pid}-{idx}"));
                    assert!(std::fs::create_dir(&stale).is_ok());
                    assert!(
                        std::fs::write(stale.join("provider-response.schema.json"), "{}").is_ok()
                    );
                    stale_dirs.push(stale);
                }

                let cursor = super::super::SchemaSweepCursor::new();
                // First sweep scans at most MAX_STALE_SCHEMA_SWEEP_ENTRIES (256) total entries.
                let first = super::super::sweep_stale_schema_dirs_with_cursor(
                    &sandbox,
                    current_pid,
                    &cursor,
                );
                assert_eq!(first.scanned, super::super::MAX_STALE_SCHEMA_SWEEP_ENTRIES);
                assert_eq!(first.inspected, super::super::MAX_STALE_SCHEMA_SWEEP_ENTRIES);

                // Subsequent bounded sweeps advance through the remaining entries and remove
                // all 6 stale directories without starvation behind the 270 live entries.
                for _ in 0..4 {
                    let step = super::super::sweep_stale_schema_dirs_with_cursor(
                        &sandbox,
                        current_pid,
                        &cursor,
                    );
                    assert!(step.scanned <= super::super::MAX_STALE_SCHEMA_SWEEP_ENTRIES);
                    assert!(step.inspected <= super::super::MAX_STALE_SCHEMA_SWEEP_ENTRIES);
                }
                for stale in &stale_dirs {
                    assert!(
                        !stale.exists(),
                        "persistent bounded sweep must eventually remove stale dir {}",
                        stale.display()
                    );
                }

                drop(std::fs::remove_dir_all(&sandbox));
            }
        }

        #[cfg(unix)]
        #[test]
        fn codex_schema_sweep_reaches_entries_past_4096_and_counts_iterator_errors() {
            use std::collections::BTreeMap;
            use std::ffi::OsString;
            use std::io;
            use std::process::Command;

            let dead_pid = Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().ok().and_then(
                |mut child| {
                    let pid = child.id();
                    child.wait().ok().map(|_| pid)
                },
            );
            assert!(dead_pid.is_some());
            if let Some(dead_pid) = dead_pid {
                let current_pid = std::process::id();
                let sandbox = std::env::temp_dir().join(format!(
                    "symbiote-schema-sweep-over-4096-{current_pid}-{}",
                    super::super::NEXT_CODEX_SCHEMA_ID
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                ));
                assert!(std::fs::create_dir(&sandbox).is_ok());

                // Build an iterator with 4,150 unrelated entries + 4 injected read errors
                // followed by a real stale directory at index 4,154 (past the old 4,096 wrap).
                let stale = sandbox.join(format!("symbiote-codex-schema-{dead_pid}-99"));
                assert!(std::fs::create_dir(&stale).is_ok());
                assert!(std::fs::write(stale.join("provider-response.schema.json"), "{}").is_ok());

                let mut synthetic_entries: Vec<io::Result<(OsString, std::path::PathBuf)>> =
                    Vec::with_capacity(4_155);
                for idx in 0..4_150usize {
                    if idx % 1_000 == 0 && idx > 0 {
                        synthetic_entries.push(Err(io::Error::other("simulated readdir error")));
                    }
                    let name = format!("unrelated-{idx}.tmp");
                    synthetic_entries.push(Ok((OsString::from(&name), sandbox.join(&name))));
                }
                synthetic_entries.push(Ok((
                    OsString::from(format!("symbiote-codex-schema-{dead_pid}-99")),
                    stale.clone(),
                )));

                let mut iter = synthetic_entries.into_iter();
                let mut total_scanned = 0usize;
                let mut total_inspected = 0usize;
                let mut total_removed = 0usize;
                let mut hit_eof = false;
                for _ in 0..20 {
                    let mut stats = super::super::SchemaSweepStats::default();
                    let mut cache = BTreeMap::new();
                    hit_eof = super::super::sweep_stale_schema_entries(
                        &mut iter,
                        current_pid,
                        super::super::MAX_STALE_SCHEMA_SWEEP_ENTRIES,
                        &mut cache,
                        &mut stats,
                    );
                    assert!(stats.scanned <= super::super::MAX_STALE_SCHEMA_SWEEP_ENTRIES);
                    assert!(stats.inspected <= stats.scanned);
                    total_scanned += stats.scanned;
                    total_inspected += stats.inspected;
                    total_removed += stats.removed;
                    if hit_eof {
                        break;
                    }
                }
                assert!(hit_eof, "bounded traversal must reach EOF past 4,096 entries");
                assert_eq!(total_scanned, 4_155);
                assert_eq!(total_inspected, 4_151);
                assert_eq!(total_removed, 1);
                assert!(!stale.exists(), "stale schema dir past 4,096 must be removed");

                // Also verify real ReadDir cursor persistence across multiple bounded pages.
                let paged_sandbox = std::env::temp_dir().join(format!(
                    "symbiote-schema-fs-paged-{current_pid}-{}",
                    super::super::NEXT_CODEX_SCHEMA_ID
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                ));
                assert!(std::fs::create_dir(&paged_sandbox).is_ok());
                for idx in 0..600usize {
                    assert!(std::fs::write(paged_sandbox.join(format!("u-{idx:04}")), b"").is_ok());
                }
                let fs_stale = paged_sandbox.join(format!("symbiote-codex-schema-{dead_pid}-600"));
                assert!(std::fs::create_dir(&fs_stale).is_ok());
                assert!(
                    std::fs::write(fs_stale.join("provider-response.schema.json"), "{}").is_ok()
                );

                let cursor = super::super::SchemaSweepCursor::new();
                for _ in 0..5 {
                    let step = super::super::sweep_stale_schema_dirs_with_cursor(
                        &paged_sandbox,
                        current_pid,
                        &cursor,
                    );
                    assert!(step.scanned <= super::super::MAX_STALE_SCHEMA_SWEEP_ENTRIES);
                    if !fs_stale.exists() {
                        break;
                    }
                }
                assert!(
                    !fs_stale.exists(),
                    "persistent ReadDir cursor must sweep stale dir across bounded pages"
                );

                drop(std::fs::remove_dir_all(&sandbox));
                drop(std::fs::remove_dir_all(&paged_sandbox));
            }
        }

        #[test]
        fn codex_threaded_cancel_keeps_output_schema_alive_until_worker_thread_exits() {
            use std::path::PathBuf;

            #[derive(Clone)]
            struct GatedSchemaRunner {
                entered: Arc<Barrier>,
                release: Arc<Barrier>,
                captured: Arc<Mutex<Option<PathBuf>>>,
                existed_at_end: Arc<std::sync::atomic::AtomicBool>,
            }

            impl ProcessRunner for GatedSchemaRunner {
                fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    let schema_path = spec.args.windows(2).find_map(|pair| {
                        (pair[0] == "--output-schema").then(|| PathBuf::from(&pair[1]))
                    });
                    if let Ok(mut guard) = self.captured.lock() {
                        *guard = schema_path.clone();
                    }
                    let _ = self.entered.wait();
                    let _ = self.release.wait();
                    if let Some(path) = schema_path {
                        self.existed_at_end
                            .store(path.is_file(), std::sync::atomic::Ordering::Release);
                    }
                    Ok(ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new()))
                }
            }

            let entered = Arc::new(Barrier::new(2));
            let release = Arc::new(Barrier::new(2));
            let captured = Arc::new(Mutex::new(None));
            let existed_at_end = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let runner = GatedSchemaRunner {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                captured: Arc::clone(&captured),
                existed_at_end: Arc::clone(&existed_at_end),
            };

            let mut port = ConcurrentCliWorkerPort::from_runner(
                CliProviderConfig::codex(),
                runner,
                Vec::new(),
            );
            let job_id = JobId::const_new::<88>();
            assert_eq!(
                port.dispatch(make_job(job_id, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

            // Wait until the worker thread is actively inside runner.run().
            let _ = entered.wait();

            // Cancel while the background thread is still executing: capacity and
            // ownership MUST stay held and no CancelAcknowledged/Failed may be emitted
            // until the worker thread actually exits.
            port.send_cancel(job_id);
            for _ in 0..usize::from(MAX_STOPPING_KILL_ATTEMPTS) + 4 {
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.in_flight_count(), 1);
                assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                assert_eq!(
                    port.retention_state(),
                    symbiote_runtime::WorkerRetentionState::RetainingWork
                );
            }

            // Schema file MUST still exist on disk while the worker thread is running.
            let schema_path = captured.lock().ok().and_then(|g| g.clone());
            assert!(schema_path.as_ref().is_some_and(|p| p.is_file()));

            // Release the worker thread: once it exits, cancellation completes and
            // releases capacity, and the retained schema file/directory are already gone.
            let _ = release.wait();
            assert_eq!(
                poll_next_report(&mut port, Duration::from_secs(5)),
                Some(WorkerReport::CancelAcknowledged { job: job_id })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled })
            );
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Unknown);
            assert_eq!(port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);
            if let Some(path) = schema_path {
                assert!(existed_at_end.load(std::sync::atomic::Ordering::Acquire));
                assert!(!path.exists());
                assert!(path.parent().is_some_and(|dir| !dir.exists()));
            }
        }

        #[test]
        fn from_runner_with_fake_process_runner_advances_scripted_queue_and_records_calls() {
            let mut fake = FakeProcessRunner::new();
            fake.push_stdout(
                r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"A\"]}"}"#,
            );
            fake.push_stdout(
                r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"B\"]}"}"#,
            );
            let sync_fake = fake.clone();

            let mut concurrent =
                ConcurrentCliWorkerPort::from_runner(CliProviderConfig::agy(), fake, Vec::new());
            let mut sync_port = CliWorkerPort::new(CliProviderConfig::agy(), sync_fake, Vec::new());

            for (raw_id, expected_item) in [(1u64, "A"), (2u64, "B")] {
                let job_id = JobId::try_new(raw_id).unwrap_or(JobId::const_new::<1>());
                let job = make_job(job_id, CapabilityId::const_new::<1>(), vec![]);

                assert_eq!(concurrent.dispatch(job.clone()), Ok(()));
                assert_eq!(concurrent.poll_report(), Some(WorkerReport::Started { job: job_id }));
                assert_eq!(
                    poll_next_report(&mut concurrent, Duration::from_secs(5)),
                    Some(WorkerReport::Succeeded {
                        job: job_id,
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec![expected_item.to_owned()],
                        expansion: None,
                    })
                );

                assert_eq!(sync_port.dispatch(job), Ok(()));
                assert_eq!(sync_port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                assert_eq!(
                    sync_port.poll_report(),
                    Some(WorkerReport::Succeeded {
                        job: job_id,
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec![expected_item.to_owned()],
                        expansion: None,
                    })
                );
            }

            assert_eq!(concurrent.spawner().runner().remaining(), 0);
            assert_eq!(concurrent.spawner().runner().recorded().len(), 2);
            assert_eq!(sync_port.runner().remaining(), 0);
            assert_eq!(sync_port.runner().recorded().len(), 2);
        }

        #[test]
        fn concurrent_port_retains_unacknowledged_reports_and_tracks_job_ownership() {
            let mut runner = FakeProcessRunner::new();
            runner.push_stdout(
                r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"conc-ok\"]}"}"#,
            );
            let mut port =
                ConcurrentCliWorkerPort::from_runner(CliProviderConfig::agy(), runner, Vec::new());
            let j1 = JobId::const_new::<1>();
            let other = JobId::const_new::<77>();

            assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Unknown);
            assert_eq!(port.poll_durable_report(), None);
            port.acknowledge_report(j1);

            assert_eq!(
                port.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec!["seed"])),
                Ok(())
            );
            assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);
            assert_eq!(port.job_ownership(other), WorkerJobOwnership::Unknown);

            let started = WorkerReport::Started { job: j1 };
            assert_eq!(port.poll_durable_report(), Some(started.clone()));
            assert_eq!(port.poll_durable_report(), Some(started.clone()));
            port.acknowledge_report(other);
            assert_eq!(port.poll_durable_report(), Some(started));
            port.acknowledge_report(j1);
            assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);

            let deadline = Instant::now() + Duration::from_secs(5);
            let terminal = loop {
                if let Some(report) = port.poll_durable_report() {
                    break report;
                }
                assert!(Instant::now() < deadline, "timed out waiting for concurrent report");
                thread::sleep(Duration::from_millis(5));
            };
            assert!(matches!(terminal, WorkerReport::Succeeded { job, .. } if job == j1));
            assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Owned);
            assert_eq!(port.poll_durable_report(), Some(terminal.clone()));
            assert_eq!(port.poll_report(), Some(terminal));
            assert_eq!(port.job_ownership(j1), WorkerJobOwnership::Unknown);
            assert_eq!(port.poll_durable_report(), None);
        }

        #[test]
        fn both_cli_ports_bind_session_once_and_reject_mismatches() {
            let b_a = symbiote_runtime::SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<41>(),
                symbiote_runtime::SessionOriginDigest::from_bytes(b"cli-a"),
            );
            let b_b = symbiote_runtime::SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<42>(),
                symbiote_runtime::SessionOriginDigest::from_bytes(b"cli-b"),
            );

            let mut sync_port =
                CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
            assert_eq!(sync_port.session_binding(), None);
            assert_eq!(sync_port.bind_session(b_a), Ok(()));
            assert_eq!(sync_port.session_binding(), Some(b_a));
            assert_eq!(sync_port.bind_session(b_a), Ok(()));
            assert_eq!(
                sync_port.bind_session(b_b),
                Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
            );
            assert_eq!(sync_port.session_binding(), Some(b_a));

            let mut dirty_sync =
                CliWorkerPort::new(CliProviderConfig::agy(), FakeProcessRunner::new(), Vec::new());
            assert_eq!(
                dirty_sync.dispatch(make_job(
                    JobId::const_new::<1>(),
                    CapabilityId::const_new::<1>(),
                    vec![]
                )),
                Ok(())
            );
            assert_eq!(
                dirty_sync.bind_session(b_a),
                Err(symbiote_runtime::WorkerSessionError::DirtyUnbound)
            );
            assert_eq!(dirty_sync.session_binding(), None);

            let mut conc_port = ConcurrentCliWorkerPort::from_runner(
                CliProviderConfig::agy(),
                FakeProcessRunner::new(),
                Vec::new(),
            );
            assert_eq!(conc_port.session_binding(), None);
            assert_eq!(conc_port.bind_session(b_a), Ok(()));
            assert_eq!(conc_port.session_binding(), Some(b_a));
            assert_eq!(conc_port.bind_session(b_a), Ok(()));
            assert_eq!(
                conc_port.bind_session(b_b),
                Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
            );
            assert_eq!(conc_port.session_binding(), Some(b_a));

            let mut dirty_conc = ConcurrentCliWorkerPort::from_runner(
                CliProviderConfig::agy(),
                FakeProcessRunner::new(),
                Vec::new(),
            );
            assert_eq!(
                dirty_conc.dispatch(make_job(
                    JobId::const_new::<1>(),
                    CapabilityId::const_new::<1>(),
                    vec![]
                )),
                Ok(())
            );
            assert_eq!(
                dirty_conc.bind_session(b_a),
                Err(symbiote_runtime::WorkerSessionError::DirtyUnbound)
            );
            assert_eq!(dirty_conc.session_binding(), None);
        }

        #[test]
        fn drained_cli_ports_report_clean_after_failures_and_unknown_cancels() {
            let mut sync_runner = FakeProcessRunner::new();
            sync_runner.push_error(ProcessError::IoFailed("boom".to_owned()));
            let mut sync_port =
                CliWorkerPort::new(CliProviderConfig::agy(), sync_runner, Vec::new());

            // Unknown cancels must not dirty retention_state or accumulate unbounded state.
            for raw in 1_000u64..1_050 {
                if let Ok(unknown) = JobId::try_new(raw) {
                    sync_port.send_cancel(unknown);
                }
            }
            assert_eq!(sync_port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);

            // Failed job leaves diagnostic cached, but once drained retention_state is Clean.
            let j1 = JobId::const_new::<1>();
            assert_eq!(
                sync_port.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(
                sync_port.retention_state(),
                symbiote_runtime::WorkerRetentionState::RetainingWork
            );
            assert_eq!(sync_port.poll_report(), Some(WorkerReport::Started { job: j1 }));
            assert_eq!(
                sync_port.poll_report(),
                Some(WorkerReport::Failed { job: j1, reason: FailureKind::CapabilityError })
            );
            assert_eq!(sync_port.poll_report(), None);
            assert!(sync_port.failure_diagnostic(j1).is_some());
            assert_eq!(sync_port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);

            // Post-completion cancel is also ignored and keeps retention_state Clean.
            sync_port.send_cancel(j1);
            assert_eq!(sync_port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);

            // Concurrent port likewise reports Clean after draining failed/cancelled jobs.
            let mut spawner = ScriptedSpawner::default();
            spawner.next.push_back(Err(ProcessError::SpawnFailed {
                program: "agy".to_owned(),
                detail: "missing".to_owned(),
            }));
            let mut conc_port =
                ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new());
            let j2 = JobId::const_new::<2>();
            assert_eq!(
                conc_port.dispatch(make_job(j2, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(
                conc_port.poll_report(),
                Some(WorkerReport::Failed { job: j2, reason: FailureKind::CapabilityError })
            );
            assert_eq!(conc_port.poll_report(), None);
            assert!(conc_port.failure_diagnostic(j2).is_some());
            assert_eq!(conc_port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);
        }

        #[test]
        fn sync_and_concurrent_ports_report_timed_out_class_and_kill_at_deadline() {
            let timeout = CliTimeoutSecs::const_new::<2>();

            // Sync port maps ProcessError::TimedOut to FailureKind::TimedOut + CliFailureClass::TimedOut.
            let mut runner = FakeProcessRunner::new();
            runner.push_error(ProcessError::TimedOut { timeout });
            let mut sync_port = CliWorkerPort::new(
                CliProviderConfig::agy().with_timeout_secs(timeout),
                runner,
                Vec::new(),
            );
            let j1 = JobId::const_new::<1>();
            assert_eq!(
                sync_port.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(sync_port.poll_report(), Some(WorkerReport::Started { job: j1 }));
            assert_eq!(
                sync_port.poll_report(),
                Some(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut })
            );
            assert_eq!(
                sync_port.failure_diagnostic(j1).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::TimedOut)
            );

            // Concurrent port enforces wall-clock deadline deterministically via ManualClock.
            let clock = Arc::new(ManualClock::new());
            let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut spawner = ScriptedSpawner::default();
            spawner.next.push_back(Ok(ScriptedHandle::new(None, Arc::clone(&killed))));
            let mut conc_port = ConcurrentCliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(timeout),
                spawner,
                Arc::clone(&clock),
                Vec::new(),
            );
            assert_eq!(conc_port.clock().now(), MonotonicInstant::ZERO);

            let j2 = JobId::const_new::<2>();
            assert_eq!(
                conc_port.dispatch(make_job(j2, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(conc_port.poll_report(), Some(WorkerReport::Started { job: j2 }));

            assert_eq!(clock.advance_millis(1_999), MonotonicInstant::from_millis(1_999));
            assert_eq!(conc_port.poll_report(), None);
            assert!(!killed.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(conc_port.in_flight_count(), 1);

            assert_eq!(clock.advance_millis(1), MonotonicInstant::from_millis(2_000));
            assert_eq!(
                conc_port.poll_report(),
                Some(WorkerReport::Failed { job: j2, reason: FailureKind::TimedOut })
            );
            assert!(killed.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(conc_port.in_flight_count(), 0);
            assert_eq!(
                conc_port.failure_diagnostic(j2).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::TimedOut)
            );
        }

        #[test]
        fn send_cancel_does_not_overwrite_stopping_timed_out_state() {
            let timeout = CliTimeoutSecs::const_new::<1>();
            let clock = Arc::new(ManualClock::new());
            let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut handle = ScriptedHandle::new(None, Arc::clone(&killed));
            handle.kill_results.push_back(Err(ProcessError::IoFailed("EPERM".to_owned())));
            handle.kill_results.push_back(Ok(()));

            let mut spawner = ScriptedSpawner::default();
            spawner.next.push_back(Ok(handle));
            let mut port = ConcurrentCliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(timeout),
                spawner,
                Arc::clone(&clock),
                Vec::new(),
            );

            let job = JobId::const_new::<1>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

            // Timeout fires and initial kill fails -> Stopping(TimedOut).
            assert_eq!(clock.advance_millis(1_000), MonotonicInstant::from_millis(1_000));
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.in_flight_count(), 1);

            // Late cancel MUST NOT overwrite Stopping(TimedOut) with Cancelled.
            port.send_cancel(job);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
            );
            assert_eq!(port.poll_report(), None);
            assert!(killed.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(
                port.failure_diagnostic(job).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::TimedOut)
            );
        }

        #[test]
        fn unconfirmed_stop_uses_poll_stop_status_to_release_capacity_without_extra_kills() {
            use crate::runner::{CliTimeoutSecs, ProcessStopStatus};

            #[derive(Clone)]
            struct StopStatusHandle {
                kill_calls: Arc<std::sync::atomic::AtomicUsize>,
                try_wait_calls: Arc<std::sync::atomic::AtomicUsize>,
                status: Arc<Mutex<ProcessStopStatus>>,
            }
            impl SpawnedProcess for StopStatusHandle {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    let _ = self.try_wait_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    Err(ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<2>() })
                }
                fn kill(&mut self) -> Result<(), ProcessError> {
                    let _ = self.kill_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    Err(ProcessError::IoFailed("EPERM".to_owned()))
                }
                fn poll_stop_status(&mut self) -> ProcessStopStatus {
                    self.status
                        .lock()
                        .map_or(ProcessStopStatus::Inconclusive, |guard| guard.clone())
                }
            }
            struct StopStatusSpawner(Option<StopStatusHandle>);
            impl ProcessSpawner for StopStatusSpawner {
                type Handle = StopStatusHandle;
                fn spawn(&mut self, _: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                    self.0.take().ok_or(ProcessError::NoScriptedResponse)
                }
            }

            let kill_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let try_wait_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let status = Arc::new(Mutex::new(ProcessStopStatus::StillRunning));
            let clock = Arc::new(ManualClock::new());
            let mut port = ConcurrentCliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<2>()),
                StopStatusSpawner(Some(StopStatusHandle {
                    kill_calls: Arc::clone(&kill_calls),
                    try_wait_calls: Arc::clone(&try_wait_calls),
                    status: Arc::clone(&status),
                })),
                Arc::clone(&clock),
                Vec::new(),
            );

            let job = JobId::const_new::<191>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

            // Exhaust 1 + MAX_STOPPING_KILL_ATTEMPTS kill failures and enter UnconfirmedStop.
            port.send_cancel(job);
            for _ in 0..usize::from(MAX_STOPPING_KILL_ATTEMPTS) + 6 {
                assert_eq!(port.poll_report(), None);
            }
            assert_eq!(
                kill_calls.load(std::sync::atomic::Ordering::Acquire),
                1 + usize::from(MAX_STOPPING_KILL_ATTEMPTS)
            );
            assert_eq!(
                try_wait_calls.load(std::sync::atomic::Ordering::Acquire),
                0,
                "Stopping and UnconfirmedStop must inspect poll_stop_status instead of try_wait"
            );
            assert_eq!(port.in_flight_count(), 1);

            // Inconclusive inspection keeps capacity held without extra kills.
            if let Ok(mut guard) = status.lock() {
                *guard = ProcessStopStatus::Inconclusive;
            }
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.in_flight_count(), 1);
            assert_eq!(
                kill_calls.load(std::sync::atomic::Ordering::Acquire),
                1 + usize::from(MAX_STOPPING_KILL_ATTEMPTS)
            );

            // Advance past deadline and mark confirmed stopped (e.g. reaped TimedOut):
            // UnconfirmedStop recognizes ConfirmedStopped, emits TimedOut, and frees capacity.
            assert_eq!(clock.advance_millis(2_500), MonotonicInstant::from_millis(2_500));
            if let Ok(mut guard) = status.lock() {
                *guard = ProcessStopStatus::ConfirmedStopped(
                    crate::runner::ConfirmedTermination::from_reaped_group(
                        crate::runner::ContainmentTier::ProcessGroupOnly,
                        crate::runner::SessionEscapeStatus::UnverifiedProcessGroupOnly,
                    ),
                );
            }
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
            );
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
            assert_eq!(
                kill_calls.load(std::sync::atomic::Ordering::Acquire),
                1 + usize::from(MAX_STOPPING_KILL_ATTEMPTS)
            );
            assert_eq!(try_wait_calls.load(std::sync::atomic::Ordering::Acquire), 0);
        }

        #[test]
        fn poll_crossing_deadline_classifies_late_cli_output_as_timed_out_without_extra_kill() {
            use crate::runner::CliTimeoutSecs;

            struct ClockAdvancingHandle {
                clock: Arc<ManualClock>,
                advance_ms: u64,
                kill_calls: Arc<std::sync::atomic::AtomicUsize>,
                return_output: bool,
            }
            impl SpawnedProcess for ClockAdvancingHandle {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    let _ = self.clock.advance_millis(self.advance_ms);
                    if self.return_output {
                        Ok(Some(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"late\"]}"}"#,
                            String::new(),
                        )))
                    } else {
                        Ok(None)
                    }
                }
                fn kill(&mut self) -> Result<(), ProcessError> {
                    let _ = self.kill_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    Ok(())
                }
            }
            struct ClockAdvancingSpawner(VecDeque<ClockAdvancingHandle>);
            impl ProcessSpawner for ClockAdvancingSpawner {
                type Handle = ClockAdvancingHandle;
                fn spawn(&mut self, _: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                    self.0.pop_front().ok_or(ProcessError::NoScriptedResponse)
                }
            }

            // Case 1: try_wait starts 1ms before deadline and crosses deadline while returning
            // Ok(Some(output)) -> classifies as TimedOut without invoking kill().
            let clock = Arc::new(ManualClock::new());
            let kill_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut port = ConcurrentCliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<2>()),
                ClockAdvancingSpawner(VecDeque::from([ClockAdvancingHandle {
                    clock: Arc::clone(&clock),
                    advance_ms: 5,
                    kill_calls: Arc::clone(&kill_calls),
                    return_output: true,
                }])),
                Arc::clone(&clock),
                Vec::new(),
            );
            let j1 = JobId::const_new::<194>();
            assert_eq!(port.dispatch(make_job(j1, CapabilityId::const_new::<1>(), vec![])), Ok(()));
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));
            assert_eq!(clock.advance_millis(1_999), MonotonicInstant::from_millis(1_999));
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut })
            );
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(kill_calls.load(std::sync::atomic::Ordering::Acquire), 0);

            // Case 2: First in-flight job advances clock across second job's deadline during
            // poll_report traversal -> second job sees fresh clock and times out immediately.
            let clock2 = Arc::new(ManualClock::new());
            let kills_a = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let kills_b = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut port2 = ConcurrentCliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<2>()),
                ClockAdvancingSpawner(VecDeque::from([
                    ClockAdvancingHandle {
                        clock: Arc::clone(&clock2),
                        advance_ms: 10,
                        kill_calls: Arc::clone(&kills_a),
                        return_output: false,
                    },
                    ClockAdvancingHandle {
                        clock: Arc::clone(&clock2),
                        advance_ms: 0,
                        kill_calls: Arc::clone(&kills_b),
                        return_output: true,
                    },
                ])),
                Arc::clone(&clock2),
                Vec::new(),
            );
            let ja = JobId::const_new::<195>();
            let jb = JobId::const_new::<196>();
            assert_eq!(
                port2.dispatch(make_job(ja, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(
                port2.dispatch(make_job(jb, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port2.poll_report(), Some(WorkerReport::Started { job: ja }));
            assert_eq!(port2.poll_report(), Some(WorkerReport::Started { job: jb }));
            assert_eq!(clock2.advance_millis(1_995), MonotonicInstant::from_millis(1_995));
            assert_eq!(
                port2.poll_report(),
                Some(WorkerReport::Failed { job: jb, reason: FailureKind::TimedOut })
            );
            assert_eq!(kills_b.load(std::sync::atomic::Ordering::Acquire), 1);
        }

        #[test]
        fn next_job_deadline_returns_none_for_synthetic_routes_and_some_for_cli_routes() {
            use symbiote_kernel::EpochMillis;

            use crate::runner::CliTimeoutSecs;

            let syn_transition = TransitionId::const_new::<1>();
            let syn_cap = CapabilityId::const_new::<1>();
            let cli_transition = TransitionId::const_new::<2>();
            let cli_cap = CapabilityId::const_new::<2>();

            let mut router = CapabilityTaskRouter::new();
            assert_eq!(
                router.insert(
                    TaskRouteKey::root(syn_transition, syn_cap),
                    TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>())),
                ),
                Ok(None)
            );
            assert_eq!(
                router.insert(
                    TaskRouteKey::root(cli_transition, cli_cap),
                    TaskRoute::Cli(CliTaskRoute::new(None, None)),
                ),
                Ok(None)
            );

            let syn_target = symbiote_runtime::JobDeadlineTarget {
                scope: ROOT_SCOPE_ID,
                transition: syn_transition,
                capability: syn_cap,
            };
            let cli_target = symbiote_runtime::JobDeadlineTarget {
                scope: ROOT_SCOPE_ID,
                transition: cli_transition,
                capability: cli_cap,
            };

            let cfg = CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<5>());
            let sync_port = CliWorkerPort::new(cfg.clone(), FakeProcessRunner::new(), Vec::new())
                .with_task_router(router.clone());
            assert_eq!(sync_port.next_job_deadline(syn_target), None);
            assert!(sync_port.next_job_deadline(cli_target).is_some());

            let origin = EpochMillis::from_millis(1_700_000_000_000);
            let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
            let conc_port = ConcurrentCliWorkerPort::with_clock(
                cfg,
                crate::runner::ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                clock,
                Vec::new(),
            )
            .with_task_router(router);
            assert_eq!(conc_port.next_job_deadline(syn_target), None);
            assert_eq!(
                conc_port.next_job_deadline(cli_target),
                Some(origin.saturating_add_millis(5_000))
            );
        }

        #[test]
        fn concurrent_port_enforces_propagated_deadline_across_persistence_and_spawn_lag() {
            use symbiote_kernel::EpochMillis;
            use symbiote_runtime::JobDeadlineTarget;

            use crate::runner::CliTimeoutSecs;

            struct SlowSpawnHandle {
                output: Option<ProcessOutput>,
                killed: bool,
            }

            impl SpawnedProcess for SlowSpawnHandle {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    Ok(self.output.take())
                }

                fn kill(&mut self) -> Result<(), ProcessError> {
                    self.killed = true;
                    Ok(())
                }
            }

            struct LaggyBudgetSpawner {
                cap: CliTimeoutSecs,
                clock: Arc<ManualClock>,
                spawn_lag_ms: u64,
                observed: Vec<(CliTimeoutSecs, u64)>,
            }

            impl ProcessSpawner for LaggyBudgetSpawner {
                type Handle = SlowSpawnHandle;

                fn max_timeout(&self) -> Option<CliTimeoutSecs> {
                    Some(self.cap)
                }

                fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                    let _ = self.clock.advance_millis(self.spawn_lag_ms);
                    Ok(SlowSpawnHandle {
                        output: Some(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"late\"]}"}"#,
                            String::new(),
                        )),
                        killed: false,
                    })
                }

                fn spawn_with_budget(
                    &mut self,
                    spec: &CommandSpec,
                    timeout: CliTimeoutSecs,
                    budget_ms: u64,
                ) -> Result<Self::Handle, ProcessError> {
                    self.observed.push((timeout, budget_ms));
                    self.spawn(spec)
                }
            }

            let origin = EpochMillis::from_millis(1_700_000_000_000);
            let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
            let cfg = CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<10>());
            let cap = CliTimeoutSecs::const_new::<1>();
            let spawner = LaggyBudgetSpawner {
                cap,
                clock: Arc::clone(&clock),
                spawn_lag_ms: 100,
                observed: Vec::new(),
            };
            let mut port =
                ConcurrentCliWorkerPort::with_clock(cfg, spawner, Arc::clone(&clock), Vec::new());

            // T = 0 ms: durable deadline clamps 10 s config against 1 s spawner cap -> 1_000 ms.
            let target = JobDeadlineTarget {
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                capability: CapabilityId::const_new::<1>(),
            };
            let durable_deadline = port.next_job_deadline(target);
            assert_eq!(durable_deadline, Some(origin.saturating_add_millis(1_000)));

            // T = 800 ms: persistence lag leaves 200 ms budget; spawn takes +100 ms (to 900 ms)
            // without pushing live_deadline past 1_000 ms.
            let _ = clock.advance_millis(800);
            let j1 = JobId::const_new::<1>();
            let mut job1 = make_job(j1, CapabilityId::const_new::<1>(), vec!["seed"]);
            job1.deadline_epoch_ms = durable_deadline;
            assert_eq!(port.dispatch(job1), Ok(()));
            assert_eq!(port.spawner().observed, vec![(cap, 200)]);
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));

            // T = 1_100 ms: past durable deadline (1_000 ms) -> TimedOut, never Succeeded.
            let _ = clock.advance_millis(200);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut })
            );
            assert_eq!(port.in_flight_count(), 0);

            // Already-expired dispatch fails TimedOut immediately without spawning.
            let j2 = JobId::const_new::<2>();
            let mut job2 = make_job(j2, CapabilityId::const_new::<1>(), vec!["expired"]);
            job2.deadline_epoch_ms = durable_deadline;
            assert_eq!(port.dispatch(job2), Ok(()));
            assert_eq!(port.spawner().observed.len(), 1);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job: j2, reason: FailureKind::TimedOut })
            );
            assert_eq!(port.in_flight_count(), 0);
        }

        #[test]
        fn stopping_state_kill_retries_are_bounded_and_never_fabricate_cancel_ack() {
            // Persistent kill failure on cancel stops retrying kill() after
            // MAX_STOPPING_KILL_ATTEMPTS while retaining ownership and capacity
            // until the underlying process actually exits.
            #[derive(Clone)]
            struct CountingRefuseStopHandle {
                kill_calls: Arc<std::sync::atomic::AtomicUsize>,
                released: Arc<std::sync::atomic::AtomicBool>,
            }
            impl SpawnedProcess for CountingRefuseStopHandle {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    if self.released.load(std::sync::atomic::Ordering::Acquire) {
                        Ok(Some(ProcessOutput::new(
                            ProcessExit::Signaled,
                            String::new(),
                            String::new(),
                        )))
                    } else {
                        Ok(None)
                    }
                }
                fn kill(&mut self) -> Result<(), ProcessError> {
                    let _ = self.kill_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    Err(ProcessError::IoFailed("EPERM".to_owned()))
                }
            }
            struct CountingRefuseSpawner(Option<CountingRefuseStopHandle>);
            impl ProcessSpawner for CountingRefuseSpawner {
                type Handle = CountingRefuseStopHandle;
                fn spawn(&mut self, _: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                    self.0.take().ok_or(ProcessError::NoScriptedResponse)
                }
            }

            let kill_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let spawner = CountingRefuseSpawner(Some(CountingRefuseStopHandle {
                kill_calls: Arc::clone(&kill_calls),
                released: Arc::clone(&released),
            }));
            let mut port =
                ConcurrentCliWorkerPort::new(CliProviderConfig::agy(), spawner, Vec::new());

            let job = JobId::const_new::<1>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

            // Initial send_cancel fails kill() and enters Stopping.
            port.send_cancel(job);
            assert_eq!(kill_calls.load(std::sync::atomic::Ordering::Acquire), 1);

            // Exhaust all MAX_STOPPING_KILL_ATTEMPTS poll retries plus extra polls:
            // kill() stops retrying at 1 + MAX_STOPPING_KILL_ATTEMPTS, and ownership
            // stays held without emitting a premature failure or CancelAcknowledged.
            for _ in 0..usize::from(MAX_STOPPING_KILL_ATTEMPTS) + 8 {
                assert_eq!(port.poll_report(), None);
                assert_eq!(port.in_flight_count(), 1);
                assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
                assert_eq!(
                    port.retention_state(),
                    symbiote_runtime::WorkerRetentionState::RetainingWork
                );
            }
            assert_eq!(
                kill_calls.load(std::sync::atomic::Ordering::Acquire),
                1 + usize::from(MAX_STOPPING_KILL_ATTEMPTS)
            );

            // Once parked in UnconfirmedStop, send_cancel does not retry kill().
            port.send_cancel(job);
            assert_eq!(
                kill_calls.load(std::sync::atomic::Ordering::Acquire),
                1 + usize::from(MAX_STOPPING_KILL_ATTEMPTS)
            );
            assert_eq!(port.in_flight_count(), 1);

            // Once the process actually exits, poll_report emits the confirmed terminal
            // report (never CancelAcknowledged) and releases capacity.
            released.store(true, std::sync::atomic::Ordering::Release);
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job, reason: FailureKind::CapabilityError })
            );
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.in_flight_count(), 0);
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
            assert_eq!(port.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);
        }

        #[test]
        fn agy_workers_embed_standard_schema_matching_json_schema_flag() {
            let expected = crate::envelope::provider_response_json_schema();
            let marker = "Return only one JSON object matching this schema:\n";
            let ok_stdout = r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"agy-ok\"]}"}"#;

            let mut sync_runner = FakeProcessRunner::new();
            sync_runner.push_stdout(ok_stdout);
            let mut sync_port =
                CliWorkerPort::new(CliProviderConfig::agy(), sync_runner, Vec::new());
            let sync_job =
                make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
            assert_eq!(sync_port.dispatch(sync_job), Ok(()));
            assert_eq!(
                sync_port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<1>() })
            );
            assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Succeeded { .. })));

            let mut conc_runner = FakeProcessRunner::new();
            conc_runner.push_stdout(ok_stdout);
            let mut conc_port = ConcurrentCliWorkerPort::from_runner(
                CliProviderConfig::agy(),
                conc_runner,
                Vec::new(),
            );
            let conc_job =
                make_job(JobId::const_new::<2>(), CapabilityId::const_new::<1>(), vec![]);
            assert_eq!(conc_port.dispatch(conc_job), Ok(()));
            assert_eq!(
                conc_port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<2>() })
            );
            let conc_terminal = loop {
                if let Some(report) = conc_port.poll_report() {
                    break report;
                }
                std::thread::yield_now();
            };
            assert!(matches!(conc_terminal, WorkerReport::Succeeded { .. }));

            for recorded in [sync_port.runner().recorded(), conc_port.spawner().runner().recorded()]
            {
                assert_eq!(recorded.len(), 1);
                let spec = &recorded[0];
                let flag_schema = spec
                    .args
                    .windows(2)
                    .find_map(|pair| (pair[0] == "--json-schema").then(|| pair[1].clone()))
                    .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
                let prompt_schema = spec
                    .args
                    .iter()
                    .find_map(|arg| arg.strip_prefix("--print="))
                    .and_then(|prompt| prompt.split_once(marker))
                    .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok());

                assert_eq!(flag_schema.as_ref(), Some(&expected));
                assert_eq!(prompt_schema, flag_schema);
                let input_port = prompt_schema.as_ref().and_then(|s| s.pointer("/$defs/InputPort"));
                let required = input_port
                    .and_then(|d| d.get("required"))
                    .and_then(serde_json::Value::as_array);
                assert_eq!(
                    required,
                    Some(&vec![serde_json::json!("place"), serde_json::json!("kind")])
                );
                assert_eq!(
                    input_port
                        .and_then(|d| d.pointer("/properties/guard/anyOf"))
                        .and_then(serde_json::Value::as_array),
                    None
                );
            }
        }

        #[test]
        fn codex_workers_embed_strict_schema_matching_output_schema_file() {
            #[derive(Clone)]
            struct ObservedCodexRun {
                prompt: String,
                file_schema: Option<serde_json::Value>,
            }

            #[derive(Clone)]
            struct PromptAndSchemaRunner {
                observed: Arc<Mutex<Vec<ObservedCodexRun>>>,
            }

            impl ProcessRunner for PromptAndSchemaRunner {
                fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    let file_schema = spec
                        .args
                        .windows(2)
                        .find_map(|pair| (pair[0] == "--output-schema").then(|| pair[1].clone()))
                        .and_then(|path| std::fs::read_to_string(path).ok())
                        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
                    if let Ok(mut guard) = self.observed.lock() {
                        guard.push(ObservedCodexRun {
                            prompt: spec.stdin.as_str().to_owned(),
                            file_schema,
                        });
                    }
                    Ok(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        r#"{"outcome":1,"context_delta":["codex-ok"],"expansion":null}"#,
                        String::new(),
                    ))
                }
            }

            let expected = crate::envelope::provider_response_openai_strict_schema();
            let marker = "Return only one JSON object matching this schema:\n";

            let sync_observed = Arc::new(Mutex::new(Vec::new()));
            let mut sync_port = CliWorkerPort::new(
                CliProviderConfig::codex(),
                PromptAndSchemaRunner { observed: Arc::clone(&sync_observed) },
                Vec::new(),
            );
            let sync_job =
                make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
            assert_eq!(sync_port.dispatch(sync_job), Ok(()));
            assert_eq!(
                sync_port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<1>() })
            );
            assert!(matches!(sync_port.poll_report(), Some(WorkerReport::Succeeded { .. })));

            let conc_observed = Arc::new(Mutex::new(Vec::new()));
            let mut conc_port = ConcurrentCliWorkerPort::from_runner(
                CliProviderConfig::codex(),
                PromptAndSchemaRunner { observed: Arc::clone(&conc_observed) },
                Vec::new(),
            );
            let conc_job =
                make_job(JobId::const_new::<2>(), CapabilityId::const_new::<1>(), vec![]);
            assert_eq!(conc_port.dispatch(conc_job), Ok(()));
            assert_eq!(
                conc_port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<2>() })
            );
            let conc_terminal = loop {
                if let Some(report) = conc_port.poll_report() {
                    break report;
                }
                std::thread::yield_now();
            };
            assert!(matches!(conc_terminal, WorkerReport::Succeeded { .. }));

            for bucket in [sync_observed, conc_observed] {
                let entries = bucket.lock().ok().map_or_default(|g| g.clone());
                assert_eq!(entries.len(), 1);
                let run = &entries[0];
                let prompt_schema = run
                    .prompt
                    .split_once(marker)
                    .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok());

                assert_eq!(run.file_schema.as_ref(), Some(&expected));
                assert_eq!(prompt_schema, run.file_schema);
                let input_port = prompt_schema.as_ref().and_then(|s| s.pointer("/$defs/InputPort"));
                let required = input_port
                    .and_then(|d| d.get("required"))
                    .and_then(serde_json::Value::as_array);
                assert!(required.is_some_and(|req| req.contains(&serde_json::json!("guard"))));
                assert!(
                    input_port
                        .and_then(|d| d.pointer("/properties/guard/anyOf"))
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|variants| {
                            variants.iter().any(|v| v == &serde_json::json!({"type": "null"}))
                        })
                );
            }
        }

        #[test]
        fn repeated_send_cancel_consumes_cli_stop_retry_budget() {
            #[derive(Clone)]
            struct CountingFailKillHandle {
                kill_calls: Arc<std::sync::atomic::AtomicUsize>,
            }
            impl SpawnedProcess for CountingFailKillHandle {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    Ok(None)
                }
                fn kill(&mut self) -> Result<(), ProcessError> {
                    let _ = self.kill_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    Err(ProcessError::IoFailed("EPERM".to_owned()))
                }
            }
            struct SingleSpawner(Option<CountingFailKillHandle>);
            impl ProcessSpawner for SingleSpawner {
                type Handle = CountingFailKillHandle;
                fn spawn(&mut self, _: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                    self.0.take().ok_or(ProcessError::NoScriptedResponse)
                }
            }

            let kill_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut port = ConcurrentCliWorkerPort::new(
                CliProviderConfig::agy(),
                SingleSpawner(Some(CountingFailKillHandle { kill_calls: Arc::clone(&kill_calls) })),
                Vec::new(),
            );
            let job = JobId::const_new::<1>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

            for _ in 0..usize::from(MAX_STOPPING_KILL_ATTEMPTS) + 10 {
                port.send_cancel(job);
            }
            assert_eq!(
                kill_calls.load(std::sync::atomic::Ordering::Acquire),
                1 + usize::from(MAX_STOPPING_KILL_ATTEMPTS)
            );
            assert_eq!(port.poll_report(), None);
            assert_eq!(
                kill_calls.load(std::sync::atomic::Ordering::Acquire),
                1 + usize::from(MAX_STOPPING_KILL_ATTEMPTS)
            );
            assert_eq!(port.in_flight_count(), 1);
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
        }

        #[test]
        fn late_poll_after_deadline_rejects_succeeding_cli_output() {
            let timeout = CliTimeoutSecs::const_new::<2>();
            let clock = Arc::new(ManualClock::new());
            let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let ready_output = ProcessOutput::new(
                ProcessExit::SUCCESS,
                serde_json::json!({
                    "status": "SUCCESS",
                    "conversation_id": "conv-late",
                    "structured_output": { "outcome": 1, "context_delta": ["late"] }
                })
                .to_string(),
                String::new(),
            );
            let mut spawner = ScriptedSpawner::default();
            spawner
                .next
                .push_back(Ok(ScriptedHandle::new(Some(Ok(ready_output)), Arc::clone(&killed))));
            let mut port = ConcurrentCliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(timeout),
                spawner,
                Arc::clone(&clock),
                Vec::new(),
            );

            let job = JobId::const_new::<1>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

            // Advance past deadline before polling: even though try_wait would return
            // a valid exit-0 receipt, hard deadline wins and kills the handle.
            assert_eq!(clock.advance_millis(2_500), MonotonicInstant::from_millis(2_500));
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
            );
            assert!(killed.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(
                port.failure_diagnostic(job).map(CliFailureDiagnostic::class),
                Some(CliFailureClass::TimedOut)
            );
            assert_eq!(port.in_flight_count(), 0);
        }

        #[test]
        fn next_job_deadline_does_not_block_while_shared_runner_mutex_is_held() {
            use std::sync::mpsc;

            use symbiote_runtime::{EpochMillis, JobDeadlineTarget};

            use crate::runner::{SharedProcessRunner, ThreadedProcessSpawner};

            struct CappedBlockingRunner {
                ceiling: CliTimeoutSecs,
                gate: Option<(mpsc::SyncSender<()>, mpsc::Receiver<()>)>,
            }

            impl ProcessRunner for CappedBlockingRunner {
                fn max_timeout(&self) -> Option<CliTimeoutSecs> {
                    Some(self.ceiling)
                }

                fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    if let Some((entered_tx, release_rx)) = self.gate.take() {
                        let _ = entered_tx.send(());
                        let _ = release_rx.recv();
                    }
                    Ok(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        serde_json::json!({
                            "status": "SUCCESS",
                            "conversation_id": "conv-nonblocking",
                            "structured_output": { "outcome": 1, "context_delta": ["done"] }
                        })
                        .to_string(),
                        String::new(),
                    ))
                }
            }

            let origin = EpochMillis::from_millis(1_700_000_000_000);
            let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
            let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
            let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
            let shared = SharedProcessRunner::new(CappedBlockingRunner {
                ceiling: CliTimeoutSecs::const_new::<3>(),
                gate: Some((entered_tx, release_rx)),
            });
            let spawner = ThreadedProcessSpawner::new(shared.clone());
            let mut port = ConcurrentCliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<30>()),
                spawner,
                Arc::clone(&clock),
                Vec::new(),
            );
            let sync_port = CliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<30>()),
                shared.clone(),
                Arc::clone(&clock),
                Vec::new(),
            );

            let job_a = JobId::const_new::<1>();
            let job_b = JobId::const_new::<2>();
            assert_eq!(
                port.dispatch(make_job(job_a, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_a }));
            assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

            // While Job A holds the shared execution mutex, timeout ceiling remains identical
            // lock-free on the runner, synchronous worker, concurrent worker, and newly
            // constructed threaded spawners.
            let target_b = JobDeadlineTarget {
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<2>(),
                capability: CapabilityId::const_new::<2>(),
            };
            let expected_deadline = Some(origin.saturating_add_millis(3_000));
            assert_eq!(shared.max_timeout(), Some(CliTimeoutSecs::const_new::<3>()));
            assert_eq!(sync_port.next_job_deadline(target_b), expected_deadline);
            assert_eq!(port.next_job_deadline(target_b), expected_deadline);
            let contended_spawner = ThreadedProcessSpawner::new(shared.clone());
            assert_eq!(contended_spawner.max_timeout(), Some(CliTimeoutSecs::const_new::<3>()));
            assert_eq!(
                port.dispatch(make_job(job_b, CapabilityId::const_new::<2>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_b }));

            let _ = release_tx.send(());
            let mut finished = 0usize;
            let wait_limit = Instant::now() + Duration::from_secs(5);
            while finished < 2 {
                assert!(Instant::now() < wait_limit, "timed out waiting for jobs A and B");
                if let Some(WorkerReport::Succeeded { .. }) = port.poll_report() {
                    finished += 1;
                } else {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            // Ceiling stays identical after releasing the execution mutex too.
            assert_eq!(shared.max_timeout(), Some(CliTimeoutSecs::const_new::<3>()));
            assert_eq!(sync_port.next_job_deadline(target_b), expected_deadline);
            assert_eq!(port.in_flight_count(), 0);
        }

        struct GatedUnconfirmedHandle(Arc<std::sync::atomic::AtomicU8>);

        impl SpawnedProcess for GatedUnconfirmedHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(None)
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                Err(ProcessError::IoFailed("EPERM".to_owned()))
            }

            fn poll_stop_status(&mut self) -> crate::runner::ProcessStopStatus {
                match self.0.load(std::sync::atomic::Ordering::Acquire) {
                    0 => crate::runner::ProcessStopStatus::StillRunning,
                    1 => crate::runner::ProcessStopStatus::Inconclusive,
                    _ => crate::runner::ProcessStopStatus::ConfirmedStopped(
                        crate::runner::ConfirmedTermination::from_reaped_group(
                            crate::runner::ContainmentTier::ProcessGroupOnly,
                            crate::runner::SessionEscapeStatus::UnverifiedProcessGroupOnly,
                        ),
                    ),
                }
            }
        }

        #[test]
        fn sync_cli_worker_retains_capacity_until_unconfirmed_stop_confirms() {
            use std::sync::atomic::{AtomicU8, Ordering};

            use symbiote_runtime::WorkerRetentionState;

            struct UnconfirmedSyncRunner {
                clock: Arc<ManualClock>,
                advance_ms: u64,
                state: Arc<AtomicU8>,
            }

            impl ProcessRunner for UnconfirmedSyncRunner {
                fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    Err(ProcessError::UnconfirmedTermination("EPERM".to_owned()))
                }

                fn run_with_stop_handle(
                    &mut self,
                    _spec: &CommandSpec,
                    _timeout: Option<CliTimeoutSecs>,
                    _budget_ms: Option<u64>,
                    _cancelled: Option<&std::sync::atomic::AtomicBool>,
                ) -> Result<Option<ProcessOutput>, crate::runner::ProcessFailure> {
                    if self.advance_ms > 0 {
                        let _ = self.clock.advance_millis(self.advance_ms);
                    }
                    Err(crate::runner::ProcessFailure::with_unconfirmed_stop(
                        ProcessError::UnconfirmedTermination("EPERM".to_owned()),
                        crate::runner::BoxedSpawnedProcess::new(Box::new(GatedUnconfirmedHandle(
                            Arc::clone(&self.state),
                        ))),
                    ))
                }
            }

            let clock = Arc::new(ManualClock::new());
            let state = Arc::new(AtomicU8::new(0));
            let runner = UnconfirmedSyncRunner {
                clock: Arc::clone(&clock),
                advance_ms: 5_000,
                state: Arc::clone(&state),
            };
            let mut sync_port = CliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<2>()),
                runner,
                Arc::clone(&clock),
                Vec::new(),
            );
            let job = JobId::const_new::<1>();
            assert_eq!(
                sync_port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(sync_port.poll_report(), Some(WorkerReport::Started { job }));
            assert_eq!(sync_port.poll_report(), None);
            assert_eq!(sync_port.job_ownership(job), WorkerJobOwnership::Owned);
            assert_eq!(sync_port.retention_state(), WorkerRetentionState::RetainingWork);
            sync_port.send_cancel(job);
            assert_eq!(sync_port.poll_report(), None);
            state.store(1, Ordering::Release);
            assert_eq!(sync_port.poll_report(), None);
            assert_eq!(sync_port.job_ownership(job), WorkerJobOwnership::Owned);

            state.store(2, Ordering::Release);
            assert_eq!(
                sync_port.poll_report(),
                Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
            );
            assert_eq!(sync_port.job_ownership(job), WorkerJobOwnership::Unknown);
            assert_eq!(sync_port.retention_state(), WorkerRetentionState::Clean);

            // Non-expired UnconfirmedTermination (e.g., init cleanup failure) reports CapabilityError.
            let state_init = Arc::new(AtomicU8::new(0));
            let clock_init = Arc::new(ManualClock::at_epoch(
                MonotonicInstant::ZERO,
                symbiote_kernel::EpochMillis::from_millis(1_000),
            ));
            let mut init_port = CliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<2>()),
                UnconfirmedSyncRunner {
                    clock: Arc::clone(&clock_init),
                    advance_ms: 0,
                    state: Arc::clone(&state_init),
                },
                Arc::clone(&clock_init),
                Vec::new(),
            );
            let job2 = JobId::const_new::<2>();
            let mut dispatched2 = make_job(job2, CapabilityId::const_new::<1>(), vec![]);
            dispatched2.deadline_epoch_ms = Some(symbiote_kernel::EpochMillis::from_millis(3_000));
            assert_eq!(init_port.dispatch(dispatched2), Ok(()));
            assert_eq!(init_port.poll_report(), Some(WorkerReport::Started { job: job2 }));
            assert_eq!(init_port.poll_report(), None);
            state_init.store(2, Ordering::Release);
            assert_eq!(
                init_port.poll_report(),
                Some(WorkerReport::Failed { job: job2, reason: FailureKind::CapabilityError })
            );
            assert_eq!(init_port.retention_state(), WorkerRetentionState::Clean);
        }

        #[test]
        fn concurrent_cli_worker_retains_capacity_on_unconfirmed_spawn_init_error() {
            use std::sync::atomic::{AtomicU8, Ordering};

            use symbiote_runtime::WorkerRetentionState;

            struct InitFailSpawner {
                state: Arc<AtomicU8>,
            }

            impl ProcessSpawner for InitFailSpawner {
                type Handle = GatedUnconfirmedHandle;

                fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                    Err(ProcessError::UnconfirmedTermination("init EPERM".to_owned()))
                }

                fn spawn_with_stop_handle(
                    &mut self,
                    _spec: &CommandSpec,
                    _timeout: Option<CliTimeoutSecs>,
                    _budget_ms: Option<u64>,
                ) -> Result<Self::Handle, crate::runner::ProcessFailure> {
                    Err(crate::runner::ProcessFailure::with_unconfirmed_stop(
                        ProcessError::UnconfirmedTermination("init EPERM".to_owned()),
                        crate::runner::BoxedSpawnedProcess::new(Box::new(GatedUnconfirmedHandle(
                            Arc::clone(&self.state),
                        ))),
                    ))
                }
            }

            let init_state = Arc::new(AtomicU8::new(0));
            let mut conc_port = ConcurrentCliWorkerPort::new(
                CliProviderConfig::agy(),
                InitFailSpawner { state: Arc::clone(&init_state) },
                Vec::new(),
            );
            let init_job = JobId::const_new::<2>();
            assert_eq!(
                conc_port.dispatch(make_job(init_job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(conc_port.poll_report(), Some(WorkerReport::Started { job: init_job }));
            assert_eq!(conc_port.in_flight_count(), 1);
            assert_eq!(conc_port.job_ownership(init_job), WorkerJobOwnership::Owned);
            assert_eq!(conc_port.retention_state(), WorkerRetentionState::RetainingWork);
            conc_port.send_cancel(init_job);
            assert_eq!(conc_port.poll_report(), None);

            init_state.store(2, Ordering::Release);
            assert_eq!(
                conc_port.poll_report(),
                Some(WorkerReport::Failed { job: init_job, reason: FailureKind::CapabilityError })
            );
            assert_eq!(conc_port.in_flight_count(), 0);
            assert_eq!(conc_port.retention_state(), WorkerRetentionState::Clean);
        }

        #[test]
        fn sync_cli_worker_retains_live_stop_handle_for_non_unconfirmed_error() {
            use std::sync::atomic::{AtomicU8, Ordering};

            use symbiote_runtime::WorkerRetentionState;

            struct IoPipeWithHandleRunner {
                state: Arc<AtomicU8>,
                terminal_unconfirmed: bool,
            }

            impl ProcessRunner for IoPipeWithHandleRunner {
                fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    Err(ProcessError::IoFailed("pipe".to_owned()))
                }

                fn run_with_stop_handle(
                    &mut self,
                    _spec: &CommandSpec,
                    _timeout: Option<CliTimeoutSecs>,
                    _budget_ms: Option<u64>,
                    _cancelled: Option<&std::sync::atomic::AtomicBool>,
                ) -> Result<Option<ProcessOutput>, crate::runner::ProcessFailure> {
                    if self.terminal_unconfirmed {
                        Err(crate::runner::ProcessFailure::Terminal(
                            ProcessError::UnconfirmedTermination("direct terminal".to_owned()),
                        ))
                    } else {
                        Err(crate::runner::ProcessFailure::with_unconfirmed_stop(
                            ProcessError::IoFailed("pipe".to_owned()),
                            crate::runner::BoxedSpawnedProcess::new(Box::new(
                                GatedUnconfirmedHandle(Arc::clone(&self.state)),
                            )),
                        ))
                    }
                }
            }

            let sync_state = Arc::new(AtomicU8::new(0));
            let mut sync_port = CliWorkerPort::new(
                CliProviderConfig::agy(),
                IoPipeWithHandleRunner {
                    state: Arc::clone(&sync_state),
                    terminal_unconfirmed: false,
                },
                Vec::new(),
            );
            let sync_job = JobId::const_new::<10>();
            assert_eq!(
                sync_port.dispatch(make_job(sync_job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(sync_port.poll_report(), Some(WorkerReport::Started { job: sync_job }));
            assert_eq!(sync_port.poll_report(), None);
            assert_eq!(sync_port.job_ownership(sync_job), WorkerJobOwnership::Owned);
            assert_eq!(sync_port.retention_state(), WorkerRetentionState::RetainingWork);
            sync_state.store(2, Ordering::Release);
            assert_eq!(
                sync_port.poll_report(),
                Some(WorkerReport::Failed { job: sync_job, reason: FailureKind::CapabilityError })
            );
            assert_eq!(sync_port.job_ownership(sync_job), WorkerJobOwnership::Unknown);
            assert_eq!(sync_port.retention_state(), WorkerRetentionState::Clean);

            let mut conservative_sync = CliWorkerPort::new(
                CliProviderConfig::agy(),
                IoPipeWithHandleRunner {
                    state: Arc::new(AtomicU8::new(0)),
                    terminal_unconfirmed: true,
                },
                Vec::new(),
            );
            let direct_job = JobId::const_new::<11>();
            assert_eq!(
                conservative_sync.dispatch(make_job(
                    direct_job,
                    CapabilityId::const_new::<1>(),
                    vec![]
                )),
                Ok(())
            );
            assert_eq!(
                conservative_sync.poll_report(),
                Some(WorkerReport::Started { job: direct_job })
            );
            assert_eq!(conservative_sync.poll_report(), None);
            assert_eq!(conservative_sync.job_ownership(direct_job), WorkerJobOwnership::Owned);
            assert_eq!(conservative_sync.retention_state(), WorkerRetentionState::RetainingWork);
        }

        #[test]
        fn concurrent_cli_worker_retains_live_stop_handle_for_non_unconfirmed_error() {
            use std::sync::atomic::{AtomicU8, Ordering};

            use symbiote_runtime::WorkerRetentionState;

            struct IoPipeWithHandleSpawner {
                state: Arc<AtomicU8>,
            }

            impl ProcessSpawner for IoPipeWithHandleSpawner {
                type Handle = GatedUnconfirmedHandle;

                fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                    Err(ProcessError::IoFailed("pipe".to_owned()))
                }

                fn spawn_with_stop_handle(
                    &mut self,
                    _spec: &CommandSpec,
                    _timeout: Option<CliTimeoutSecs>,
                    _budget_ms: Option<u64>,
                ) -> Result<Self::Handle, crate::runner::ProcessFailure> {
                    Err(crate::runner::ProcessFailure::with_unconfirmed_stop(
                        ProcessError::IoFailed("pipe".to_owned()),
                        crate::runner::BoxedSpawnedProcess::new(Box::new(GatedUnconfirmedHandle(
                            Arc::clone(&self.state),
                        ))),
                    ))
                }
            }

            let conc_state = Arc::new(AtomicU8::new(0));
            let mut conc_port = ConcurrentCliWorkerPort::new(
                CliProviderConfig::agy(),
                IoPipeWithHandleSpawner { state: Arc::clone(&conc_state) },
                Vec::new(),
            );
            let conc_job = JobId::const_new::<12>();
            assert_eq!(
                conc_port.dispatch(make_job(conc_job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(conc_port.poll_report(), Some(WorkerReport::Started { job: conc_job }));
            assert_eq!(conc_port.in_flight_count(), 1);
            assert_eq!(conc_port.job_ownership(conc_job), WorkerJobOwnership::Owned);
            assert_eq!(conc_port.retention_state(), WorkerRetentionState::RetainingWork);
            assert_eq!(conc_port.poll_report(), None);
            conc_state.store(2, Ordering::Release);
            assert_eq!(
                conc_port.poll_report(),
                Some(WorkerReport::Failed { job: conc_job, reason: FailureKind::CapabilityError })
            );
            assert_eq!(conc_port.in_flight_count(), 0);
            assert_eq!(conc_port.retention_state(), WorkerRetentionState::Clean);
        }

        #[test]
        fn concurrent_cli_worker_retains_capacity_on_threaded_unconfirmed_without_handle() {
            use std::sync::mpsc;

            use symbiote_runtime::WorkerRetentionState;

            #[derive(Clone)]
            struct WorkerDropSignal(Option<mpsc::SyncSender<()>>);

            impl Drop for WorkerDropSignal {
                fn drop(&mut self) {
                    if let Some(tx) = self.0.take() {
                        let _ = tx.send(());
                    }
                }
            }

            #[derive(Clone)]
            struct DropSignalingUnconfirmedRunner {
                worker_done_tx: Option<mpsc::SyncSender<()>>,
                _drop_signal: WorkerDropSignal,
            }

            impl ProcessRunner for DropSignalingUnconfirmedRunner {
                fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    Err(ProcessError::UnconfirmedTermination("no stop handle".to_owned()))
                }

                fn prepare_threaded(&mut self, _spec: &CommandSpec) -> Self {
                    Self {
                        worker_done_tx: None,
                        _drop_signal: WorkerDropSignal(self.worker_done_tx.take()),
                    }
                }
            }

            let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
            let runner = DropSignalingUnconfirmedRunner {
                worker_done_tx: Some(done_tx),
                _drop_signal: WorkerDropSignal(None),
            };
            let mut port =
                ConcurrentCliWorkerPort::from_runner(CliProviderConfig::agy(), runner, Vec::new());
            let job = JobId::const_new::<7>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));

            // Wait deterministically until the background worker has sent the outcome and exited.
            assert_eq!(done_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
            assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
            assert_eq!(port.in_flight_count(), 1);

            port.send_cancel(job);
            assert_eq!(port.poll_report(), None);
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
            assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
            assert_eq!(port.in_flight_count(), 1);
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum ClockReadKind {
            Mono,
            Epoch,
        }

        struct ScriptedClock {
            steps: Mutex<VecDeque<(ClockReadKind, u64)>>,
            transcript: Mutex<Vec<ClockReadKind>>,
        }

        impl ScriptedClock {
            fn new(steps: impl IntoIterator<Item = (ClockReadKind, u64)>) -> Self {
                Self {
                    steps: Mutex::new(steps.into_iter().collect()),
                    transcript: Mutex::new(Vec::new()),
                }
            }

            fn next_value(&self, expected: ClockReadKind) -> u64 {
                if let Ok(mut log) = self.transcript.lock() {
                    log.push(expected);
                }
                self.steps
                    .lock()
                    .ok()
                    .and_then(|mut q| {
                        let (kind, value) = q.front().copied()?;
                        if kind != expected {
                            return None;
                        }
                        if q.len() > 1 {
                            let _ = q.pop_front();
                        }
                        Some(value)
                    })
                    .unwrap_or(0)
            }

            fn transcript(&self) -> Vec<ClockReadKind> {
                self.transcript.lock().map_or_default(|log| log.clone())
            }
        }

        impl ClockPort for ScriptedClock {
            fn now(&self) -> MonotonicInstant {
                MonotonicInstant::from_millis(self.next_value(ClockReadKind::Mono))
            }

            fn now_epoch_millis(&self) -> symbiote_runtime::EpochMillis {
                symbiote_runtime::EpochMillis::from_millis(self.next_value(ClockReadKind::Epoch))
            }

            fn sleep(&self, _duration: Duration) {}
        }

        #[test]
        fn concurrent_cli_worker_rejects_result_after_durable_deadline_and_anchors_monotonic_first()
        {
            use std::sync::atomic::{AtomicBool, Ordering};

            use symbiote_runtime::EpochMillis;

            let valid_output = ProcessOutput::new(
                ProcessExit::SUCCESS,
                serde_json::json!({
                    "status": "SUCCESS",
                    "conversation_id": "conv-durable",
                    "structured_output": { "outcome": 1, "context_delta": ["late"] }
                })
                .to_string(),
                String::new(),
            );

            // Case 1 (Pass 41 table): durable=1000, dispatch mono=800 then epoch=800,
            // poll mono=950 then epoch=1050 -> MUST reject as TimedOut even though mono < 1000.
            let clock1 = Arc::new(ScriptedClock::new([
                (ClockReadKind::Mono, 800),
                (ClockReadKind::Epoch, 800),
                (ClockReadKind::Mono, 950),
                (ClockReadKind::Epoch, 1_050),
            ]));
            let killed1 = Arc::new(AtomicBool::new(false));
            let mut spawner1 = ScriptedSpawner::default();
            spawner1.next.push_back(Ok(ScriptedHandle::new(
                Some(Ok(valid_output.clone())),
                Arc::clone(&killed1),
            )));
            let mut port1 = ConcurrentCliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<5>()),
                spawner1,
                Arc::clone(&clock1),
                Vec::new(),
            );
            let mut job1 =
                make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
            job1.deadline_epoch_ms = Some(EpochMillis::from_millis(1_000));
            assert_eq!(port1.dispatch(job1), Ok(()));
            assert_eq!(
                port1.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<1>() })
            );
            assert_eq!(
                port1.poll_report(),
                Some(WorkerReport::Failed {
                    job: JobId::const_new::<1>(),
                    reason: FailureKind::TimedOut,
                })
            );
            assert!(killed1.load(Ordering::Acquire));
            assert_eq!(
                clock1.transcript(),
                vec![
                    ClockReadKind::Mono,
                    ClockReadKind::Epoch,
                    ClockReadKind::Mono,
                    ClockReadKind::Epoch,
                ]
            );

            // Case 2: Preemption between monotonic anchor (800) and epoch sample (950) with
            // durable=1000 anchors live_deadline=850 (800 + 50), so poll at mono=900
            // rejects immediately on the monotonic deadline and proves monotonic-before-epoch order.
            let clock2 = Arc::new(ScriptedClock::new([
                (ClockReadKind::Mono, 800),
                (ClockReadKind::Epoch, 950),
                (ClockReadKind::Mono, 900),
            ]));
            let killed2 = Arc::new(AtomicBool::new(false));
            let mut spawner2 = ScriptedSpawner::default();
            spawner2
                .next
                .push_back(Ok(ScriptedHandle::new(Some(Ok(valid_output)), Arc::clone(&killed2))));
            let mut port2 = ConcurrentCliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<5>()),
                spawner2,
                Arc::clone(&clock2),
                Vec::new(),
            );
            let mut job2 =
                make_job(JobId::const_new::<2>(), CapabilityId::const_new::<1>(), vec![]);
            job2.deadline_epoch_ms = Some(EpochMillis::from_millis(1_000));
            assert_eq!(port2.dispatch(job2), Ok(()));
            assert_eq!(
                port2.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<2>() })
            );
            assert_eq!(
                port2.poll_report(),
                Some(WorkerReport::Failed {
                    job: JobId::const_new::<2>(),
                    reason: FailureKind::TimedOut,
                })
            );
            assert!(killed2.load(Ordering::Acquire));
            assert_eq!(
                clock2.transcript(),
                vec![ClockReadKind::Mono, ClockReadKind::Epoch, ClockReadKind::Mono]
            );
        }

        #[test]
        fn cancel_retry_succeeding_past_deadline_reports_timed_out_consistently() {
            struct RetryKillHandle {
                kills: VecDeque<Result<(), ProcessError>>,
            }

            impl SpawnedProcess for RetryKillHandle {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    Ok(None)
                }

                fn kill(&mut self) -> Result<(), ProcessError> {
                    self.kills.pop_front().unwrap_or(Ok(()))
                }
            }

            struct RetryKillSpawner(VecDeque<RetryKillHandle>);

            impl ProcessSpawner for RetryKillSpawner {
                type Handle = RetryKillHandle;

                fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                    self.0.pop_front().ok_or(ProcessError::NoScriptedResponse)
                }
            }

            // Case 1: poll_stopping retry succeeds at 1,001 ms (deadline 1,000 ms) -> TimedOut.
            let clock1 = Arc::new(ManualClock::new());
            let mut port1 = ConcurrentCliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<1>()),
                RetryKillSpawner(VecDeque::from([RetryKillHandle {
                    kills: VecDeque::from([
                        Err(ProcessError::IoFailed("EPERM".to_owned())),
                        Ok(()),
                    ]),
                }])),
                Arc::clone(&clock1),
                Vec::new(),
            );
            let job1 = JobId::const_new::<1>();
            assert_eq!(
                port1.dispatch(make_job(job1, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port1.poll_report(), Some(WorkerReport::Started { job: job1 }));
            assert_eq!(clock1.advance_millis(999), MonotonicInstant::from_millis(999));
            port1.send_cancel(job1);
            assert_eq!(clock1.advance_millis(2), MonotonicInstant::from_millis(1_001));
            assert_eq!(
                port1.poll_report(),
                Some(WorkerReport::Failed { job: job1, reason: FailureKind::TimedOut })
            );
            assert_eq!(port1.poll_report(), None);

            // Case 2: send_cancel retry succeeds at 1,001 ms (deadline 1,000 ms) -> TimedOut.
            let clock2 = Arc::new(ManualClock::new());
            let mut port2 = ConcurrentCliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<1>()),
                RetryKillSpawner(VecDeque::from([RetryKillHandle {
                    kills: VecDeque::from([
                        Err(ProcessError::IoFailed("EPERM".to_owned())),
                        Ok(()),
                    ]),
                }])),
                Arc::clone(&clock2),
                Vec::new(),
            );
            let job2 = JobId::const_new::<2>();
            assert_eq!(
                port2.dispatch(make_job(job2, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port2.poll_report(), Some(WorkerReport::Started { job: job2 }));
            assert_eq!(clock2.advance_millis(999), MonotonicInstant::from_millis(999));
            port2.send_cancel(job2);
            assert_eq!(clock2.advance_millis(2), MonotonicInstant::from_millis(1_001));
            port2.send_cancel(job2);
            assert_eq!(
                port2.poll_report(),
                Some(WorkerReport::Failed { job: job2, reason: FailureKind::TimedOut })
            );
            assert_eq!(port2.poll_report(), None);
        }

        #[test]
        fn queued_sync_cli_job_preserves_dispatched_route_across_router_mutation() {
            use symbiote_runtime::{EpochMillis, JobDeadlineTarget};

            use crate::routing::{
                CapabilityTaskRouter, CliTaskRoute, SyntheticOutcome, TaskRoute, TaskRouteKey,
            };

            let origin = EpochMillis::from_millis(1_700_000_000_000);
            let clock = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, origin));
            let key_syn = TaskRouteKey::new(
                ROOT_SCOPE_ID,
                TransitionId::const_new::<1>(),
                CapabilityId::const_new::<1>(),
            );
            let key_cli = TaskRouteKey::new(
                ROOT_SCOPE_ID,
                TransitionId::const_new::<2>(),
                CapabilityId::const_new::<2>(),
            );
            let syn_outcome = SyntheticOutcome::new(
                GuardTag::const_new::<7>(),
                Context::try_new(vec!["syn-ok".to_owned()]).unwrap_or_default(),
            );
            let mut router = CapabilityTaskRouter::new();
            drop(router.insert(key_syn, TaskRoute::Synthetic(syn_outcome.clone())));
            drop(router.insert(key_cli, TaskRoute::Cli(CliTaskRoute::new(None, None))));

            let mut port = CliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<2>()),
                FakeProcessRunner::new(),
                Arc::clone(&clock),
                Vec::new(),
            )
            .with_task_router(router);

            let syn_deadline = port.next_job_deadline(JobDeadlineTarget {
                scope: key_syn.scope(),
                transition: key_syn.transition(),
                capability: key_syn.capability(),
            });
            assert_eq!(syn_deadline, None);
            let mut job_syn =
                make_job(JobId::const_new::<1>(), CapabilityId::const_new::<1>(), vec![]);
            job_syn.transition = TransitionId::const_new::<1>();
            job_syn.deadline_epoch_ms = syn_deadline;
            assert_eq!(port.dispatch(job_syn), Ok(()));

            let cli_deadline = port.next_job_deadline(JobDeadlineTarget {
                scope: key_cli.scope(),
                transition: key_cli.transition(),
                capability: key_cli.capability(),
            });
            assert_eq!(cli_deadline, Some(origin.saturating_add_millis(2_000)));
            let mut job_cli =
                make_job(JobId::const_new::<2>(), CapabilityId::const_new::<2>(), vec![]);
            job_cli.transition = TransitionId::const_new::<2>();
            job_cli.deadline_epoch_ms = cli_deadline;
            assert_eq!(port.dispatch(job_cli), Ok(()));

            // Swap both routes after dispatch and advance past the CLI deadline.
            drop(
                port.task_router_mut()
                    .insert(key_syn, TaskRoute::Cli(CliTaskRoute::new(None, None))),
            );
            drop(port.task_router_mut().insert(key_cli, TaskRoute::Synthetic(syn_outcome)));
            assert_eq!(clock.advance_millis(3_000), MonotonicInstant::from_millis(3_000));

            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<1>() })
            );
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Started { job: JobId::const_new::<2>() })
            );
            // Job 1 still resolves synthetically without invoking the runner.
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Succeeded {
                    job: JobId::const_new::<1>(),
                    outcome: GuardTag::const_new::<7>(),
                    context_delta: vec!["syn-ok".to_owned()],
                    expansion: None,
                })
            );
            // Job 2 still executes as its originally dispatched CLI route and times out.
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed {
                    job: JobId::const_new::<2>(),
                    reason: FailureKind::TimedOut,
                })
            );
            assert_eq!(port.runner().recorded(), []);
        }

        #[test]
        fn cancelled_cli_job_exiting_with_output_past_deadline_reports_timed_out() {
            use crate::runner::ProcessStopStatus;

            struct LateExitOnStopHandle {
                output: Option<ProcessOutput>,
            }

            impl SpawnedProcess for LateExitOnStopHandle {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    Ok(None)
                }

                fn kill(&mut self) -> Result<(), ProcessError> {
                    Err(ProcessError::IoFailed("EPERM".to_owned()))
                }

                fn poll_stop_status(&mut self) -> ProcessStopStatus {
                    self.output.take().map_or(
                        ProcessStopStatus::StillRunning,
                        ProcessStopStatus::confirmed_with_output,
                    )
                }
            }

            struct LateExitOnStopSpawner(Option<LateExitOnStopHandle>);

            impl ProcessSpawner for LateExitOnStopSpawner {
                type Handle = LateExitOnStopHandle;

                fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                    self.0.take().ok_or(ProcessError::NoScriptedResponse)
                }
            }

            let clock = Arc::new(ManualClock::new());
            let mut port = ConcurrentCliWorkerPort::with_clock(
                CliProviderConfig::agy().with_timeout_secs(CliTimeoutSecs::const_new::<1>()),
                LateExitOnStopSpawner(Some(LateExitOnStopHandle {
                    output: Some(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        r#"{"status":"SUCCESS","conversation_id":"c1","structured_output":{"outcome":1,"context_delta":[]}}"#,
                        String::new(),
                    )),
                })),
                Arc::clone(&clock),
                Vec::new(),
            );
            let job = JobId::const_new::<1>();
            assert_eq!(
                port.dispatch(make_job(job, CapabilityId::const_new::<1>(), vec![])),
                Ok(())
            );
            assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
            assert_eq!(clock.advance_millis(500), MonotonicInstant::from_millis(500));
            port.send_cancel(job);
            assert_eq!(clock.advance_millis(600), MonotonicInstant::from_millis(1_100));
            assert_eq!(
                port.poll_report(),
                Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
            );
            assert_eq!(port.poll_report(), None);
        }
    }
}

#[cfg(test)]
mod proptests {
    use core::str::FromStr;

    use proptest::prelude::*;
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID, ScopeInstanceId};
    use symbiote_petri::{GuardTag, TransitionId};
    use symbiote_runtime::{DispatchedJob, WorkerJobOwnership, WorkerPort, WorkerReport};

    use super::{
        CliFailureClass, CliFailureDiagnostic, CliFailureSummary, CliWorkerPort,
        ConcurrentCliWorkerPort,
    };
    use crate::provider::CliProviderConfig;
    use crate::routing::{
        CapabilityTaskRouter, CliTaskRoute, SyntheticOutcome, TaskRoute, TaskRouteKey,
    };
    use crate::runner::{ExitCode, FakeProcessRunner, ProcessExit, ProcessOutput, WorkingDir};

    mod cli_failure_class {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_every_member_and_maps_to_non_empty_default_summary(
                idx in 0usize..CliFailureClass::members().len(),
            ) {
                let class = CliFailureClass::members()[idx];
                prop_assert_eq!(CliFailureClass::parse(class.as_str()), Ok(class));
                prop_assert_eq!(CliFailureClass::verus_from_index(idx), Some(class));
                prop_assert!(!class.default_summary().is_empty());
                prop_assert!(!class.default_summary().contains('\n'));
                let exit = (class == CliFailureClass::ProcessExit)
                    .then_some(ProcessExit::Signaled);
                let diag = CliFailureDiagnostic::try_new(class, exit, None);
                prop_assert!(diag.is_ok());
                if let Ok(diag) = diag {
                    prop_assert_eq!(diag.class(), class);
                    prop_assert_eq!(diag.reason(), class.failure_kind());
                    prop_assert_eq!(diag.summary(), class.default_summary());
                }
            }
        }
    }

    mod cli_failure_diagnostic {
        use super::*;

        proptest! {
            #[test]
            fn enforces_exit_invariant_and_preserves_valid_diagnostics(
                idx in 0usize..CliFailureClass::members().len(),
                raw_code in prop::option::of(0u8..=255),
                raw_detail in prop::option::of("[a-zA-Z0-9 _.:/-]{1,64}"),
            ) {
                let class = CliFailureClass::members()[idx];
                let exit = raw_code.map(ExitCode::new).map(ProcessExit::Exited);
                let detail = raw_detail.and_then(|s| CliFailureSummary::try_new(s).ok());
                let res = CliFailureDiagnostic::try_new(class, exit, detail.clone());
                let expected_ok = match class {
                    CliFailureClass::ProcessExit => exit.is_some_and(|e| !e.is_success()),
                    _ => exit.is_none(),
                };
                prop_assert_eq!(res.is_ok(), expected_ok);
                if let Ok(diag) = res {
                    prop_assert_eq!(diag.class(), class);
                    prop_assert_eq!(diag.reason(), class.failure_kind());
                    prop_assert_eq!(diag.exit(), exit);
                    prop_assert_eq!(diag.detail(), detail.as_ref());
                    let expected_summary =
                        detail.as_ref().map_or(class.default_summary(), CliFailureSummary::as_str);
                    prop_assert_eq!(diag.summary(), expected_summary);
                }
            }
        }
    }

    mod cli_failure_summary {
        use super::*;

        fn valid_summary_text() -> impl Strategy<Value = String> {
            "[a-zA-Z0-9_.:/-]([a-zA-Z0-9 _.:/-]{0,62}[a-zA-Z0-9_.:/-])?"
        }

        mod try_new {
            use super::*;

            proptest! {
                #[test]
                fn trims_ascii_padding_and_rejects_control_or_empty_inputs(
                    core_text in valid_summary_text(),
                    left_pad in "[ \t]{0,4}",
                    right_pad in "[ \t]{0,4}",
                    bad_ctrl in prop::sample::select(vec!['\n', '\r', '\0']),
                ) {
                    let padded = format!("{left_pad}{core_text}{right_pad}");
                    let expected = padded.trim_ascii().to_owned();
                    let parsed = CliFailureSummary::try_new(padded);
                    prop_assert_eq!(
                        parsed.as_ref().map(CliFailureSummary::as_str),
                        Ok(expected.as_str())
                    );
                    let blank = format!("{left_pad}{right_pad}");
                    let with_ctrl = format!("{core_text}{bad_ctrl}x");
                    prop_assert!(CliFailureSummary::try_new(blank).is_err());
                    prop_assert!(CliFailureSummary::try_new(with_ctrl).is_err());
                }
            }
        }

        mod as_str {
            use super::*;

            proptest! {
                #[test]
                fn matches_trimmed_input(
                    core_text in valid_summary_text(),
                    pad in "[ ]{0,3}",
                ) {
                    let raw = format!("{pad}{core_text}{pad}");
                    let expected = raw.trim_ascii().to_owned();
                    let summary = CliFailureSummary::try_new(raw);
                    prop_assert_eq!(
                        summary.as_ref().map(CliFailureSummary::as_str),
                        Ok(expected.as_str())
                    );
                }
            }
        }

        mod as_inner {
            use super::*;

            proptest! {
                #[test]
                fn borrows_same_string_as_as_str(core_text in valid_summary_text()) {
                    let summary = CliFailureSummary::try_new(core_text.clone());
                    prop_assert_eq!(
                        summary.as_ref().map(|item| item.as_inner().as_str()),
                        Ok(core_text.as_str())
                    );
                }
            }
        }

        mod into_inner {
            use super::*;

            proptest! {
                #[test]
                fn yields_trimmed_owned_string(
                    core_text in valid_summary_text(),
                    pad in "[ ]{0,3}",
                ) {
                    let raw = format!("{pad}{core_text}{pad}");
                    let expected = raw.trim_ascii().to_owned();
                    let summary = CliFailureSummary::try_new(raw);
                    prop_assert_eq!(summary.map(CliFailureSummary::into_inner), Ok(expected));
                }
            }
        }

        mod as_ref {
            use super::*;

            mod str {
                use super::*;

                proptest! {
                    #[test]
                    fn agrees_with_as_str(core_text in valid_summary_text()) {
                        let summary = CliFailureSummary::try_new(core_text.clone());
                        prop_assert_eq!(
                            summary.as_ref().map(AsRef::as_ref),
                            Ok(core_text.as_str())
                        );
                    }
                }
            }
        }

        mod core {
            use super::*;

            mod str {
                use super::*;

                mod from_str {
                    use super::*;

                    proptest! {
                        #[test]
                        fn agrees_with_try_new(
                            raw in "[a-zA-Z0-9 _.:/\\r\\n-]{0,32}",
                        ) {
                            prop_assert_eq!(
                                CliFailureSummary::from_str(&raw),
                                CliFailureSummary::try_new(raw.clone())
                            );
                        }
                    }
                }
            }

            mod fmt {
                use super::*;

                mod display {
                    use super::*;

                    mod fmt {
                        use super::*;

                        proptest! {
                            #[test]
                            fn formats_identically_to_as_str(
                                core_text in valid_summary_text(),
                                pad in "[ ]{0,3}",
                            ) {
                                let raw = format!("{pad}{core_text}{pad}");
                                let expected = raw.trim_ascii().to_owned();
                                let summary = CliFailureSummary::try_new(raw);
                                prop_assert_eq!(
                                    summary.as_ref().map(ToString::to_string),
                                    Ok(expected)
                                );
                            }
                        }
                    }
                }
            }
        }

        mod try_from {
            use super::*;

            mod str {
                use super::*;

                proptest! {
                    #[test]
                    fn agrees_with_try_new_for_str(
                        raw in "[a-zA-Z0-9 _.:/\\r\\n-]{0,32}",
                    ) {
                        let expected = CliFailureSummary::try_new(raw.clone());
                        prop_assert_eq!(CliFailureSummary::try_from(raw.as_str()), expected);
                    }
                }
            }

            mod string {
                use super::*;

                proptest! {
                    #[test]
                    fn agrees_with_try_new_for_string(
                        raw in "[a-zA-Z0-9 _.:/\\r\\n-]{0,32}",
                    ) {
                        let expected = CliFailureSummary::try_new(raw.clone());
                        prop_assert_eq!(CliFailureSummary::try_from(raw), expected);
                    }
                }
            }
        }
    }

    mod cli_worker_port {
        use super::*;

        proptest! {
            #[test]
            fn valid_outcomes_succeed_and_invalid_outcomes_fail_validation(
                raw_outcome in any::<u16>(),
                use_codex in any::<bool>(),
            ) {
                let valid = (1..=1024).contains(&raw_outcome);
                let inner_json = format!("{{\"outcome\":{raw_outcome},\"context_delta\":[\"p\"]}}");
                let (cfg, stdout) = if use_codex {
                    let event = serde_json::json!({
                        "type": "item.completed",
                        "item": { "type": "agent_message", "text": inner_json }
                    });
                    (CliProviderConfig::codex(), event.to_string())
                } else {
                    let receipt = serde_json::json!({
                        "status": "SUCCESS",
                        "response": inner_json
                    });
                    (CliProviderConfig::agy(), receipt.to_string())
                };

                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(stdout);
                let mut port = CliWorkerPort::new(cfg, runner, Vec::new());

                let job_id = JobId::const_new::<1>();
                let job = DispatchedJob {
                    job_id,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                    deadline_epoch_ms: None,
                };
                prop_assert_eq!(port.dispatch(job), Ok(()));
                prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));

                let second = port.poll_report();
                if valid {
                    let matched = matches!(
                        second,
                        Some(WorkerReport::Succeeded { outcome, .. })
                            if outcome.into_inner() == raw_outcome
                    );
                    prop_assert!(matched);
                } else {
                    prop_assert_eq!(
                        second,
                        Some(WorkerReport::Failed {
                            job: job_id,
                            reason: FailureKind::ValidationRejected,
                        })
                    );
                }
            }

            #[test]
            fn nonzero_exit_always_maps_to_capability_error(raw_code in 1u8..=255) {
                let code = ExitCode::new(raw_code);
                let mut runner = FakeProcessRunner::new();
                runner.push_output(ProcessOutput::new(
                    ProcessExit::Exited(code),
                    r#"{"outcome":1,"context_delta":[]}"#,
                    "nonzero",
                ));
                let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());
                let job_id = JobId::const_new::<2>();
                let job = DispatchedJob {
                    job_id,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                    deadline_epoch_ms: None,
                };
                prop_assert_eq!(port.dispatch(job), Ok(()));
                prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                prop_assert_eq!(
                    port.poll_report(),
                    Some(WorkerReport::Failed {
                        job: job_id,
                        reason: FailureKind::CapabilityError,
                    })
                );
                let diag = port.failure_diagnostic(job_id);
                prop_assert_eq!(
                    diag.map(CliFailureDiagnostic::class),
                    Some(CliFailureClass::ProcessExit)
                );
                prop_assert_eq!(
                    diag.and_then(CliFailureDiagnostic::exit),
                    Some(ProcessExit::Exited(code))
                );
                let expected_summary = format!("exit code {raw_code}");
                prop_assert_eq!(
                    diag.map(CliFailureDiagnostic::summary),
                    Some(expected_summary.as_str())
                );
            }

            #[test]
            fn durable_poll_redelivers_until_acknowledged_for_any_job_id(
                raw_job in 1u64..=10_000,
                use_concurrent in any::<bool>(),
            ) {
                if let Ok(job_id) = JobId::try_new(raw_job) {
                    let mut runner = FakeProcessRunner::new();
                    runner.push_stdout(
                        r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"p\"]}"}"#,
                    );
                    let job = DispatchedJob {
                        job_id,
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(
                            CapabilityId::const_new::<1>(),
                            Context::empty(),
                        ),
                        deadline_epoch_ms: None,
                    };
                    if use_concurrent {
                        let mut port = ConcurrentCliWorkerPort::from_runner(
                            CliProviderConfig::agy(),
                            runner,
                            Vec::new(),
                        );
                        prop_assert_eq!(port.dispatch(job), Ok(()));
                        prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                        let first = port.poll_durable_report();
                        prop_assert_eq!(first.clone(), Some(WorkerReport::Started { job: job_id }));
                        prop_assert_eq!(port.poll_durable_report(), first);
                        port.acknowledge_report(job_id);
                        let terminal = loop {
                            if let Some(report) = port.poll_durable_report() {
                                break report;
                            }
                            std::thread::yield_now();
                        };
                        prop_assert_eq!(port.poll_durable_report(), Some(terminal));
                        prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                        port.acknowledge_report(job_id);
                        prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Unknown);
                    } else {
                        let mut port =
                            CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new());
                        prop_assert_eq!(port.dispatch(job), Ok(()));
                        prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                        let first = port.poll_durable_report();
                        prop_assert_eq!(first.clone(), Some(WorkerReport::Started { job: job_id }));
                        prop_assert_eq!(port.poll_durable_report(), first);
                        port.acknowledge_report(job_id);
                        let terminal = port.poll_durable_report();
                        prop_assert!(terminal.is_some());
                        prop_assert_eq!(port.poll_durable_report(), terminal);
                        prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                        port.acknowledge_report(job_id);
                        prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Unknown);
                    }
                }
            }

            #[test]
            fn root_routes_never_hijack_non_root_scopes_or_mismatched_transitions(
                scope_raw in 1u64..=6,
                tr_raw in 1u16..=6,
                use_concurrent in any::<bool>(),
            ) {
                if let (Ok(scope), Ok(transition), Ok(worktree_dir)) = (
                    ScopeInstanceId::try_new(scope_raw),
                    TransitionId::try_new(tr_raw),
                    WorkingDir::try_new("/workspace/root-wt".to_owned()),
                ) {
                    let cap_syn = CapabilityId::const_new::<1>();
                    let cap_cli = CapabilityId::const_new::<2>();
                    let mut router = CapabilityTaskRouter::new();
                    drop(router.insert(
                        TaskRouteKey::root(TransitionId::const_new::<1>(), cap_syn),
                        TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<9>())),
                    ));
                    drop(router.insert(
                        TaskRouteKey::root(TransitionId::const_new::<2>(), cap_cli),
                        TaskRoute::Cli(CliTaskRoute::with_working_dir(worktree_dir.clone())),
                    ));

                    let mut runner = FakeProcessRunner::new();
                    runner.push_stdout(
                        r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"cli\"]}"}"#,
                    );
                    runner.push_stdout(
                        r#"{"status":"SUCCESS","response":"{\"outcome\":1,\"context_delta\":[\"cli\"]}"}"#,
                    );

                    let syn_job = DispatchedJob {
                        job_id: JobId::const_new::<1>(),
                        scope,
                        transition,
                        input: EffectiveInput::new(cap_syn, Context::empty()),
                        deadline_epoch_ms: None,
                    };
                    let cli_job = DispatchedJob {
                        job_id: JobId::const_new::<2>(),
                        scope,
                        transition,
                        input: EffectiveInput::new(cap_cli, Context::empty()),
                        deadline_epoch_ms: None,
                    };
                    let matches_syn = scope == ROOT_SCOPE_ID && transition == TransitionId::const_new::<1>();
                    let matches_cli = scope == ROOT_SCOPE_ID && transition == TransitionId::const_new::<2>();

                    if use_concurrent {
                        let mut port = ConcurrentCliWorkerPort::from_runner(
                            CliProviderConfig::agy(),
                            runner,
                            Vec::new(),
                        )
                        .with_task_router(router);
                        prop_assert_eq!(port.dispatch(syn_job), Ok(()));
                        drop(port.poll_report());
                        let syn_rep = loop {
                            if let Some(rep) = port.poll_report() {
                                break rep;
                            }
                            std::thread::yield_now();
                        };
                        let expected_syn_outcome = if matches_syn {
                            GuardTag::const_new::<9>()
                        } else {
                            GuardTag::const_new::<1>()
                        };
                        let matched = matches!(
                            syn_rep,
                            WorkerReport::Succeeded { outcome, .. } if outcome == expected_syn_outcome
                        );
                        prop_assert!(matched);

                        prop_assert_eq!(port.dispatch(cli_job), Ok(()));
                        drop(port.poll_report());
                        let _cli_rep = loop {
                            if let Some(rep) = port.poll_report() {
                                break rep;
                            }
                            std::thread::yield_now();
                        };
                        let recorded = port.spawner().runner().recorded();
                        let expected_calls = if matches_syn { 1 } else { 2 };
                        prop_assert_eq!(recorded.len(), expected_calls);
                        let last_dir = recorded.last().and_then(|s| s.working_dir.clone());
                        prop_assert_eq!(last_dir, matches_cli.then_some(worktree_dir));
                    } else {
                        let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, Vec::new())
                            .with_task_router(router);
                        prop_assert_eq!(port.dispatch(syn_job), Ok(()));
                        drop(port.poll_report());
                        let syn_rep = port.poll_report();
                        let expected_syn_outcome = if matches_syn {
                            GuardTag::const_new::<9>()
                        } else {
                            GuardTag::const_new::<1>()
                        };
                        let matched = matches!(
                            syn_rep,
                            Some(WorkerReport::Succeeded { outcome, .. }) if outcome == expected_syn_outcome
                        );
                        prop_assert!(matched);

                        prop_assert_eq!(port.dispatch(cli_job), Ok(()));
                        drop(port.poll_report());
                        drop(port.poll_report());
                        let recorded = port.runner().recorded();
                        let expected_calls = if matches_syn { 1 } else { 2 };
                        prop_assert_eq!(recorded.len(), expected_calls);
                        let last_dir = recorded.last().and_then(|s| s.working_dir.clone());
                        prop_assert_eq!(last_dir, matches_cli.then_some(worktree_dir));
                    }
                }
            }

            #[test]
            fn both_ports_enforce_write_once_session_binding(
                sid_a_raw in 1u64..=10_000,
                sid_b_raw in 1u64..=10_000,
                digest_a in any::<u128>(),
                digest_b in any::<u128>(),
                use_concurrent in any::<bool>(),
            ) {
                if let (Ok(sid_a), Ok(sid_b)) = (
                    symbiote_kernel::SessionId::try_new(sid_a_raw),
                    symbiote_kernel::SessionId::try_new(sid_b_raw),
                ) {
                    let b_a = symbiote_runtime::SessionBinding::new(
                        sid_a,
                        symbiote_runtime::SessionOriginDigest::from_u128(digest_a),
                    );
                    let b_b = symbiote_runtime::SessionBinding::new(
                        sid_b,
                        symbiote_runtime::SessionOriginDigest::from_u128(digest_b),
                    );
                    if use_concurrent {
                        let mut port = ConcurrentCliWorkerPort::from_runner(
                            CliProviderConfig::agy(),
                            FakeProcessRunner::new(),
                            Vec::new(),
                        );
                        prop_assert_eq!(port.session_binding(), None);
                        prop_assert_eq!(port.bind_session(b_a), Ok(()));
                        prop_assert_eq!(port.session_binding(), Some(b_a));
                        prop_assert_eq!(port.bind_session(b_a), Ok(()));
                        prop_assert_eq!(
                            port.bind_session(b_b),
                            if b_a == b_b {
                                Ok(())
                            } else {
                                Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
                            }
                        );
                        prop_assert_eq!(port.session_binding(), Some(b_a));
                    } else {
                        let mut port = CliWorkerPort::new(
                            CliProviderConfig::agy(),
                            FakeProcessRunner::new(),
                            Vec::new(),
                        );
                        prop_assert_eq!(port.session_binding(), None);
                        prop_assert_eq!(port.bind_session(b_a), Ok(()));
                        prop_assert_eq!(port.session_binding(), Some(b_a));
                        prop_assert_eq!(port.bind_session(b_a), Ok(()));
                        prop_assert_eq!(
                            port.bind_session(b_b),
                            if b_a == b_b {
                                Ok(())
                            } else {
                                Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
                            }
                        );
                        prop_assert_eq!(port.session_binding(), Some(b_a));
                    }
                }
            }
        }
    }

    mod concurrent_cli_worker_port {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU8, Ordering};

        use symbiote_context::{Context, EffectiveInput};
        use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
        use symbiote_petri::TransitionId;
        use symbiote_runtime::{
            DispatchedJob, WorkerJobOwnership, WorkerPort, WorkerReport, WorkerRetentionState,
        };

        use super::*;
        use crate::runner::{
            BoxedSpawnedProcess, CliTimeoutSecs, CommandSpec, ProcessError, ProcessFailure,
            ProcessOutput, ProcessRunner, ProcessSpawner, ProcessStopStatus, SpawnedProcess,
        };

        struct PropGatedHandle(Arc<AtomicU8>);

        impl SpawnedProcess for PropGatedHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(None)
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                Err(ProcessError::IoFailed("EPERM".to_owned()))
            }

            fn poll_stop_status(&mut self) -> ProcessStopStatus {
                match self.0.load(Ordering::Acquire) {
                    0 => ProcessStopStatus::StillRunning,
                    1 => ProcessStopStatus::Inconclusive,
                    _ => ProcessStopStatus::ConfirmedStopped(
                        crate::runner::ConfirmedTermination::from_reaped_group(
                            crate::runner::ContainmentTier::ProcessGroupOnly,
                            crate::runner::SessionEscapeStatus::UnverifiedProcessGroupOnly,
                        ),
                    ),
                }
            }
        }

        fn prop_process_error(kind: u8) -> (ProcessError, FailureKind) {
            match kind % 5 {
                0 => (ProcessError::IoFailed("pipe".to_owned()), FailureKind::CapabilityError),
                1 => (
                    ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<2>() },
                    FailureKind::TimedOut,
                ),
                2 => (
                    ProcessError::SpawnFailed {
                        program: "agy".to_owned(),
                        detail: "fork failed".to_owned(),
                    },
                    FailureKind::CapabilityError,
                ),
                3 => (ProcessError::NoScriptedResponse, FailureKind::CapabilityError),
                _ => (
                    ProcessError::UnconfirmedTermination("eperm".to_owned()),
                    FailureKind::CapabilityError,
                ),
            }
        }

        struct PropStopHandleRunner {
            err: ProcessError,
            state: Arc<AtomicU8>,
        }

        impl ProcessRunner for PropStopHandleRunner {
            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                Err(self.err.clone())
            }

            fn run_with_stop_handle(
                &mut self,
                _spec: &CommandSpec,
                _timeout: Option<CliTimeoutSecs>,
                _budget_ms: Option<u64>,
                _cancelled: Option<&std::sync::atomic::AtomicBool>,
            ) -> Result<Option<ProcessOutput>, ProcessFailure> {
                Err(ProcessFailure::with_unconfirmed_stop(
                    self.err.clone(),
                    BoxedSpawnedProcess::new(Box::new(PropGatedHandle(Arc::clone(&self.state)))),
                ))
            }
        }

        struct PropStopHandleSpawner {
            err: ProcessError,
            state: Arc<AtomicU8>,
        }

        impl ProcessSpawner for PropStopHandleSpawner {
            type Handle = PropGatedHandle;

            fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                Err(self.err.clone())
            }

            fn spawn_with_stop_handle(
                &mut self,
                _spec: &CommandSpec,
                _timeout: Option<CliTimeoutSecs>,
                _budget_ms: Option<u64>,
            ) -> Result<Self::Handle, ProcessFailure> {
                Err(ProcessFailure::with_unconfirmed_stop(
                    self.err.clone(),
                    BoxedSpawnedProcess::new(Box::new(PropGatedHandle(Arc::clone(&self.state)))),
                ))
            }
        }

        proptest! {
            #[test]
            fn sync_and_concurrent_ports_always_retain_live_stop_handles_across_error_variants(
                err_kind in 0u8..10,
                use_concurrent in any::<bool>(),
            ) {
                let (err, expected_reason) = prop_process_error(err_kind);
                let state = Arc::new(AtomicU8::new(0));
                let job_id = JobId::const_new::<77>();
                let job = DispatchedJob {
                    job_id,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::default()),
                    deadline_epoch_ms: None,
                };
                if use_concurrent {
                    let mut port = ConcurrentCliWorkerPort::new(
                        CliProviderConfig::agy(),
                        PropStopHandleSpawner { err, state: Arc::clone(&state) },
                        Vec::new(),
                    );
                    prop_assert_eq!(port.dispatch(job), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                    prop_assert_eq!(port.poll_report(), None);
                    prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                    prop_assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
                    state.store(1, Ordering::Release);
                    prop_assert_eq!(port.poll_report(), None);
                    state.store(2, Ordering::Release);
                    prop_assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Failed { job: job_id, reason: expected_reason })
                    );
                    prop_assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
                } else {
                    let mut port = CliWorkerPort::new(
                        CliProviderConfig::agy(),
                        PropStopHandleRunner { err, state: Arc::clone(&state) },
                        Vec::new(),
                    );
                    prop_assert_eq!(port.dispatch(job), Ok(()));
                    prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: job_id }));
                    prop_assert_eq!(port.poll_report(), None);
                    prop_assert_eq!(port.job_ownership(job_id), WorkerJobOwnership::Owned);
                    prop_assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
                    state.store(1, Ordering::Release);
                    prop_assert_eq!(port.poll_report(), None);
                    state.store(2, Ordering::Release);
                    prop_assert_eq!(
                        port.poll_report(),
                        Some(WorkerReport::Failed { job: job_id, reason: expected_reason })
                    );
                    prop_assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
                }
            }
        }
    }
}
