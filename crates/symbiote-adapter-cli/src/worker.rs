//! `WorkerPort` implementation driving local `agy` and `codex` CLIs through [`ProcessRunner`].

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use symbiote_atlas::PatternId;
use symbiote_context::Context;
use symbiote_kernel::{FailureKind, JobId};
use symbiote_provider_contract::{ParseError, PromptText, parse_provider_response};
use symbiote_runtime::{
    CancelSignal, ClockPort, DispatchedJob, EpochMillis, JobDeadlineTarget, JobReportCursor,
    JobReportSeq, JobReportSequencer, MonotonicInstant, OrderedWorkerPort, OsTempIdPort,
    ProducerProvenance, ProviderName, RecordedProducer, SequencedWorkerReport, SessionBinding,
    SteeringGuidance, SystemClock, TempIdPort, WorkerError, WorkerJobOwnership, WorkerPort,
    WorkerReport, WorkerRetentionState, WorkerSessionContextSlot, WorkerSessionError,
    verify_worker_session_binding,
};

use crate::answer_rule::{AnswerJudgement, AnswerRule, RefusedAnswer};
use crate::provider::{
    CliArg, CliGatewayError, CliProviderConfig, CliProviderKind,
    build_command_spec_with_output_schema, extract_cli_assistant_text,
};
use crate::routing::{
    CapabilityTaskRouter, CliTaskRoute, SyntheticOutcome, TaskRoute, TaskRouteKey,
    UnroutedJobPolicy, render_routed_job_prompt_for_profile,
};
use crate::run_limits::CliRunLimits;
use crate::run_verdict::{RunVerdict, StoppedRun};
use crate::runner::{
    BoxedSpawnedProcess, CliTimeoutSecs, CommandSpec, FailedProcessExit, LivenessTimeoutSecs,
    ProcessError, ProcessExit, ProcessFailure, ProcessOutput, ProcessRunner, ProcessSpawner,
    ProcessStopStatus, SpawnedProcess, ThreadedProcessSpawner, UnconfirmedRun, WorkingDir,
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
    /// Local CLI subprocess exceeded its bounded liveness inactivity timeout without progress.
    #[verin(wire = "liveness_timed_out")]
    LivenessTimedOut,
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
            Self::TimedOut | Self::LivenessTimedOut => FailureKind::TimedOut,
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
            Self::LivenessTimedOut => {
                "local CLI subprocess exceeded liveness timeout without activity"
            }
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

#[verin::domain(bytes(1..=1024), error_copy)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct BoundedSummaryText(String);

verin::verus! {
    /// Bounded single-line UTF-8 diagnostic summary describing a CLI `Job` failure (`1..=1024` bytes).
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct CliFailureSummary(BoundedSummaryText);
}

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
        let bounded = BoundedSummaryText::try_new(normalized).map_err(|err| match err {
            BoundedSummaryTextError::ByteLen { actual } => {
                CliFailureSummaryError::ByteLen { actual }
            }
        })?;
        <SingleLineSummary as verin::Predicate<str>>::check(bounded.as_str())
            .map_err(CliFailureSummaryError::SingleLine)?;
        Ok(Self(bounded))
    }
}

verin::verus! {
    #[cfg(verus_keep_ghost)]
    impl vstd::prelude::View for CliFailureSummary {
        type V = vstd::prelude::Seq<u8>;

        closed spec fn view(&self) -> vstd::prelude::Seq<u8> {
            self.0@
        }
    }

    impl CliFailureSummary {
        /// Borrow the validated single-line summary text.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                1 <= vstd::utf8::encode_utf8(out@).len()
                    && vstd::utf8::encode_utf8(out@).len() <= 1024,
        {
            proof {
                vstd::prelude::use_type_invariant(&self.0);
            }
            self.0.as_str()
        }

        /// Borrow the underlying validated [`String`].
        #[inline]
        #[must_use]
        pub fn as_inner(&self) -> (out: &String)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                1 <= vstd::utf8::encode_utf8(out@).len()
                    && vstd::utf8::encode_utf8(out@).len() <= 1024,
        {
            proof {
                vstd::prelude::use_type_invariant(&self.0);
            }
            self.0.as_inner()
        }

        /// Consume this summary and return the underlying validated [`String`].
        #[inline]
        #[must_use]
        pub fn into_inner(self) -> (out: String)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                1 <= vstd::utf8::encode_utf8(out@).len()
                    && vstd::utf8::encode_utf8(out@).len() <= 1024,
        {
            proof {
                vstd::prelude::use_type_invariant(&self.0);
            }
            self.0.into_inner()
        }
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
    LivenessTimedOut,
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
            Self::LivenessTimedOut => CliFailureClass::LivenessTimedOut,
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
            CliFailureClass::UnroutedJob
            | CliFailureClass::PromptTooLarge
            | CliFailureClass::SpawnFailed
            | CliFailureClass::PollFailed
            | CliFailureClass::ProviderError
            | CliFailureClass::EmptyOutput
            | CliFailureClass::MalformedOutput
            | CliFailureClass::MissingAssistantText
            | CliFailureClass::ValidationRejected
            | CliFailureClass::Cancelled
            | CliFailureClass::TimedOut
            | CliFailureClass::LivenessTimedOut
                if exit.is_some() =>
            {
                return Err(CliFailureDiagnosticError::UnexpectedProcessExit(class));
            }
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
            CliFailureClass::LivenessTimedOut => CliFailureKind::LivenessTimedOut,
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
    let (kind, detail) = match err {
        ProcessError::SpawnFailed { .. } => (CliFailureKind::SpawnFailed, None),
        ProcessError::TooManyOrphans => {
            (CliFailureKind::SpawnFailed, make_summary_detail(&err.to_string()))
        }
        ProcessError::TimedOut { .. } => (CliFailureKind::TimedOut, None),
        ProcessError::RunnerPanicked => {
            (CliFailureKind::PollFailed, make_summary_detail("process runner panicked"))
        }
        ProcessError::IncompleteOutput(_) => {
            (CliFailureKind::PollFailed, make_summary_detail("process output is incomplete"))
        }
        ProcessError::IoFailed(_)
        | ProcessError::UnconfirmedTermination(_)
        | ProcessError::NoScriptedResponse => (CliFailureKind::PollFailed, None),
    };
    CliFailureDiagnostic::from_kind(kind, detail)
}

/// Snapshot of live per-job execution telemetry tracked by [`ConcurrentCliWorkerPort`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WorkerProgressTelemetry {
    /// Target `JobId`.
    pub job_id: JobId,
    /// Elapsed monotonic milliseconds since dispatch.
    pub elapsed_ms: u64,
    /// Cumulative `stdout` and `stderr` bytes observed for this worker.
    pub bytes_observed: u64,
    /// Elapsed monotonic milliseconds since the last observed activity or heartbeat.
    pub idle_ms: u64,
}

#[derive(Debug, Default)]
struct CompletedTelemetryCache {
    entries: VecDeque<WorkerProgressTelemetry>,
}

impl CompletedTelemetryCache {
    const fn new() -> Self {
        Self { entries: VecDeque::new() }
    }

    fn get(&self, job: JobId) -> Option<WorkerProgressTelemetry> {
        self.entries.iter().copied().find(|entry| entry.job_id == job)
    }

    fn record(&mut self, telemetry: WorkerProgressTelemetry) {
        if let Some(pos) = self.entries.iter().position(|entry| entry.job_id == telemetry.job_id) {
            let _ = self.entries.remove(pos);
        } else if self.entries.len() >= MAX_RETAINED_FAILURE_DIAGNOSTICS {
            let _ = self.entries.pop_front();
        }
        self.entries.push_back(telemetry);
    }
}

#[derive(Debug, Default)]
struct FailureDiagnosticCache {
    entries: VecDeque<(JobId, CliFailureDiagnostic)>,
}

impl FailureDiagnosticCache {
    const fn new() -> Self {
        Self { entries: VecDeque::new() }
    }

    fn get(&self, job: JobId) -> Option<&CliFailureDiagnostic> {
        self.entries.iter().find_map(|(id, diagnostic)| (*id == job).then_some(diagnostic))
    }

