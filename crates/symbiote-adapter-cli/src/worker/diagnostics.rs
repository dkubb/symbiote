//! Structured CLI failure classification, bounded summaries, diagnostic caches, and telemetry.

use std::collections::VecDeque;

use symbiote_kernel::{FailureKind, JobId};
#[cfg(doc)]
use symbiote_provider_contract::PromptText;

#[cfg(doc)]
use super::{CliWorkerPort, ConcurrentCliWorkerPort};
use crate::provider::CliCommandSpecError;
#[cfg(doc)]
use crate::routing::{TaskRoute, UnroutedJobPolicy};
use crate::runner::{FailedProcessExit, ProcessError, ProcessExit};

/// Maximum UTF-8 byte length permitted in [`CliFailureSummary`] (`1024`).
pub const MAX_FAILURE_SUMMARY_BYTES: usize = 1024;

pub(super) const MAX_RETAINED_FAILURE_DIAGNOSTICS: usize = 256;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
#[error("failure summary must be a single line without line breaks or control chars")]
pub struct SingleLineSummaryError;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum CliFailureSummaryError {
    /// Trimmed summary was empty or exceeded 1024 UTF-8 bytes.
    #[error("failure summary byte length {actual} is outside 1..={MAX_FAILURE_SUMMARY_BYTES}")]
    ByteLen {
        /// Actual UTF-8 byte length after ASCII trimming.
        actual: usize,
    },
    /// Trimmed summary contained a control character or Unicode line separator.
    #[error("{0}")]
    SingleLine(SingleLineSummaryError),
}

#[verin::domain(bytes(1..=1024), error_copy)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct BoundedSummaryText(String);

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum CliFailureDiagnosticError {
    /// [`CliFailureClass::ProcessExit`] requires a non-success [`ProcessExit`].
    #[error("process_exit failure diagnostic requires a failed process exit")]
    MissingFailedProcessExit,
    /// [`CliFailureClass::ProcessExit`] cannot carry [`ProcessExit::SUCCESS`].
    #[error("process_exit failure diagnostic cannot carry exit code 0")]
    SuccessfulProcessExit,
    /// A non-`ProcessExit` [`CliFailureClass`] cannot carry a [`ProcessExit`].
    #[error("failure class `{0}` cannot carry a process exit status")]
    UnexpectedProcessExit(CliFailureClass),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CliFailureKind {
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
    pub(super) const fn class(self) -> CliFailureClass {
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
    pub(super) const fn from_kind(kind: CliFailureKind, detail: Option<CliFailureSummary>) -> Self {
        Self { kind, detail }
    }

    /// Map a [`symbiote_provider_contract::PromptTextError`] exhaustively to a
    /// structured [`CliFailureDiagnostic`] without echoing prompt contents.
    #[must_use]
    pub fn from_prompt_error(err: symbiote_provider_contract::PromptTextError) -> Self {
        match err {
            symbiote_provider_contract::PromptTextError::Empty => Self::from_kind(
                CliFailureKind::ValidationRejected,
                make_summary_detail("rendered instruction payload was empty"),
            ),
            symbiote_provider_contract::PromptTextError::TooLarge { .. } => {
                Self::from_kind(CliFailureKind::PromptTooLarge, None)
            }
            symbiote_provider_contract::PromptTextError::EmbeddedNul { byte_offset } => {
                Self::from_kind(
                    CliFailureKind::ValidationRejected,
                    make_summary_detail(&format!(
                        "rendered instruction payload contained a NUL byte at byte offset {byte_offset}"
                    )),
                )
            }
        }
    }

    /// Map a [`CliCommandSpecError`] exhaustively to a structured
    /// [`CliFailureDiagnostic`] without echoing prompt or schema contents.
    #[must_use]
    pub fn from_command_spec_error(err: CliCommandSpecError) -> Self {
        let detail = make_summary_detail(&err.to_string());
        match err {
            CliCommandSpecError::ArgvPromptTooLarge { .. } => {
                Self::from_kind(CliFailureKind::PromptTooLarge, detail)
            }
            CliCommandSpecError::JsonSchemaArgTooLarge { .. } => {
                Self::from_kind(CliFailureKind::ValidationRejected, detail)
            }
        }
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

pub(super) fn sanitize_single_line(raw: &str, max_bytes: usize) -> String {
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

pub(super) fn make_summary_detail(raw: &str) -> Option<CliFailureSummary> {
    CliFailureSummary::try_new(sanitize_single_line(raw, MAX_FAILURE_SUMMARY_BYTES)).ok()
}

/// A provider can supply arbitrary I/O text. Accept only fixed stop messages or
/// an exact match for the system's own rendering of an error number.
fn stop_detail(raw: &str) -> Option<CliFailureSummary> {
    match raw {
        "process group kill not permitted"
        | "process group kill exited unsuccessfully"
        | "live process group members remained after termination signal"
        | "child process did not exit within bounded reap window after termination signal"
        | "the process has ended, but the end of its output has not arrived yet" => {
            make_summary_detail(raw)
        }
        _ => {
            let (_, code) = raw.strip_suffix(')')?.rsplit_once(" (os error ")?;
            let message = std::io::Error::from_raw_os_error(code.parse().ok()?).to_string();
            (message == raw).then(|| make_summary_detail(&message)).flatten()
        }
    }
}

pub(super) fn stop_diagnostic(error: &ProcessError) -> CliFailureDiagnostic {
    if let ProcessError::IoFailed(raw) = error {
        let detail = stop_detail(raw).or_else(|| make_summary_detail("process stop I/O failed"));
        return CliFailureDiagnostic::from_kind(CliFailureKind::PollFailed, detail);
    }
    diagnostic_from_process_error(error)
}

pub(super) fn diagnostic_from_process_error(err: &ProcessError) -> CliFailureDiagnostic {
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
        ProcessError::IoFailed(detail) => (
            CliFailureKind::PollFailed,
            crate::runner::codex_log::limit_summary(detail)
                .as_deref()
                .and_then(make_summary_detail),
        ),
        ProcessError::UnconfirmedTermination(_) | ProcessError::NoScriptedResponse => {
            (CliFailureKind::PollFailed, None)
        }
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
pub(super) struct CompletedTelemetryCache {
    entries: VecDeque<WorkerProgressTelemetry>,
}

impl CompletedTelemetryCache {
    pub(super) const fn new() -> Self {
        Self { entries: VecDeque::new() }
    }

    pub(super) fn get(&self, job: JobId) -> Option<WorkerProgressTelemetry> {
        self.entries.iter().copied().find(|entry| entry.job_id == job)
    }

    pub(super) fn record(&mut self, telemetry: WorkerProgressTelemetry) {
        if let Some(pos) = self.entries.iter().position(|entry| entry.job_id == telemetry.job_id) {
            let _ = self.entries.remove(pos);
        } else if self.entries.len() >= MAX_RETAINED_FAILURE_DIAGNOSTICS {
            let _ = self.entries.pop_front();
        }
        self.entries.push_back(telemetry);
    }
}

#[derive(Debug, Default)]
pub(super) struct FailureDiagnosticCache {
    entries: VecDeque<(JobId, CliFailureDiagnostic)>,
}

impl FailureDiagnosticCache {
    pub(super) const fn new() -> Self {
        Self { entries: VecDeque::new() }
    }

    pub(super) fn get(&self, job: JobId) -> Option<&CliFailureDiagnostic> {
        self.entries.iter().find_map(|(id, diagnostic)| (*id == job).then_some(diagnostic))
    }

    pub(super) fn record(&mut self, job: JobId, diagnostic: CliFailureDiagnostic) {
        if let Some(pos) = self.entries.iter().position(|(id, _)| *id == job) {
            drop(self.entries.remove(pos));
        } else if self.entries.len() >= MAX_RETAINED_FAILURE_DIAGNOSTICS {
            drop(self.entries.pop_front());
        }
        self.entries.push_back((job, diagnostic));
    }
}

#[cfg(test)]
#[path = "../../tests/unit/diagnostics.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/diagnostics.rs"]
mod proptests;