    fn record(&mut self, job: JobId, diagnostic: CliFailureDiagnostic) {
        if let Some(pos) = self.entries.iter().position(|(id, _)| *id == job) {
            drop(self.entries.remove(pos));
        } else if self.entries.len() >= MAX_RETAINED_FAILURE_DIAGNOSTICS {
            drop(self.entries.pop_front());
        }
        self.entries.push_back((job, diagnostic));
    }
}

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

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_hex_nonce(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_codex_schema_dir_pid(dir_name: &str) -> Option<crate::runner::PosixPid> {
    let rest = dir_name.strip_prefix(CODEX_SCHEMA_DIR_PREFIX)?;
    let (pid_str, tail) = rest.split_once('-')?;
    if !is_ascii_digits(pid_str) {
        return None;
    }
    let valid_suffix = match tail.split_once('-') {
        // Legacy 2-part: `<pid>-<seq>`
        None => is_ascii_digits(tail),
        // Current 3-part: `<pid>-<16hex-nonce>-<seq>` or legacy 3-part: `<pid>-<seq>-<nanos>`
        Some((second, third_str)) => {
            !third_str.contains('-')
                && (is_hex_nonce(second) || is_ascii_digits(second))
                && is_ascii_digits(third_str)
        }
    };
    if !valid_suffix {
        return None;
    }
    pid_str.parse::<u32>().ok().and_then(crate::runner::PosixPid::try_from_u32)
}

#[cfg(unix)]
fn interpret_kill_zero_output(output: io::Result<std::process::Output>) -> bool {
    let Ok(out) = output else {
        return false;
    };
    if out.status.success() {
        return false;
    }
    String::from_utf8_lossy(&out.stderr).contains("No such process")
}

fn is_process_dead(pid: crate::runner::PosixPid) -> bool {
    #[cfg(unix)]
    {
        use std::process::{Command, Stdio};

        let pid_str = pid.as_u32().to_string();
        interpret_kill_zero_output(
            Command::new("/bin/kill")
                .env_clear()
                .args(["-0", "--", &pid_str])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output(),
        )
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

fn sweep_stale_schema_entries(
    entries: &mut dyn Iterator<Item = io::Result<(std::ffi::OsString, PathBuf)>>,
    current_pid: u32,
    scan_budget: usize,
    pid_dead_cache: &mut BTreeMap<crate::runner::PosixPid, bool>,
    stats: &mut SchemaSweepStats,
) -> bool {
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
                if entry_pid.as_u32() == current_pid {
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
    let mut pid_dead_cache = BTreeMap::<crate::runner::PosixPid, bool>::new();
    let Ok(mut guard) = cursor.state.lock() else {
        return stats;
    };

    if guard.as_ref().is_some_and(|active| active.base != base) {
        *guard = None;
    }

    let active = if let Some(active) = guard.as_mut() {
        active
    } else {
        let Ok(iter) = fs::read_dir(base) else {
            return stats;
        };
        guard.insert(ActiveSchemaSweep { base: base.to_path_buf(), iter })
    };

    let mut mapped = (&mut active.iter)
        .map(|entry| entry.map(|dir_entry| (dir_entry.file_name(), dir_entry.path())));
    let hit_eof = sweep_stale_schema_entries(
        &mut mapped,
        current_pid,
        MAX_STALE_SCHEMA_SWEEP_ENTRIES,
        &mut pid_dead_cache,
        &mut stats,
    );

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
    fn create_with_temp_id<T: TempIdPort>(temp_id: &T) -> io::Result<Self> {
        let schema_json = CliProviderKind::Codex.schema_profile().json_schema().to_string();
        let base = temp_id.temp_dir();
        Self::create_in_with_temp_id(&base, &schema_json, temp_id)
    }

    fn create_in_with_temp_id<T: TempIdPort>(
        base: &Path,
        schema_json: &str,
        temp_id: &T,
    ) -> io::Result<Self> {
        let pid = temp_id.owner_id().get();
        sweep_stale_schema_dirs(base, pid);
        Self::create_in_with_hooks(
            base,
            schema_json,
            temp_id,
            MAX_SCHEMA_DIR_ALLOC_ATTEMPTS,
            &mut |path| fs::canonicalize(path),
        )
    }

    fn create_in_with_hooks<T: TempIdPort>(
        base: &Path,
        schema_json: &str,
        temp_id: &T,
        max_attempts: usize,
        canonicalize_dir: &mut dyn FnMut(&Path) -> io::Result<PathBuf>,
    ) -> io::Result<Self> {
        let pid = temp_id.owner_id().get();
        for attempt in 0..max_attempts {
            let seq = temp_id.next_seq();
            let nonce = temp_id.next_nonce(u64::try_from(attempt).unwrap_or(u64::MAX));
            let dir = base.join(format!("{CODEX_SCHEMA_DIR_PREFIX}{pid}-{nonce:016x}-{seq}"));
            match fs::create_dir(&dir) {
                Ok(()) => {
                    let canonical_dir = match canonicalize_dir(&dir) {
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
        Self::write_exclusive_with_writer(dir, file, schema_json, &mut |path| {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map(|file_handle| Box::new(file_handle) as Box<dyn io::Write>)
        })
    }

    fn write_exclusive_with_writer(
        dir: PathBuf,
        file: PathBuf,
        schema_json: &str,
        open_writer: &mut dyn FnMut(&Path) -> io::Result<Box<dyn io::Write>>,
    ) -> io::Result<Self> {
        let raw_path = file.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "codex output-schema temp path is not valid UTF-8",
            )
        })?;
        let mut file_created = false;
        let write_result = (|| -> io::Result<CliArg> {
            let mut handle = open_writer(&file)?;
            file_created = true;
            handle.write_all(schema_json.as_bytes())?;
            handle.flush()?;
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

enum ResolvedCliRoute<'a> {
    Synthetic(&'a SyntheticOutcome),
    Cli(Option<&'a CliTaskRoute>),
    UnroutedFailClosed,
}

fn resolve_cli_route<'a>(
    task_router: &'a CapabilityTaskRouter,
    job: &DispatchedJob<String>,
) -> ResolvedCliRoute<'a> {
    match task_router.get_for_job(job) {
        Some(TaskRoute::Synthetic(outcome)) => ResolvedCliRoute::Synthetic(outcome),
        Some(TaskRoute::Cli(route)) => ResolvedCliRoute::Cli(Some(route)),
        None => {
            if task_router.unrouted_policy() == UnroutedJobPolicy::FailClosed {
                ResolvedCliRoute::UnroutedFailClosed
            } else {
                ResolvedCliRoute::Cli(None)
            }
        }
    }
}

/// What a `Job` will run, fixed when it is dispatched.
///
/// It holds the finished prompt, not the parts it is made of, so nothing that changes on the
/// worker after dispatch can change the prompt that is sent.
#[derive(Debug)]
enum RenderedCliJob {
    Synthetic(SyntheticOutcome),
    Prompt {
        prompt: PromptText,
        instructions: Option<PromptText>,
        working_dir: Option<WorkingDir>,
        answer_rule: AnswerRule,
    },
    Refused(CliFailureDiagnostic),
}

impl RenderedCliJob {
    const fn answer_rule(&self) -> AnswerRule {
        match self {
            Self::Prompt { answer_rule, .. } => *answer_rule,
            Self::Synthetic(_) | Self::Refused(_) => AnswerRule::AnyOutcome,
        }
    }

    /// Return the first-attempt prompt state if this job's [`AnswerRule`] can refuse an outcome.
    fn first_ask(&self) -> Option<FirstAsk> {
        match self {
            Self::Prompt {
                prompt, working_dir, answer_rule: AnswerRule::DoneOrNotDone, ..
            } => Some(FirstAsk { prompt: prompt.clone(), working_dir: working_dir.clone() }),
            Self::Prompt { answer_rule: AnswerRule::AnyOutcome, .. }
            | Self::Synthetic(_)
            | Self::Refused(_) => None,
        }
    }
}

/// First prompt state of a `Job`, consumed to build at most one correction retry.
#[derive(Debug)]
struct FirstAsk {
    prompt: PromptText,
    working_dir: Option<WorkingDir>,
}

impl FirstAsk {
    /// Build the one-time correction attempt after `refused`, or `None` if it exceeds prompt bounds.
    fn again(self, refused: &RefusedAnswer) -> Option<RenderedCliJob> {
        Some(RenderedCliJob::Prompt {
            prompt: refused.correct(&self.prompt)?,
            instructions: None,
            working_dir: self.working_dir,
            answer_rule: AnswerRule::DoneOrNotDone,
        })
    }
}

/// Provider wire format and outcome validation policy for translating process output.
#[derive(Debug, Clone, Copy)]
struct AnswerFormat {
    provider: CliProviderKind,
    rule: AnswerRule,
}

enum PreparedCliJob {
    Synthetic(SyntheticOutcome),
    Command { spec: CommandSpec, schema_file: Option<CodexSchemaTempFile> },
}

fn enqueue_completed_cli_job(
    failure_diagnostics: &mut FailureDiagnosticCache,
    completed_telemetry: &mut CompletedTelemetryCache,
    reports: &mut VecDeque<WorkerReport<String>>,
    done: CompletedCliJob,
) {
    if let Some(diag) = done.diagnostic {
        failure_diagnostics.record(done.job_id, diag);
    }
    if let Some(telemetry) = done.telemetry {
        completed_telemetry.record(telemetry);
    }
    reports.push_back(done.report);
    if let Some(follow_up) = done.follow_up {
        reports.push_back(follow_up);
    }
}

fn append_steering_guidance(mut rendered: String, steering: &[SteeringGuidance]) -> String {
    if steering.is_empty() {
        return rendered;
    }
    rendered.push_str("\n\n## Operator Steering Guidance\n");
    for entry in steering {
        rendered.push_str("- ");
        rendered.push_str(entry.as_str());
        rendered.push('\n');
    }
    rendered
}

fn render_steered_prompt(
    config: &CliProviderConfig,
    catalog_ids: &[PatternId],
    instructions: Option<&PromptText>,
    job: &DispatchedJob<String>,
    answer_rule: AnswerRule,
    steering: &[SteeringGuidance],
) -> String {
    let profile = config.provider.schema_profile();
    let mut prompt = render_routed_job_prompt_for_profile(job, catalog_ids, instructions, profile);
    answer_rule.append_to(&mut prompt);
    append_steering_guidance(prompt, steering)
}

fn render_cli_job(
    config: &CliProviderConfig,
    catalog_ids: &[PatternId],
    task_router: &CapabilityTaskRouter,
    job: &DispatchedJob<String>,
    steering: &[SteeringGuidance],
) -> RenderedCliJob {
    let refused = |kind| RenderedCliJob::Refused(CliFailureDiagnostic::from_kind(kind, None));
    let (instructions, working_dir, answer_rule) = match resolve_cli_route(task_router, job) {
        ResolvedCliRoute::Synthetic(outcome) => return RenderedCliJob::Synthetic(outcome.clone()),
        ResolvedCliRoute::Cli(Some(cli_route)) => {
            (cli_route.instructions(), cli_route.working_dir().cloned(), cli_route.answer_rule())
        }
        ResolvedCliRoute::Cli(None) => (None, None, AnswerRule::AnyOutcome),
        ResolvedCliRoute::UnroutedFailClosed => return refused(CliFailureKind::UnroutedJob),
    };
    let rendered =
        render_steered_prompt(config, catalog_ids, instructions, job, answer_rule, steering);
    PromptText::try_new(rendered).map_or_else(
        |_| refused(CliFailureKind::PromptTooLarge),
        |prompt| RenderedCliJob::Prompt {
            prompt,
            instructions: instructions.cloned(),
            working_dir,
            answer_rule,
        },
    )
}

fn prepare_cli_job(
    config: &CliProviderConfig,
    rendered: RenderedCliJob,
    create_schema: &mut dyn FnMut() -> io::Result<CodexSchemaTempFile>,
) -> Result<PreparedCliJob, CliFailureDiagnostic> {
    let (prompt, working_dir) = match rendered {
        RenderedCliJob::Synthetic(outcome) => return Ok(PreparedCliJob::Synthetic(outcome)),
        RenderedCliJob::Prompt { prompt, working_dir, .. } => (prompt, working_dir),
        RenderedCliJob::Refused(diagnostic) => return Err(diagnostic),
    };

    let schema_file = match config.provider {
        CliProviderKind::Codex => Some(create_schema().map_err(|err| {
            diagnostic_from_process_error(&ProcessError::IoFailed(err.to_string()))
        })?),
        CliProviderKind::Agy => None,
    };

    let mut spec = build_command_spec_with_output_schema(
        config,
        &prompt,
        schema_file.as_ref().map(CodexSchemaTempFile::arg),
    );
    if let Some(dir) = working_dir {
        spec.working_dir = Some(dir);
    }
    Ok(PreparedCliJob::Command { spec, schema_file })
}

fn build_cli_producer_provenance(
    config: &CliProviderConfig,
    catalog_ids: &[PatternId],
    task_router: &CapabilityTaskRouter,
    job: &DispatchedJob<String>,
    steering: &[SteeringGuidance],
) -> ProducerProvenance {
    let RenderedCliJob::Prompt { prompt, instructions, .. } =
        render_cli_job(config, catalog_ids, task_router, job, steering)
    else {
        return ProducerProvenance::Synthetic;
    };
    ProviderName::try_new(config.provider.as_str().to_owned()).map_or(
        ProducerProvenance::Synthetic,
        |provider| {
            let standing_instructions = instructions.map(|text| text.into_inner().into_bytes());
            ProducerProvenance::Recorded(RecordedProducer::new(
                provider,
                config.model.clone(),
                standing_instructions,
                prompt.into_inner().into_bytes(),
            ))
        },
    )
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
    format: AnswerFormat,
    job_id: JobId,
    output: &ProcessOutput,
) -> CompletedCliJob {
    if let Some(failed_exit) = output.exit.into_failed() {
        let detail = make_summary_detail(&failed_exit.to_string());
        let diag = CliFailureDiagnostic::process_exit(failed_exit, detail);
        return CompletedCliJob::failed(job_id, diag);
    }

    let assistant_text = match extract_cli_assistant_text(format.provider, &output.stdout) {
        Ok(text) => text,
        Err(CliGatewayError::ProviderReportedError(_)) => {
            let diag = CliFailureDiagnostic::from_kind(CliFailureKind::ProviderError, None);
            return CompletedCliJob::failed(job_id, diag);
        }
        Err(CliGatewayError::EmptyOutput) => {
            let diag = CliFailureDiagnostic::from_kind(CliFailureKind::EmptyOutput, None);
            return CompletedCliJob::failed(job_id, diag);
        }
        Err(CliGatewayError::MalformedProviderOutput(detail)) => {
            let diag = CliFailureDiagnostic::from_kind(
                CliFailureKind::MalformedOutput,
                make_summary_detail(&detail),
            );
            return CompletedCliJob::failed(job_id, diag);
        }
        Err(CliGatewayError::MissingAssistantText) => {
            let diag = CliFailureDiagnostic::from_kind(CliFailureKind::MissingAssistantText, None);
            return CompletedCliJob::failed(job_id, diag);
        }
    };

    let parsed = parse_provider_response(&assistant_text);
    let outcome = match &parsed {
        Ok(answer) => Some(answer.outcome.as_u16()),
        Err(ParseError::InvalidOutcome(raw)) => Some(*raw),
        Err(_) => None,
    };
    if let Some(outcome) = outcome {
        let detail = make_summary_detail(&format!("the provider answered `outcome` {outcome}"));
        match format.rule.judge(outcome) {
            AnswerJudgement::Accepted => {}
            AnswerJudgement::NotDone => {
                let diag = CliFailureDiagnostic::from_kind(CliFailureKind::ProviderError, detail);
                return CompletedCliJob::failed(job_id, diag);
            }
            AnswerJudgement::Refused => {
                let diag =
                    CliFailureDiagnostic::from_kind(CliFailureKind::ValidationRejected, detail);
                let refused = Some(RefusedAnswer { outcome, text: assistant_text });
                return CompletedCliJob { refused, ..CompletedCliJob::failed(job_id, diag) };
            }
        }
    }

    match parsed {
        Ok(parsed) => CompletedCliJob {
            job_id,
            report: WorkerReport::Succeeded {
                job: job_id,
                outcome: parsed.outcome,
                context_delta: parsed.context_delta.items().to_vec(),
                expansion: parsed.expansion,
            },
            follow_up: None,
            diagnostic: None,
            telemetry: None,
            refused: None,
        },
        Err(err) => {
            let detail = make_summary_detail(&err.redacted_summary());
            let diag = CliFailureDiagnostic::from_kind(CliFailureKind::ValidationRejected, detail);
            CompletedCliJob::failed(job_id, diag)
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

struct UnconfirmedProcessSlot(Option<BoxedSpawnedProcess>);

impl core::fmt::Debug for UnconfirmedProcessSlot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("UnconfirmedProcessSlot").field(&self.0.is_some()).finish()
    }
}

#[derive(Debug)]
struct UnconfirmedCliStop {
    handle: UnconfirmedProcessSlot,
    diagnostic: CliFailureDiagnostic,
    _schema_file: Option<CodexSchemaTempFile>,
}

impl UnconfirmedCliStop {
    /// Keep a process whose run failed and whose stop is not confirmed. If a time limit of its
    /// `Job` has been reached by now, it is kept as timed out, whatever the error says.
    fn after_failed_run(
        error: &ProcessError,
        handle: Option<BoxedSpawnedProcess>,
        schema_file: Option<CodexSchemaTempFile>,
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
        clock: &dyn ClockPort,
    ) -> Self {
        let (expired, _) = check_deadline_expired(deadline, deadline_epoch_ms, clock);
        let diagnostic = if expired {
            CliFailureDiagnostic::from_kind(CliFailureKind::TimedOut, None)
        } else {
            diagnostic_from_process_error(error)
        };
        Self { handle: UnconfirmedProcessSlot(handle), diagnostic, _schema_file: schema_file }
    }

    fn poll_confirmed(
        &mut self,
        job_id: JobId,
    ) -> Option<(WorkerReport<String>, CliFailureDiagnostic)> {
        let handle = self.handle.0.as_mut()?;
        match handle.poll_stop_status_after_kill_exhaustion() {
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
    job_id: JobId,
    deadline_epoch_ms: Option<EpochMillis>,
    rendered: RenderedCliJob,
    cancel_signal: Option<CancelSignal>,
}

const fn merge_cancel_signal(
    existing: Option<CancelSignal>,
    incoming: CancelSignal,
) -> CancelSignal {
    match (existing, incoming) {
        (Some(CancelSignal::Requested(ev)), CancelSignal::FenceRetired) => {
            CancelSignal::Requested(ev)
        }
        _ => incoming,
    }
}

/// Type alias for a [`CliWorkerPort`] wrapped in [`OrderedWorkerPort`] to enforce
/// monotonic per-job report delivery.
pub type OrderedCliWorkerPort<R, C = SystemClock, T = OsTempIdPort> =
    OrderedWorkerPort<CliWorkerPort<R, C, T>, String>;

/// Type alias for a [`ConcurrentCliWorkerPort`] wrapped in [`OrderedWorkerPort`]
/// to enforce monotonic per-job report delivery.
pub type OrderedConcurrentCliWorkerPort<S, C = SystemClock, T = OsTempIdPort> =
    OrderedWorkerPort<ConcurrentCliWorkerPort<S, C, T>, String>;

#[derive(Debug)]
struct CliReportLatch {
    unacked: Option<(WorkerReport<String>, Option<JobReportSeq>)>,
    sequencer: JobReportSequencer,
}

impl CliReportLatch {
    const fn new() -> Self {
        Self { unacked: None, sequencer: JobReportSequencer::new() }
    }

    fn register_job(&mut self, job: JobId) {
        self.sequencer.register_job(job);
    }

    fn restore_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
        self.sequencer.restore_cursor(job, cursor);
    }

    fn take_unacked(&mut self) -> Option<WorkerReport<String>> {
        self.unacked.take().map(|(report, _)| report)
    }

    fn consume_next(&mut self, report: WorkerReport<String>) -> WorkerReport<String> {
        let _ = self.sequencer.next_seq(report.job_id(), report.is_terminal());
        report
    }

    fn peek_unacked(&self) -> Option<WorkerReport<String>> {
        self.unacked.as_ref().map(|(report, _)| report.clone())
    }

    fn peek_unacked_seq(&self) -> Option<JobReportSeq> {
        self.unacked.as_ref().and_then(|(_, seq)| *seq)
    }

    fn peek_unacked_sequenced(&self) -> Option<SequencedWorkerReport<String>> {
        self.unacked.as_ref().and_then(|(report, seq)| {
            seq.map(|s| SequencedWorkerReport { seq: s, report: report.clone() })
        })
    }

    fn latch_next(&mut self, report: WorkerReport<String>) -> WorkerReport<String> {
        let seq = self.sequencer.next_seq(report.job_id(), report.is_terminal());
        self.unacked = Some((report.clone(), seq));
        report
    }

    fn acknowledge(&mut self, job: JobId) {
        if self.unacked.as_ref().is_some_and(|(report, _)| report.job_id() == job) {
            self.unacked = None;
        }
    }

    fn owns_job(&self, job: JobId) -> bool {
        self.unacked.as_ref().is_some_and(|(report, _)| report.job_id() == job)
    }

    const fn is_unacked(&self) -> bool {
        self.unacked.is_some()
    }
}

/// [`WorkerPort`] adapter that executes atomic `Job`s synchronously through a local CLI provider.
///
/// Defers subprocess invocation until [`WorkerPort::poll_report`] drains the
/// queued `Started` report so pre-execution [`WorkerPort::send_cancel`] calls
/// emit `CancelAcknowledged` (for [`CancelSignal::Requested`]) and
/// `Failed(Cancelled)` without spawning any child process.
#[derive(Debug)]
pub struct CliWorkerPort<R, C = SystemClock, T = OsTempIdPort> {
    config: CliProviderConfig,
    runner: R,
    clock: C,
    temp_id: T,
    catalog_ids: Vec<PatternId>,
    task_router: CapabilityTaskRouter,
    session: WorkerSessionContextSlot<String>,
    pending: VecDeque<PendingCliJob>,
    unconfirmed_stops: BTreeMap<JobId, UnconfirmedCliStop>,
    reports: VecDeque<WorkerReport<String>>,
    report_latch: CliReportLatch,
    failure_diagnostics: FailureDiagnosticCache,
}

impl<R> CliWorkerPort<R, SystemClock, OsTempIdPort> {
    /// Construct a [`CliWorkerPort`] with provider configuration, runner, and catalog IDs.
    #[must_use]
    pub const fn new(config: CliProviderConfig, runner: R, catalog_ids: Vec<PatternId>) -> Self {
        Self::with_clock_and_temp_id(
            config,
            runner,
            SystemClock::new(),
            OsTempIdPort::new(),
            catalog_ids,
        )
    }
}

impl<R, C> CliWorkerPort<R, C, OsTempIdPort> {
    /// Construct a [`CliWorkerPort`] with an explicit [`ClockPort`] driving
    /// durable and per-job execution deadlines.
    #[must_use]
    pub const fn with_clock(
        config: CliProviderConfig,
        runner: R,
        clock: C,
        catalog_ids: Vec<PatternId>,
    ) -> Self {
        Self::with_clock_and_temp_id(config, runner, clock, OsTempIdPort::new(), catalog_ids)
    }
}

impl<R, C, T> CliWorkerPort<R, C, T> {
    /// Construct a [`CliWorkerPort`] with explicit [`ClockPort`] and
    /// [`TempIdPort`] seams.
    #[must_use]
    pub const fn with_clock_and_temp_id(
        config: CliProviderConfig,
        runner: R,
        clock: C,
        temp_id: T,
        catalog_ids: Vec<PatternId>,
    ) -> Self {
        Self {
            config,
            runner,
            clock,
            temp_id,
            catalog_ids,
            task_router: CapabilityTaskRouter::new(),
            session: WorkerSessionContextSlot::new(),
            pending: VecDeque::new(),
            unconfirmed_stops: BTreeMap::new(),
            reports: VecDeque::new(),
            report_latch: CliReportLatch::new(),
            failure_diagnostics: FailureDiagnosticCache::new(),
        }
    }

    /// Wrap this [`CliWorkerPort`] in an [`OrderedWorkerPort`] enforcing monotonic
    /// per-job report delivery.
    #[inline]
    #[must_use]
    pub const fn into_ordered(self) -> OrderedCliWorkerPort<R, C, T> {
        OrderedWorkerPort::new(self)
    }

    /// Borrow the active [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }

    /// Borrow the active [`TempIdPort`].
    #[inline]
    #[must_use]
    pub const fn temp_id(&self) -> &T {
        &self.temp_id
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

    /// Replace the advertised `PatternId` list included in the prompts of jobs dispatched
    /// from now on. Jobs that already wait keep the list they were dispatched with.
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

    /// Return why a `Job` was stopped that is still held, because the stop is not confirmed.
    ///
    /// Such a `Job` may never be reported, so this may be the only place that says why.
    #[must_use]
    pub fn held_failure_diagnostic(&self, job: JobId) -> Option<CliFailureDiagnostic> {
        self.unconfirmed_stops.get(&job).map(|stop| stop.diagnostic.clone())
    }
}

impl<R: ProcessRunner, C: ClockPort, T: TempIdPort> CliWorkerPort<R, C, T> {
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
        job_id: JobId,
        deadline_epoch_ms: Option<EpochMillis>,
        rendered: RenderedCliJob,
    ) -> Option<WorkerReport<String>> {
        let first_ask = rendered.first_ask();
        let (mut done, limits) = self.run_once(job_id, deadline_epoch_ms, rendered, None)?;
        let again = first_ask.zip(done.refused.as_ref()).and_then(|(ask, no)| ask.again(no));
        if let Some(again) = again {
            (done, _) = self.run_once(job_id, deadline_epoch_ms, again, limits)?;
        }
        if let Some(diag) = done.diagnostic {
            self.failure_diagnostics.record(job_id, diag);
        }
        Some(done.report)
    }

    fn run_once(
        &mut self,
        job_id: JobId,
        deadline_epoch_ms: Option<EpochMillis>,
        rendered: RenderedCliJob,
        first: Option<CliRunLimits>,
    ) -> Option<(CompletedCliJob, Option<CliRunLimits>)> {
        let failed = |diag| Some((CompletedCliJob::failed(job_id, diag), None));
        let format = AnswerFormat { provider: self.config.provider, rule: rendered.answer_rule() };
        let prepared = prepare_cli_job(&self.config, rendered, &mut || {
            CodexSchemaTempFile::create_with_temp_id(&self.temp_id)
        });
        let (spec, schema_file) = match prepared {
            Ok(PreparedCliJob::Synthetic(outcome)) => {
                return Some((CompletedCliJob::synthetic(job_id, &outcome), None));
            }
            Ok(PreparedCliJob::Command { spec, schema_file }) => (spec, schema_file),
            Err(diag) => return failed(diag),
        };

        let limits = if let Some(first) = first {
            first.second_run(deadline_epoch_ms, &self.clock)
        } else {
            let timeout =
                effective_cli_timeout(self.config.timeout_secs, self.runner.max_timeout());
            CliRunLimits::starting_now(timeout, deadline_epoch_ms, &self.clock)
        };
        let Some(limits) = limits else {
            return failed(CliFailureDiagnostic::from_kind(CliFailureKind::TimedOut, None));
        };

        let run_result = self.run_spec_with_policy(&spec, limits.timeout(), limits.budget_ms());
        let output = match run_result {
            Ok(Some(output)) => output,
            Ok(None) => {
                return failed(diagnostic_from_process_error(&ProcessError::IoFailed(
                    "process completed without captured output".to_owned(),
                )));
            }
            Err(failure) => match failure.confirm_stop() {
                Err(UnconfirmedRun { error: err, stop_handle }) => {
                    let stop = UnconfirmedCliStop::after_failed_run(
                        &err,
                        stop_handle,
                        schema_file,
                        limits.live_deadline(),
                        deadline_epoch_ms,
                        &self.clock,
                    );
                    drop(self.unconfirmed_stops.insert(job_id, stop));
                    return None;
                }
                Ok((err, _)) => return failed(diagnostic_from_process_error(&err)),
            },
        };

        let (expired, _) =
            check_deadline_expired(limits.live_deadline(), deadline_epoch_ms, &self.clock);
        let done = complete_stopped_run(job_id, format, StoppedRun::Finished(&output), expired);
        Some((done, Some(limits)))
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
    fn poll_next_report_raw(&mut self) -> Option<WorkerReport<String>>
    where
        C: ClockPort,
    {
        if let Some(report) = self.reports.pop_front() {
            return Some(report);
        }
        if let Some(report) = self.poll_unconfirmed_stops() {
            return Some(report);
        }

        let entry = self.pending.pop_front()?;
        if let Some(signal) = entry.cancel_signal {
            self.failure_diagnostics.record(
                entry.job_id,
                CliFailureDiagnostic::from_kind(CliFailureKind::Cancelled, None),
            );
            return match signal {
                CancelSignal::Requested(cancel_event) => {
                    self.reports.push_back(WorkerReport::Failed {
                        job: entry.job_id,
                        reason: FailureKind::Cancelled,
                    });
                    Some(WorkerReport::CancelAcknowledged { job: entry.job_id, cancel_event })
                }
                CancelSignal::FenceRetired => {
                    Some(WorkerReport::Failed { job: entry.job_id, reason: FailureKind::Cancelled })
                }
            };
        }

        self.execute_job(entry.job_id, entry.deadline_epoch_ms, entry.rendered)
    }
}

impl<R: ProcessRunner, C: ClockPort, T: TempIdPort> WorkerPort<String> for CliWorkerPort<R, C, T> {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.dispatch_with_guidance(job, &[])
    }

    fn dispatch_with_guidance(
        &mut self,
        job: DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> Result<(), WorkerError> {
        let rendered =
            render_cli_job(&self.config, &self.catalog_ids, &self.task_router, &job, guidance);
        self.report_latch.register_job(job.job_id);
        self.reports.push_back(WorkerReport::Started { job: job.job_id });
        self.pending.push_back(PendingCliJob {
            job_id: job.job_id,
            deadline_epoch_ms: job.deadline_epoch_ms,
            rendered,
            cancel_signal: None,
        });
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId, signal: CancelSignal) {
        for entry in &mut self.pending {
            if entry.job_id == job {
                entry.cancel_signal = Some(merge_cancel_signal(entry.cancel_signal, signal));
            }
        }
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.report_latch.take_unacked() {
            return Some(report);
        }
        let report = self.poll_next_report_raw()?;
        Some(self.report_latch.consume_next(report))
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.report_latch.peek_unacked() {
            return Some(report);
        }
        let next = self.poll_next_report_raw()?;
        Some(self.report_latch.latch_next(next))
    }

    fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<String>> {
        drop(self.poll_durable_report());
        self.report_latch.peek_unacked_sequenced()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.report_latch.acknowledge(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.report_latch.peek_unacked()
    }

    fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
        self.report_latch.peek_unacked_seq()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.report_latch.owns_job(job)
            || self.reports.iter().any(|report| report.job_id() == job)
            || self.pending.iter().any(|entry| entry.job_id == job)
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
        if self.report_latch.is_unacked()
            || !self.reports.is_empty()
            || !self.pending.is_empty()
            || !self.unconfirmed_stops.is_empty()
        {
            WorkerRetentionState::RetainingWork
        } else {
            WorkerRetentionState::Clean
        }
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        verify_worker_session_binding(self.session.binding(), self.retention_state(), expected)
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_binding_with_state(binding, retention)
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        self.session.initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.session.verify_with_state(expected, initial_context, self.retention_state())
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_with_state(binding, initial_context, retention)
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

    fn producer_provenance(&self, job: &DispatchedJob<String>) -> ProducerProvenance {
        self.steered_producer_provenance(job, &[])
    }

    fn steered_producer_provenance(
        &self,
        job: &DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> ProducerProvenance {
        build_cli_producer_provenance(
            &self.config,
            &self.catalog_ids,
            &self.task_router,
            job,
            guidance,
        )
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        Some(self.clock.now_epoch_millis())
    }

    fn restore_job_report_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
        self.report_latch.restore_cursor(job, cursor);
    }

    fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[SteeringGuidance]) {}
}

const MAX_STOPPING_KILL_ATTEMPTS: u16 = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
enum StopReason {
    Cancelled(CancelSignal),
    TimedOut,
    LivenessTimedOut { timeout: LivenessTimeoutSecs },
    PollFailure(CliFailureDiagnostic),
}

impl StopReason {
    /// Return how a run ended that was stopped for this reason, and that may have left `output`.
    const fn stopped_run<'a>(
        &'a self,
        output: Option<&'a ProcessOutput>,
    ) -> StoppedRun<&'a ProcessOutput, &'a Self> {
        match (self, output) {
            (Self::Cancelled(_), Some(output)) => StoppedRun::Finished(output),
            (Self::Cancelled(_), None) => StoppedRun::Cancelled(self),
            (Self::TimedOut | Self::LivenessTimedOut { .. } | Self::PollFailure(_), _) => {
                StoppedRun::Failed(self)
            }
        }
    }

    /// Return what to say about a `Job` that is stopped for this reason.
    fn diagnostic(&self) -> CliFailureDiagnostic {
        match self {
            Self::Cancelled(_) => CliFailureDiagnostic::from_kind(CliFailureKind::Cancelled, None),
            Self::TimedOut => CliFailureDiagnostic::from_kind(CliFailureKind::TimedOut, None),
            Self::LivenessTimedOut { timeout } => {
                let detail = make_summary_detail(&format!(
                    "local CLI subprocess produced no activity for {}s",
                    timeout.as_u16()
                ));
                CliFailureDiagnostic::from_kind(CliFailureKind::LivenessTimedOut, detail)
            }
            Self::PollFailure(diag) => diag.clone(),
        }
    }

    fn into_confirmed_completion(self, job_id: JobId) -> CompletedCliJob {
        let diagnostic = self.diagnostic();
        let failed = WorkerReport::Failed { job: job_id, reason: diagnostic.reason() };
        let (report, follow_up) = match self {
            Self::Cancelled(CancelSignal::Requested(cancel_event)) => {
                (WorkerReport::CancelAcknowledged { job: job_id, cancel_event }, Some(failed))
            }
            Self::Cancelled(CancelSignal::FenceRetired)
            | Self::TimedOut
            | Self::LivenessTimedOut { .. }
            | Self::PollFailure(_) => (failed, None),
        };
        CompletedCliJob {
            job_id,
            report,
            follow_up,
            diagnostic: Some(diagnostic),
            telemetry: None,
            refused: None,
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
    telemetry: Option<WorkerProgressTelemetry>,
    refused: Option<RefusedAnswer>,
}

impl CompletedCliJob {
    fn synthetic(job_id: JobId, outcome: &SyntheticOutcome) -> Self {
        Self {
            job_id,
            report: synthetic_report(job_id, outcome),
            follow_up: None,
            diagnostic: None,
            telemetry: None,
            refused: None,
        }
    }

    const fn failed(job_id: JobId, diagnostic: CliFailureDiagnostic) -> Self {
        Self {
            job_id,
            report: WorkerReport::Failed { job: job_id, reason: diagnostic.reason() },
            follow_up: None,
            diagnostic: Some(diagnostic),
            telemetry: None,
            refused: None,
        }
    }
}

fn record_observed_bytes(
    observed: u64,
    last_observed_bytes: &mut u64,
    now: MonotonicInstant,
    last_activity_at: &mut MonotonicInstant,
) {
    if observed > *last_observed_bytes {
        *last_observed_bytes = observed;
        *last_activity_at = now;
    }
}

fn update_activity_and_check_liveness(
    observed: u64,
    last_observed_bytes: &mut u64,
    poll_now: MonotonicInstant,
    last_activity_at: &mut MonotonicInstant,
    liveness_timeout: Option<LivenessTimeoutSecs>,
) -> Option<StopReason> {
    record_observed_bytes(observed, last_observed_bytes, poll_now, last_activity_at);
    let timeout = liveness_timeout?;
    let idle_ms = poll_now.saturating_duration_since(*last_activity_at);
    (idle_ms >= timeout.as_millis()).then_some(StopReason::LivenessTimedOut { timeout })
}

fn check_deadline_expired(
    deadline: MonotonicInstant,
    deadline_epoch_ms: Option<EpochMillis>,
    clock: &dyn ClockPort,
) -> (bool, MonotonicInstant) {
    let now = clock.now();
    let expired = now.has_reached(deadline)
        || deadline_epoch_ms
            .is_some_and(|epoch_deadline| clock.now_epoch_millis().has_reached(epoch_deadline));
    (expired, now)
}

fn build_telemetry_snapshot(
    job_id: JobId,
    started_at: MonotonicInstant,
    last_activity_at: MonotonicInstant,
    last_observed_bytes: u64,
    handle_bytes: u64,
    now: MonotonicInstant,
) -> WorkerProgressTelemetry {
    WorkerProgressTelemetry {
        job_id,
        elapsed_ms: now.saturating_duration_since(started_at),
        bytes_observed: last_observed_bytes.max(handle_bytes),
        idle_ms: now.saturating_duration_since(last_activity_at),
    }
}

/// Build the report of a run that left nothing running.
fn complete_stopped_run(
    job_id: JobId,
    format: AnswerFormat,
    run: StoppedRun<&ProcessOutput, &StopReason>,
    time_limit_reached: bool,
) -> CompletedCliJob {
    match run.verdict(time_limit_reached) {
        RunVerdict::Result(output) => translate_cli_output(format, job_id, output),
        RunVerdict::TimedOut => StopReason::TimedOut.into_confirmed_completion(job_id),
        RunVerdict::StoppedFor(reason) => reason.clone().into_confirmed_completion(job_id),
    }
}

fn finish_running_exit(
    job_id: JobId,
    format: AnswerFormat,
    output: &ProcessOutput,
    after_expired: bool,
    finish_now: MonotonicInstant,
    last_observed_bytes: &mut u64,
    last_activity_at: &mut MonotonicInstant,
) -> CompletedCliJob {
    let output_bytes =
        u64::try_from(output.stdout.len().saturating_add(output.stderr.len())).unwrap_or(u64::MAX);
    record_observed_bytes(output_bytes, last_observed_bytes, finish_now, last_activity_at);
    complete_stopped_run(job_id, format, StoppedRun::Finished(output), after_expired)
}

fn finish_running_poll_error(
    job_id: JobId,
    err: &ProcessError,
    kill_succeeded: bool,
) -> Result<CompletedCliJob, StopReason> {
    let is_timeout = matches!(err, ProcessError::TimedOut { .. });
    let diag = diagnostic_from_process_error(err);
    if kill_succeeded {
        Ok(CompletedCliJob::failed(job_id, diag))
    } else if is_timeout {
        Err(StopReason::TimedOut)
    } else {
        Err(StopReason::PollFailure(diag))
    }
}

#[derive(Debug)]
struct LiveProcess<H> {
    handle: H,
    state: LiveProcessState,
    started_at: MonotonicInstant,
    last_activity_at: MonotonicInstant,
    last_observed_bytes: u64,
    liveness_timeout: Option<LivenessTimeoutSecs>,
    deadline: MonotonicInstant,
    deadline_epoch_ms: Option<EpochMillis>,
    limits: CliRunLimits,
    answer_rule: AnswerRule,
    first_ask: Option<FirstAsk>,
    _schema_file: Option<Box<dyn core::any::Any + Send>>,
}

/// Parameters for a one-time correction retry carried over from the first attempt.
struct SecondAsk {
    rendered: RenderedCliJob,
    first_limits: CliRunLimits,
    first_started_at: MonotonicInstant,
    deadline_epoch_ms: Option<EpochMillis>,
}

impl<H> LiveProcess<H> {
    /// Return a second ask after `refused` only when this process was still running its first attempt.
    fn into_second_ask(self, refused: &RefusedAnswer) -> Option<SecondAsk> {
        let LiveProcessState::Running = self.state else {
            return None;
        };
        Some(SecondAsk {
            rendered: self.first_ask?.again(refused)?,
            first_limits: self.limits,
            first_started_at: self.started_at,
            deadline_epoch_ms: self.deadline_epoch_ms,
        })
    }
}

impl<H: SpawnedProcess> LiveProcess<H> {
    /// Stop the run, and return the output if it had already finished.
    fn kill_and_take_output(handle: &mut H) -> Result<Option<ProcessOutput>, ProcessError> {
        handle.kill()?;
        Ok(handle.poll_stop_status().into_output())
    }

    fn check_expired<C: ClockPort>(
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
        clock: &C,
    ) -> (bool, MonotonicInstant) {
        check_deadline_expired(deadline, deadline_epoch_ms, clock)
    }

    fn record_heartbeat<C: ClockPort>(&mut self, clock: &C) {
        self.last_activity_at = clock.now();
    }

    fn telemetry_snapshot_at(
        &self,
        job_id: JobId,
        now: MonotonicInstant,
    ) -> WorkerProgressTelemetry {
        build_telemetry_snapshot(
            job_id,
            self.started_at,
            self.last_activity_at,
            self.last_observed_bytes,
            self.handle.observed_output_bytes(),
            now,
        )
    }

    fn telemetry_snapshot<C: ClockPort>(
        &self,
        job_id: JobId,
        clock: &C,
    ) -> WorkerProgressTelemetry {
        self.telemetry_snapshot_at(job_id, clock.now())
    }

    fn with_telemetry_at(
        &self,
        job_id: JobId,
        now: MonotonicInstant,
        mut completed: CompletedCliJob,
    ) -> CompletedCliJob {
        completed.telemetry = Some(self.telemetry_snapshot_at(job_id, now));
        completed
    }

    fn poll_step<C: ClockPort>(
        &mut self,
        job_id: JobId,
        format: AnswerFormat,
        clock: &C,
    ) -> Option<CompletedCliJob> {
        let outcome = match &mut self.state {
            LiveProcessState::Running => self.poll_running(job_id, format, clock),
            LiveProcessState::Stopping { reason, attempts_remaining } => {
                let outcome = Self::poll_stopping(
                    &mut self.handle,
                    job_id,
                    format,
                    reason,
                    attempts_remaining,
                    clock,
                    self.deadline,
                    self.deadline_epoch_ms,
                );
                if outcome.is_none() && *attempts_remaining == 0 {
                    let parked_reason = reason.clone();
                    self.state = LiveProcessState::UnconfirmedStop { reason: parked_reason };
                }
                outcome
            }
            LiveProcessState::UnconfirmedStop { reason } => Self::poll_unconfirmed_stop(
                &mut self.handle,
                job_id,
                format,
                reason,
                clock,
                self.deadline,
                self.deadline_epoch_ms,
            ),
        };
        outcome.map(|(done, completed_at)| self.with_telemetry_at(job_id, completed_at, done))
    }

    fn poll_running<C: ClockPort>(
        &mut self,
        job_id: JobId,
        format: AnswerFormat,
        clock: &C,
    ) -> Option<(CompletedCliJob, MonotonicInstant)> {
        let (expired, poll_now) = Self::check_expired(self.deadline, self.deadline_epoch_ms, clock);
        if expired {
            if self.handle.kill().is_ok() {
                return Some((StopReason::TimedOut.into_confirmed_completion(job_id), poll_now));
            }
            self.state = LiveProcessState::Stopping {
                reason: StopReason::TimedOut,
                attempts_remaining: MAX_STOPPING_KILL_ATTEMPTS,
            };
            return None;
        }

        match self.handle.try_wait() {
            Ok(Some(output)) => {
                let (after_expired, finish_now) =
                    Self::check_expired(self.deadline, self.deadline_epoch_ms, clock);
                let completed = finish_running_exit(
                    job_id,
                    format,
                    &output,
                    after_expired,
                    finish_now,
                    &mut self.last_observed_bytes,
                    &mut self.last_activity_at,
                );
                Some((completed, finish_now))
            }
            Ok(None) => {
                let observed = self.handle.observed_output_bytes();
                if let Some(reason) = update_activity_and_check_liveness(
                    observed,
                    &mut self.last_observed_bytes,
                    poll_now,
                    &mut self.last_activity_at,
                    self.liveness_timeout,
                ) {
                    if self.handle.kill().is_ok() {
                        return Some((reason.into_confirmed_completion(job_id), poll_now));
                    }
                    self.state = LiveProcessState::Stopping {
                        reason,
                        attempts_remaining: MAX_STOPPING_KILL_ATTEMPTS,
                    };
                }
                None
            }
            Err(err) => {
                let kill_ok = self.handle.kill().is_ok();
                match finish_running_poll_error(job_id, &err, kill_ok) {
                    Ok(completed) => Some((completed, poll_now)),
                    Err(stop_reason) => {
                        self.state = LiveProcessState::Stopping {
                            reason: stop_reason,
                            attempts_remaining: MAX_STOPPING_KILL_ATTEMPTS,
                        };
                        None
                    }
                }
            }
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "private poll helper forwards live process fields explicitly to avoid borrow conflicts with state transitions"
    )]
    fn poll_stopping<C: ClockPort>(
        handle: &mut H,
        job_id: JobId,
        format: AnswerFormat,
        reason: &StopReason,
        attempts_remaining: &mut u16,
        clock: &C,
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
    ) -> Option<(CompletedCliJob, MonotonicInstant)> {
        if let Ok(output) = Self::kill_and_take_output(handle) {
            return Some(Self::complete_after_confirmed_stop(
                job_id,
                format,
                reason,
                output.as_ref(),
                clock,
                deadline,
                deadline_epoch_ms,
            ));
        }

        match handle.poll_stop_status() {
            ProcessStopStatus::ConfirmedWithOutput { output, .. } => {
                return Some(Self::complete_after_confirmed_stop(
                    job_id,
                    format,
                    reason,
                    Some(&output),
                    clock,
                    deadline,
                    deadline_epoch_ms,
                ));
            }
            ProcessStopStatus::ConfirmedStopped(_) => {
                return Some(Self::complete_after_confirmed_stop(
                    job_id,
                    format,
                    reason,
                    None,
                    clock,
                    deadline,
                    deadline_epoch_ms,
                ));
            }
            ProcessStopStatus::StillRunning | ProcessStopStatus::Inconclusive => {}
        }

        *attempts_remaining = attempts_remaining.saturating_sub(1);
        None
    }

    fn poll_unconfirmed_stop<C: ClockPort>(
        handle: &mut H,
        job_id: JobId,
        format: AnswerFormat,
        reason: &StopReason,
        clock: &C,
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
    ) -> Option<(CompletedCliJob, MonotonicInstant)> {
        match handle.poll_stop_status_after_kill_exhaustion() {
            ProcessStopStatus::ConfirmedWithOutput { output, .. } => {
                Some(Self::complete_after_confirmed_stop(
                    job_id,
                    format,
                    reason,
                    Some(&output),
                    clock,
                    deadline,
                    deadline_epoch_ms,
                ))
            }
            ProcessStopStatus::ConfirmedStopped(_) => Some(Self::complete_after_confirmed_stop(
                job_id,
                format,
                reason,
                None,
                clock,
                deadline,
                deadline_epoch_ms,
            )),
            ProcessStopStatus::StillRunning | ProcessStopStatus::Inconclusive => None,
        }
    }

    fn complete_after_confirmed_stop<C: ClockPort>(
        job_id: JobId,
        format: AnswerFormat,
        reason: &StopReason,
        output: Option<&ProcessOutput>,
        clock: &C,
        deadline: MonotonicInstant,
        deadline_epoch_ms: Option<EpochMillis>,
    ) -> (CompletedCliJob, MonotonicInstant) {
        let run = reason.stopped_run(output);
        // A failure stands at any time, so the time limits are not read for it.
        let (expired, now) = match run {
            StoppedRun::Failed(_) => (false, clock.now()),
            StoppedRun::Finished(_) | StoppedRun::Cancelled(_) => {
                Self::check_expired(deadline, deadline_epoch_ms, clock)
            }
        };
        (complete_stopped_run(job_id, format, run, expired), now)
    }
}

#[derive(Debug)]
enum InFlightCliJob<H> {
    Process(LiveProcess<H>),
    UnconfirmedInitStop(UnconfirmedCliStop),
    Synthetic(SyntheticOutcome),
}

impl<H> InFlightCliJob<H> {
    /// Return why the `Job` failed, if it is held only until its stop is confirmed.
    fn held_diagnostic(&self) -> Option<CliFailureDiagnostic> {
        match self {
            Self::UnconfirmedInitStop(stop) => Some(stop.diagnostic.clone()),
            Self::Process(live) => match &live.state {
                LiveProcessState::Stopping { reason, .. }
                | LiveProcessState::UnconfirmedStop { reason } => Some(reason.diagnostic()),
                LiveProcessState::Running => None,
            },
            Self::Synthetic(_) => None,
        }
    }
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
pub struct ConcurrentCliWorkerPort<S: ProcessSpawner, C = SystemClock, T = OsTempIdPort> {
    config: CliProviderConfig,
    spawner: S,
    clock: C,
    temp_id: T,
    catalog_ids: Vec<PatternId>,
    task_router: CapabilityTaskRouter,
    session: WorkerSessionContextSlot<String>,
    in_flight: BTreeMap<JobId, InFlightCliJob<S::Handle>>,
    reports: VecDeque<WorkerReport<String>>,
    report_latch: CliReportLatch,
    failure_diagnostics: FailureDiagnosticCache,
    completed_telemetry: CompletedTelemetryCache,
}

impl<S: ProcessSpawner> ConcurrentCliWorkerPort<S, SystemClock, OsTempIdPort> {
    /// Construct a [`ConcurrentCliWorkerPort`] with provider configuration,
    /// spawner, catalog IDs, and the real-OS [`SystemClock`] and [`OsTempIdPort`].
    #[must_use]
    pub const fn new(config: CliProviderConfig, spawner: S, catalog_ids: Vec<PatternId>) -> Self {
        Self::with_clock_and_temp_id(
            config,
            spawner,
            SystemClock::new(),
            OsTempIdPort::new(),
            catalog_ids,
        )
    }
}

impl<S: ProcessSpawner, C> ConcurrentCliWorkerPort<S, C, OsTempIdPort> {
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
        Self::with_clock_and_temp_id(config, spawner, clock, OsTempIdPort::new(), catalog_ids)
    }
}

impl<S: ProcessSpawner, C, T> ConcurrentCliWorkerPort<S, C, T> {
    /// Construct a [`ConcurrentCliWorkerPort`] with explicit [`ClockPort`] and
    /// [`TempIdPort`] seams.
    #[must_use]
    pub const fn with_clock_and_temp_id(
        config: CliProviderConfig,
        spawner: S,
        clock: C,
        temp_id: T,
        catalog_ids: Vec<PatternId>,
    ) -> Self {
        Self {
            config,
            spawner,
            clock,
            temp_id,
            catalog_ids,
            task_router: CapabilityTaskRouter::new(),
            session: WorkerSessionContextSlot::new(),
            in_flight: BTreeMap::new(),
            reports: VecDeque::new(),
            report_latch: CliReportLatch::new(),
            failure_diagnostics: FailureDiagnosticCache::new(),
            completed_telemetry: CompletedTelemetryCache::new(),
        }
    }

    /// Wrap this [`ConcurrentCliWorkerPort`] in an [`OrderedWorkerPort`] enforcing
    /// monotonic per-job report delivery.
    #[inline]
    #[must_use]
    pub const fn into_ordered(self) -> OrderedConcurrentCliWorkerPort<S, C, T> {
        OrderedWorkerPort::new(self)
    }

    /// Borrow the active [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }

    /// Borrow the active [`TempIdPort`].
    #[inline]
    #[must_use]
    pub const fn temp_id(&self) -> &T {
        &self.temp_id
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

    /// Replace the advertised `PatternId` list included in the prompts of jobs dispatched
    /// from now on.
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

    /// Return why a `Job` was stopped that is still held, because the stop is not confirmed.
    ///
    /// Such a `Job` may never be reported, so this may be the only place that says why.
    #[must_use]
    pub fn held_failure_diagnostic(&self, job: JobId) -> Option<CliFailureDiagnostic> {
        self.in_flight.get(&job).and_then(InFlightCliJob::held_diagnostic)
    }

    /// Record an explicit liveness progress heartbeat for an in-flight `Job`
    /// using the injected [`ClockPort`].
    ///
    /// Returns `true` when `job` is an active running child process whose
    /// last-activity timestamp was refreshed.
    pub fn record_job_heartbeat(&mut self, job: JobId) -> bool
    where
        C: ClockPort,
    {
        let Some(InFlightCliJob::Process(live)) = self.in_flight.get_mut(&job) else {
            return false;
        };
        if !matches!(live.state, LiveProcessState::Running) {
            return false;
        }
        live.record_heartbeat(&self.clock);
        true
    }

    /// Return live [`WorkerProgressTelemetry`] snapshots for every active
    /// process-backed in-flight `Job`, sorted deterministically by `JobId`.
    #[must_use]
    pub fn active_job_telemetry(&self) -> Vec<WorkerProgressTelemetry>
    where
        C: ClockPort,
    {
        self.in_flight
            .iter()
            .filter_map(|(&job_id, entry)| match entry {
                InFlightCliJob::Process(live) => Some(live.telemetry_snapshot(job_id, &self.clock)),
                InFlightCliJob::UnconfirmedInitStop(_) | InFlightCliJob::Synthetic(_) => None,
            })
            .collect()
    }

    /// Return the final [`WorkerProgressTelemetry`] recorded when `job`
    /// finished executing, if available.
    #[inline]
    #[must_use]
    pub fn completed_job_telemetry(&self, job: JobId) -> Option<WorkerProgressTelemetry> {
        self.completed_telemetry.get(job)
    }

    fn build_live_process(
        &self,
        handle: S::Handle,
        limits: CliRunLimits,
        deadline_epoch_ms: Option<EpochMillis>,
        answer_rule: AnswerRule,
        first_ask: Option<FirstAsk>,
        schema_file: Option<Box<dyn core::any::Any + Send>>,
    ) -> LiveProcess<S::Handle> {
        LiveProcess {
            handle,
            state: LiveProcessState::Running,
            started_at: limits.started_at(),
            last_activity_at: limits.started_at(),
            last_observed_bytes: 0,
            liveness_timeout: self.config.liveness_timeout_secs,
            deadline: limits.live_deadline(),
            deadline_epoch_ms,
            limits,
            answer_rule,
            first_ask,
            _schema_file: schema_file,
        }
    }

    fn enqueue_completed_job(&mut self, done: CompletedCliJob) {
        enqueue_completed_cli_job(
            &mut self.failure_diagnostics,
            &mut self.completed_telemetry,
            &mut self.reports,
            done,
        );
    }

    fn start(
        &mut self,
        rendered: RenderedCliJob,
        first_ask: Option<FirstAsk>,
        deadline_epoch_ms: Option<EpochMillis>,
        first: Option<CliRunLimits>,
    ) -> Result<InFlightCliJob<S::Handle>, CliFailureDiagnostic>
    where
        C: ClockPort,
        T: TempIdPort,
    {
        let answer_rule = rendered.answer_rule();
        let prepared = prepare_cli_job(&self.config, rendered, &mut || {
            CodexSchemaTempFile::create_with_temp_id(&self.temp_id)
        })?;
        let (spec, schema_file) = match prepared {
            PreparedCliJob::Synthetic(outcome) => return Ok(InFlightCliJob::Synthetic(outcome)),
            PreparedCliJob::Command { spec, schema_file } => (spec, schema_file),
        };
        let limits = if let Some(first) = first {
            first.second_run(deadline_epoch_ms, &self.clock)
        } else {
            let timeout =
                effective_cli_timeout(self.config.timeout_secs, self.spawner.max_timeout());
            CliRunLimits::starting_now(timeout, deadline_epoch_ms, &self.clock)
        };
        let limits = limits
            .ok_or_else(|| CliFailureDiagnostic::from_kind(CliFailureKind::TimedOut, None))?;

        let spawn_result = self.spawner.spawn_with_env_policy(
            &spec,
            &self.config.env_policy,
            Some(limits.timeout()),
            limits.budget_ms(),
        );
        match spawn_result {
            Ok(mut handle) => {
                let retained_schema =
                    schema_file.and_then(|file| handle.retain_resource(Box::new(file)));
                Ok(InFlightCliJob::Process(self.build_live_process(
                    handle,
                    limits,
                    deadline_epoch_ms,
                    answer_rule,
                    first_ask,
                    retained_schema,
                )))
            }
            Err(failure) => match failure.confirm_stop() {
                Err(UnconfirmedRun { error: err, stop_handle }) => {
                    Ok(InFlightCliJob::UnconfirmedInitStop(UnconfirmedCliStop::after_failed_run(
                        &err,
                        stop_handle,
                        schema_file,
                        limits.live_deadline(),
                        deadline_epoch_ms,
                        &self.clock,
                    )))
                }
                Ok((err, _)) => Err(diagnostic_from_process_error(&err)),
            },
        }
    }

    fn start_second_ask(
        &mut self,
        second: SecondAsk,
    ) -> Result<InFlightCliJob<S::Handle>, CliFailureDiagnostic>
    where
        C: ClockPort,
        T: TempIdPort,
    {
        let mut job =
            self.start(second.rendered, None, second.deadline_epoch_ms, Some(second.first_limits))?;
        if let InFlightCliJob::Process(live) = &mut job {
            live.started_at = second.first_started_at;
        }
        Ok(job)
    }

    fn poll_next_report_raw(&mut self) -> Option<WorkerReport<String>>
    where
        C: ClockPort,
        T: TempIdPort,
    {
        if let Some(report) = self.reports.pop_front() {
            return Some(report);
        }

        let mut completed: Option<(JobId, CompletedCliJob)> = None;
        for (&job_id, in_flight_job) in &mut self.in_flight {
            let maybe_done = match in_flight_job {
                InFlightCliJob::Synthetic(outcome) => {
                    Some(CompletedCliJob::synthetic(job_id, outcome))
                }
                InFlightCliJob::Process(live) => {
                    let format =
                        AnswerFormat { provider: self.config.provider, rule: live.answer_rule };
                    live.poll_step(job_id, format, &self.clock)
                }
                InFlightCliJob::UnconfirmedInitStop(stop) => stop
                    .poll_confirmed(job_id)
                    .map(|(_, diag)| CompletedCliJob::failed(job_id, diag)),
            };
            if let Some(done) = maybe_done {
                completed = Some((job_id, done));
                break;
            }
        }

        let (job_id, mut done) = completed?;
        let second = match (self.in_flight.remove(&job_id), done.refused.as_ref()) {
            (Some(InFlightCliJob::Process(live)), Some(refused)) => live.into_second_ask(refused),
            _ => None,
        };
        if let Some(second) = second {
            match self.start_second_ask(second) {
                Ok(job) => {
                    drop(self.in_flight.insert(job_id, job));
                    return None;
                }
                Err(diag) => {
                    let telemetry = done.telemetry;
                    done = CompletedCliJob { telemetry, ..CompletedCliJob::failed(job_id, diag) };
                }
            }
        }
        self.enqueue_completed_job(done);
        self.reports.pop_front()
    }
}

impl<R: ProcessRunner + Clone + Send + 'static>
    ConcurrentCliWorkerPort<ThreadedProcessSpawner<R>, SystemClock, OsTempIdPort>
{
    /// Construct a [`ConcurrentCliWorkerPort`] wrapping a cloneable [`ProcessRunner`]
    /// in a [`ThreadedProcessSpawner`].
    #[must_use]
    pub fn from_runner(config: CliProviderConfig, runner: R, catalog_ids: Vec<PatternId>) -> Self {
        Self::new(config, ThreadedProcessSpawner::new(runner), catalog_ids)
    }
}

impl<S: ProcessSpawner, C: ClockPort, T: TempIdPort> WorkerPort<String>
    for ConcurrentCliWorkerPort<S, C, T>
{
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.dispatch_with_guidance(job, &[])
    }

    fn dispatch_with_guidance(
        &mut self,
        job: DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> Result<(), WorkerError> {
        if self.in_flight.contains_key(&job.job_id) {
            return Err(WorkerError::DispatchRejected(format!(
                "job {} is already in flight",
                job.job_id
            )));
        }

        self.report_latch.register_job(job.job_id);
        let rendered =
            render_cli_job(&self.config, &self.catalog_ids, &self.task_router, &job, guidance);
        let first_ask = rendered.first_ask();
        match self.start(rendered, first_ask, job.deadline_epoch_ms, None) {
            Ok(in_flight_job) => {
                self.reports.push_back(WorkerReport::Started { job: job.job_id });
                drop(self.in_flight.insert(job.job_id, in_flight_job));
            }
            Err(diag) => self.enqueue_completed_job(CompletedCliJob::failed(job.job_id, diag)),
        }
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId, signal: CancelSignal) {
        let Some(in_flight_job) = self.in_flight.get_mut(&job) else {
            return;
        };
        let done = match in_flight_job {
            InFlightCliJob::UnconfirmedInitStop(_) => return,
            InFlightCliJob::Synthetic(_) => {
                StopReason::Cancelled(signal).into_confirmed_completion(job)
            }
            InFlightCliJob::Process(live) => {
                let (effective_signal, output) = match live.state {
                    LiveProcessState::Stopping {
                        reason:
                            StopReason::PollFailure(_)
                            | StopReason::TimedOut
                            | StopReason::LivenessTimedOut { .. },
                        ..
                    }
                    | LiveProcessState::UnconfirmedStop { .. } => return,
                    LiveProcessState::Stopping {
                        reason: StopReason::Cancelled(ref mut held),
                        ref mut attempts_remaining,
                    } => {
                        *held = merge_cancel_signal(Some(*held), signal);
                        let merged = *held;
                        let Ok(output) = LiveProcess::kill_and_take_output(&mut live.handle) else {
                            *attempts_remaining = attempts_remaining.saturating_sub(1);
                            if *attempts_remaining == 0 {
                                live.state = LiveProcessState::UnconfirmedStop {
                                    reason: StopReason::Cancelled(merged),
                                };
                            }
                            return;
                        };
                        (merged, output)
                    }
                    LiveProcessState::Running => {
                        let Ok(output) = LiveProcess::kill_and_take_output(&mut live.handle) else {
                            live.state = LiveProcessState::Stopping {
                                reason: StopReason::Cancelled(signal),
                                attempts_remaining: MAX_STOPPING_KILL_ATTEMPTS,
                            };
                            return;
                        };
                        (signal, output)
                    }
                };
                let format =
                    AnswerFormat { provider: self.config.provider, rule: live.answer_rule };
                let (completed, completed_at) =
                    LiveProcess::<S::Handle>::complete_after_confirmed_stop(
                        job,
                        format,
                        &StopReason::Cancelled(effective_signal),
                        output.as_ref(),
                        &self.clock,
                        live.deadline,
                        live.deadline_epoch_ms,
                    );
                live.with_telemetry_at(job, completed_at, completed)
            }
        };
        drop(self.in_flight.remove(&job));
        self.enqueue_completed_job(done);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.report_latch.take_unacked() {
            return Some(report);
        }
        let report = self.poll_next_report_raw()?;
        Some(self.report_latch.consume_next(report))
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some(report) = self.report_latch.peek_unacked() {
            return Some(report);
        }
        let next = self.poll_next_report_raw()?;
        Some(self.report_latch.latch_next(next))
    }

    fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<String>> {
        drop(self.poll_durable_report());
        self.report_latch.peek_unacked_sequenced()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.report_latch.acknowledge(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.report_latch.peek_unacked()
    }

    fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
        self.report_latch.peek_unacked_seq()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.report_latch.owns_job(job)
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
        if self.report_latch.is_unacked() || !self.reports.is_empty() || !self.in_flight.is_empty()
        {
            WorkerRetentionState::RetainingWork
        } else {
            WorkerRetentionState::Clean
        }
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        verify_worker_session_binding(self.session.binding(), self.retention_state(), expected)
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_binding_with_state(binding, retention)
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        self.session.initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.session.verify_with_state(expected, initial_context, self.retention_state())
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_with_state(binding, initial_context, retention)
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

    fn producer_provenance(&self, job: &DispatchedJob<String>) -> ProducerProvenance {
        self.steered_producer_provenance(job, &[])
    }

    fn steered_producer_provenance(
        &self,
        job: &DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> ProducerProvenance {
        build_cli_producer_provenance(
            &self.config,
            &self.catalog_ids,
            &self.task_router,
            job,
            guidance,
        )
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        Some(self.clock.now_epoch_millis())
    }

    fn restore_job_report_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
        self.report_latch.restore_cursor(job, cursor);
    }

    fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[SteeringGuidance]) {}
}

#[cfg(test)]
#[path = "../tests/unit/worker.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/worker.rs"]
mod proptests;
