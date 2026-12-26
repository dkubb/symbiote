//! Local post-push `sym watch` listener over immutable detached Git worktrees.
//!
//! Polls a configured local Git ref (default `main`) using injectable
//! [`ProcessRunner`], [`ClockPort`], [`TempIdPort`], and [`DrainWaitPort`]
//! seams. For each new commit OID, pins an immutable detached worktree with an
//! isolated `CARGO_TARGET_DIR`, executes budgeted v0 verification passes
//! (`cargo xtask verify` and bounded `cargo xtask dst`), appends typed
//! [`symbiote_babl::SignalEvent`] observations to a local `babl-f` JSONL signal
//! log, preempts cleanly when a newer commit arrives mid-cycle, and removes
//! scratch worktrees deterministically on startup, preemption, and exit.

use core::fmt::Write as _;
use core::num::{NonZeroU8, NonZeroU32};
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use serde_json::json;
use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ProcessError,
    ProcessFailure, ProcessRunner, ProgramName, SharedBuildCacheMode, WorkingDir,
};
use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, FormatVersion, GitOid, LinkedTags,
    ObservationPayload, PreventionLayer, SignalBody, SignalEvent, SignalEventParams, SignalLog,
    SignalSource, SignalSummary, UnsupportedFormatVersion, WorkStratum,
};
use symbiote_event_log::EventId;
use symbiote_runtime::sync_probe::sync_data;
use symbiote_runtime::{ClockPort, DrainWaitKind, DrainWaitPort, TempIdPort};

use crate::cli::{OutputFormat, PollIntervalMs, SeedCount};
use crate::session::AppError;

/// Prefix for scratch detached worktree directories created under `scratch_dir`.
pub const WATCH_WORKTREE_PREFIX: &str = "symbiote-watch-wt-";

/// Prefix for isolated `CARGO_TARGET_DIR` directories created under `scratch_dir`.
pub const WATCH_TARGET_PREFIX: &str = "symbiote-watch-target-";

/// Default file name of the append-only `babl-f` JSONL signal log inside `scratch_dir`.
pub const WATCH_SIGNAL_LOG_FILE_NAME: &str = "babl-f-signals.jsonl";

/// Bounded per-pass wall-clock budget in seconds (`1..=3_600`), aliasing [`CliTimeoutSecs`].
pub type WatchPassBudgetSecs = CliTimeoutSecs;

verin::verus! {
    /// Default Git ref watched by `sym watch` (`"main"`).
    pub const DEFAULT_WATCH_REF: &str = "main";

    /// Default repository path watched by `sym watch` (`"."`).
    pub const DEFAULT_WATCH_REPO: &str = ".";

    /// Default poll interval in milliseconds between watch cycles (`2_000`).
    pub const DEFAULT_WATCH_POLL_MS: u16 = 2_000;

    /// Default per-pass wall-clock budget in seconds (`300`).
    pub const DEFAULT_WATCH_PASS_BUDGET_SECS: u16 = 300;

    /// Maximum per-pass wall-clock budget in seconds (`3_600`).
    pub const MAX_WATCH_PASS_BUDGET_SECS: u16 = 3_600;

    /// Default bounded DST seed count executed per commit (`25`).
    pub const DEFAULT_WATCH_DST_SEEDS: u32 = 25;

    /// Default verification passes executed per commit (`2`: static verify and bounded DST).
    pub const DEFAULT_WATCH_MAX_PASSES: u8 = 2;

    /// Maximum verification passes executed per commit (`2`).
    pub const MAX_WATCH_PASSES: u8 = 2;

    /// Maximum bounded poll cycles (`100_000`).
    pub const MAX_WATCH_CYCLES: u32 = 100_000;

    /// Dedicated `EventLog` producer identifier for local `sym watch` signals (`7`).
    pub const WATCH_PRODUCER_ID: u16 = 7;

    /// Formal proof that every `sym watch` default constant lies strictly within
    /// its corresponding `verin` domain bound.
    pub(crate) proof fn lemma_watch_defaults_in_bounds()
        ensures
            1 <= DEFAULT_WATCH_POLL_MS && DEFAULT_WATCH_POLL_MS <= 60_000,
            1 <= DEFAULT_WATCH_PASS_BUDGET_SECS
                && DEFAULT_WATCH_PASS_BUDGET_SECS <= MAX_WATCH_PASS_BUDGET_SECS,
            1 <= DEFAULT_WATCH_DST_SEEDS && DEFAULT_WATCH_DST_SEEDS <= 100_000,
            1 <= DEFAULT_WATCH_MAX_PASSES && DEFAULT_WATCH_MAX_PASSES <= MAX_WATCH_PASSES,
            1 <= MAX_WATCH_CYCLES && MAX_WATCH_CYCLES <= 100_000,
            1 <= WATCH_PRODUCER_ID && WATCH_PRODUCER_ID <= 65_535,
    {
    }
}

/// Typed error returned when a Git ref name violates safety checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
#[error("git ref must not start with `-`, start or end with `/`, or contain `..` or `//`")]
pub struct SafeGitRefError;

/// Pure `verin` predicate rejecting option-injection (`-`) and traversal (`..`) Git refs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SafeGitRef;

impl verin::Predicate<str> for SafeGitRef {
    type Error = SafeGitRefError;

    fn check(value: &str) -> Result<(), Self::Error> {
        if value.starts_with('-')
            || value.starts_with('/')
            || value.ends_with('/')
            || value.contains("..")
            || value.contains("//")
        {
            Err(SafeGitRefError)
        } else {
            Ok(())
        }
    }
}

/// Validated safe local Git ref name (`1..=256` ASCII ref bytes, no leading `-` or `..`).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=256),
    each_char(ascii_alphanumeric | '/' | '-' | '_' | '.'),
    predicate(SafeGitRef),
    error_copy
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitRefName(String);

/// Validated non-empty path to the watched local Git repository (`1..=4096` printable bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=4096), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WatchRepoPath(String);

/// Validated non-empty path to the scratch directory holding detached worktrees (`1..=4096` printable bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=4096), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WatchScratchDir(String);

/// Validated non-empty path to the append-only `babl-f` JSONL signal log (`1..=4096` printable bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=4096), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SignalLogPath(String);

/// Bounded verification pass count executed per commit (`1..=2`).
///
/// Backed by [`NonZeroU8`] so `0` is unrepresentable in layout and
/// `Option<WatchMaxPasses>` carries zero size overhead.
#[verin::domain(1..=2)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WatchMaxPasses(NonZeroU8);

const _: () = assert!(core::mem::size_of::<Option<WatchMaxPasses>>() == core::mem::size_of::<u8>());

/// Bounded watch poll cycle limit (`1..=100_000`).
///
/// Backed by [`NonZeroU32`] so `0` is unrepresentable in layout and
/// `Option<WatchMaxCycles>` carries zero size overhead.
#[verin::domain(1..=100_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WatchMaxCycles(NonZeroU32);

const _: () =
    assert!(core::mem::size_of::<Option<WatchMaxCycles>>() == core::mem::size_of::<u32>());

/// Closed two-variant classification of v0 `sym watch` verification passes.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WatchPassKind {
    /// Deterministic static repository verification (`cargo xtask verify`).
    #[verin(wire = "static_verify")]
    StaticVerify,
    /// Bounded Deterministic Simulation Testing sweep (`cargo xtask dst --profile bounded`).
    #[verin(wire = "dst_sweep")]
    DstSweep,
}

/// Closed four-state outcome of one `sym watch` verification pass.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WatchPassOutcome {
    /// Verification command exited with status `0`.
    #[verin(wire = "passed")]
    Passed,
    /// Verification command exited with non-zero status or process error.
    #[verin(wire = "failed")]
    Failed,
    /// Verification command exceeded its configured [`WatchPassBudgetSecs`].
    #[verin(wire = "timed_out")]
    TimedOut,
    /// Pass was preempted before completion by a newer commit OID or interrupt.
    #[verin(wire = "preempted")]
    Preempted,
}

/// Closed three-state termination reason for a `sym watch` run.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WatchStopReason {
    /// Completed a single evaluation cycle under `--once`.
    #[verin(wire = "completed_once")]
    CompletedOnce,
    /// Reached the bounded `--max-cycles` limit.
    #[verin(wire = "max_cycles_reached")]
    MaxCyclesReached,
    /// Exited cleanly after cooperative interrupt (`SIGINT`/`SIGTERM`).
    #[verin(wire = "interrupted")]
    Interrupted,
}

verin::verus! {
    /// Closed cycle termination policy for `sym watch`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum WatchCycleLimit {
        /// Evaluate the current ref tip once and exit cleanly (`--once`).
        Once,
        /// Execute at most `N` poll cycles before exiting cleanly (`--max-cycles <N>`).
        Bounded(WatchMaxCycles),
        /// Poll continuously until cooperative interrupt (`SIGINT`/`SIGTERM`).
        UntilInterrupted,
    }

    impl WatchMaxPasses {
        /// Return the underlying pass count as `u8` (`1..=2`).
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self@,
                1 <= out && out <= MAX_WATCH_PASSES,
        {
            self.as_inner().get()
        }

        /// Return `true` iff the pass budget includes bounded DST sweep after static verify.
        #[inline]
        #[must_use]
        pub const fn includes_dst(self) -> (out: bool)
            ensures
                out <==> self@ == 2,
        {
            self.as_u8() == 2
        }
    }

    impl WatchMaxCycles {
        /// Return the underlying cycle ceiling as `u32` (`1..=100_000`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= MAX_WATCH_CYCLES,
        {
            self.as_inner().get()
        }
    }

    impl WatchPassKind {
        /// Map this verification pass to its authorized [`SignalSource`].
        #[inline]
        #[must_use]
        pub const fn signal_source(self) -> (out: SignalSource)
            ensures
                self == Self::StaticVerify <==> out == SignalSource::StaticVerify,
                self == Self::DstSweep <==> out == SignalSource::DstSweep,
                out.spec_is_automated(),
        {
            match self {
                Self::StaticVerify => SignalSource::StaticVerify,
                Self::DstSweep => SignalSource::DstSweep,
            }
        }

        /// Map this verification pass to its governing [`WorkStratum`].
        #[inline]
        #[must_use]
        pub const fn work_stratum(self) -> (out: WorkStratum)
            ensures
                self == Self::StaticVerify <==> out == WorkStratum::L3,
                self == Self::DstSweep <==> out == WorkStratum::L2,
        {
            match self {
                Self::StaticVerify => WorkStratum::L3,
                Self::DstSweep => WorkStratum::L2,
            }
        }

        /// Map this verification pass to its target [`PreventionLayer`].
        #[inline]
        #[must_use]
        pub const fn prevention_layer(self) -> (out: PreventionLayer)
            ensures
                self == Self::StaticVerify <==> out == PreventionLayer::DeterministicTool,
                self == Self::DstSweep <==> out == PreventionLayer::Evaluation,
        {
            match self {
                Self::StaticVerify => PreventionLayer::DeterministicTool,
                Self::DstSweep => PreventionLayer::Evaluation,
            }
        }

        /// Verify that every [`WatchPassKind`] is authorized to emit [`ClaimStatus::Observed`].
        #[inline]
        #[must_use]
        pub const fn authorizes_observed(self) -> (out: bool)
            ensures
                out,
        {
            self.signal_source().allows_status(ClaimStatus::Observed)
        }
    }

    impl WatchPassOutcome {
        /// Return `true` iff this outcome emits a [`ClaimStatus::Observed`] `SignalEvent`.
        #[inline]
        #[must_use]
        pub const fn emits_signal(self) -> (out: bool)
            ensures
                out <==> self != Self::Preempted,
        {
            !matches!(self, Self::Preempted)
        }

        /// Return `true` iff this pass exited cleanly with status `0`.
        #[inline]
        #[must_use]
        pub const fn is_passed(self) -> (out: bool)
            ensures
                out <==> self == Self::Passed,
        {
            matches!(self, Self::Passed)
        }
    }

    impl WatchCycleLimit {
        /// Decide whether the watch loop must halt after `completed_cycles`
        /// given cooperative `interrupted` state.
        #[inline]
        #[must_use]
        pub const fn stop_reason_after_cycle(
            self,
            completed_cycles: u32,
            interrupted: bool,
        ) -> (out: Option<WatchStopReason>)
            ensures
                interrupted ==> out == Some(WatchStopReason::Interrupted),
                (!interrupted && self == Self::Once && completed_cycles >= 1)
                    ==> out == Some(WatchStopReason::CompletedOnce),
                (!interrupted && self == Self::Once && completed_cycles == 0)
                    ==> out.is_none(),
                (!interrupted && self == Self::UntilInterrupted)
                    ==> out.is_none(),
                match self {
                    Self::Bounded(limit) if !interrupted => {
                        (completed_cycles >= limit@
                            ==> out == Some(WatchStopReason::MaxCyclesReached))
                            && (completed_cycles < limit@ ==> out.is_none())
                    }
                    _ => true,
                },
        {
            if interrupted {
                return Some(WatchStopReason::Interrupted);
            }
            match self {
                Self::Once => {
                    if completed_cycles >= 1 {
                        Some(WatchStopReason::CompletedOnce)
                    } else {
                        None
                    }
                }
                Self::Bounded(limit) => {
                    if completed_cycles >= limit.as_u32() {
                        Some(WatchStopReason::MaxCyclesReached)
                    } else {
                        None
                    }
                }
                Self::UntilInterrupted => None,
            }
        }
    }
}

impl Default for WatchCycleLimit {
    #[inline]
    fn default() -> Self {
        Self::UntilInterrupted
    }
}

/// Validated options for the `sym watch` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchOptions {
    /// Local Git ref watched for new commit OIDs (default `"main"`).
    pub git_ref: GitRefName,
    /// Path to the local Git repository to watch (default `"."`).
    pub repo_path: WatchRepoPath,
    /// Optional scratch root for detached worktrees and isolated `CARGO_TARGET_DIR`s.
    pub scratch_dir: Option<WatchScratchDir>,
    /// Optional path to the append-only `babl-f` JSONL signal log.
    pub signal_log_path: Option<SignalLogPath>,
    /// Poll interval in milliseconds between idle checks (`1..=60_000`).
    pub poll_ms: PollIntervalMs,
    /// Wall-clock budget in seconds per verification pass (`1..=3_600`).
    pub pass_budget_secs: WatchPassBudgetSecs,
    /// Bounded DST seed count passed to `cargo xtask dst --profile bounded --seeds <N>`.
    pub dst_seeds: SeedCount,
    /// Maximum verification passes executed per commit (`1` = verify only, `2` = verify + dst).
    pub max_passes: WatchMaxPasses,
    /// Cycle stop policy (`Once`, `Bounded`, or `UntilInterrupted`).
    pub cycle_limit: WatchCycleLimit,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

/// One versioned append-only line persisted in the local `babl-f` JSONL signal log.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "SignalLogRecordWireDto")]
pub struct SignalLogRecord {
    /// Explicit wire format discriminator (`FormatVersion::V1`).
    pub format_version: FormatVersion,
    /// Causal [`EventId`] admitting `event` into [`SignalLog`].
    pub event_id: EventId,
    /// Validated `symbiote-babl` [`SignalEvent`] payload (`format_version: 1`).
    pub event: SignalEvent,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SignalLogRecordWireDto {
    format_version: u8,
    event_id: EventId,
    event: SignalEvent,
}

impl TryFrom<SignalLogRecordWireDto> for SignalLogRecord {
    type Error = UnsupportedFormatVersion;

    fn try_from(dto: SignalLogRecordWireDto) -> Result<Self, Self::Error> {
        let format_version = FormatVersion::decode_wire(dto.format_version)?;
        Ok(Self { format_version, event_id: dto.event_id, event: dto.event })
    }
}

/// Observable execution outcome of one verification pass during `sym watch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchPassRecord {
    /// Exact immutable Git commit OID evaluated by this pass.
    pub commit_oid: GitOid,
    /// Verification pass kind (`StaticVerify` or `DstSweep`).
    pub pass: WatchPassKind,
    /// Outcome of this verification pass (`Passed`, `Failed`, `TimedOut`, or `Preempted`).
    pub outcome: WatchPassOutcome,
    /// Elapsed monotonic milliseconds measured through `ClockPort`.
    pub elapsed_ms: u64,
    /// Causal [`EventId`] emitted to the `babl-f` JSONL signal log, if any.
    pub event_id: Option<EventId>,
}

/// Observable summary returned when `sym watch` exits cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchReport {
    /// Watched local Git ref name.
    pub git_ref: GitRefName,
    /// Watched repository directory path.
    pub repo_path: WatchRepoPath,
    /// Resolved scratch root directory used for detached worktrees and isolated target dirs.
    pub scratch_dir: WatchScratchDir,
    /// Resolved append-only `babl-f` JSONL signal log path.
    pub signal_log_path: SignalLogPath,
    /// Reason why the watch loop exited.
    pub stop_reason: WatchStopReason,
    /// Total poll cycles executed.
    pub cycles_executed: u32,
    /// Total distinct commit evaluation runs started.
    pub commits_evaluated: u32,
    /// Total mid-cycle preemptions caused by a newer commit OID arriving on `git_ref`.
    pub preemptions: u32,
    /// Total `ClaimStatus::Observed` [`SignalEvent`] records appended to the JSONL signal log.
    pub signals_emitted: u32,
    /// Total scratch worktrees cleaned up across startup, preemption, and exit.
    pub cleaned_worktrees: u32,
    /// Most recent commit OID that completed all configured passes without preemption.
    pub last_completed_commit: Option<GitOid>,
    /// Ordered list of executed or preempted pass records.
    pub passes: Vec<WatchPassRecord>,
}

/// Active detached scratch worktree and isolated Cargo target directory pair.
struct ActiveScratchWorktree {
    worktree_path: PathBuf,
    worktree_dir: WorkingDir,
    target_path: PathBuf,
    target_dir: WorkingDir,
}

/// Outcome of running planned verification passes inside one pinned worktree.
struct CommitPassesOutcome {
    completed: bool,
    preempted_by: Option<GitOid>,
    emitted: u32,
    records: Vec<WatchPassRecord>,
}

pub(crate) fn parse_watch_working_dir(raw: String) -> Result<WorkingDir, AppError> {
    WorkingDir::try_new(raw).map_err(|err| AppError::InvalidConfig {
        field: "watch_working_dir",
        detail: err.to_string(),
    })
}

pub(crate) fn build_watch_command_spec(
    program: &str,
    args: Vec<String>,
    working_dir: Option<&str>,
) -> Result<CommandSpec, AppError> {
    let program = ProgramName::try_new(program.to_owned()).map_err(|err| {
        AppError::InvalidConfig { field: "watch_command", detail: err.to_string() }
    })?;
    let args = CommandArgs::try_new(args).map_err(|err| AppError::InvalidConfig {
        field: "watch_command_args",
        detail: err.to_string(),
    })?;
    let working_dir = match working_dir {
        Some(dir) => Some(parse_watch_working_dir(dir.to_owned())?),
        None => None,
    };
    Ok(CommandSpec { program, args, stdin: CommandStdin::empty(), working_dir })
}

pub(crate) fn parse_signal_summary(raw: String) -> Result<SignalSummary, AppError> {
    SignalSummary::try_new(raw).map_err(|err| AppError::InvalidConfig {
        field: "watch_signal_summary",
        detail: err.to_string(),
    })
}

pub(crate) fn build_causal_parents(ids: Vec<EventId>) -> Result<CausalParents, AppError> {
    CausalParents::try_new(ids).map_err(|err| AppError::InvalidConfig {
        field: "watch_causal_parents",
        detail: err.to_string(),
    })
}

pub(crate) fn parse_signal_event_params(
    params: SignalEventParams,
) -> Result<SignalEvent, AppError> {
    SignalEvent::try_new(params).map_err(|err| AppError::InvalidConfig {
        field: "watch_signal_event",
        detail: err.to_string(),
    })
}

pub(crate) fn next_watch_event_id(last_seq: u64) -> Result<EventId, AppError> {
    let next_seq = last_seq.saturating_add(1);
    EventId::try_new(WATCH_PRODUCER_ID, next_seq)
        .map_err(|err| AppError::InvalidConfig { field: "watch_event_id", detail: err.to_string() })
}

pub(crate) fn encode_observation_record_json(
    event_id: EventId,
    event: &SignalEvent,
    summary: &SignalSummary,
    target_layer: PreventionLayer,
) -> String {
    let parents: Vec<serde_json::Value> = event
        .causal_parents()
        .as_slice()
        .iter()
        .map(|parent| json!({ "producer": *parent.producer(), "seq": *parent.seq() }))
        .collect();
    let value = json!({
        "format_version": FormatVersion::V1.as_inner().get(),
        "event_id": {
            "producer": *event_id.producer(),
            "seq": *event_id.seq(),
        },
        "event": {
            "format_version": event.format_version().as_inner().get(),
            "source": event.source().as_str(),
            "stratum": event.stratum().as_str(),
            "status": event.status().as_str(),
            "commit_oid": event.commit_oid().as_str(),
            "affected_crates": [],
            "linked_tags": [],
            "causal_parents": parents,
            "body": {
                "kind": "observation",
                "summary": summary.as_str(),
                "target_layer": target_layer.as_str(),
            },
        },
    });
    value.to_string()
}

pub(crate) fn write_signal_line(writer: &mut dyn io::Write, line: &str) -> Result<(), AppError> {
    writeln!(writer, "{line}").map_err(|err| AppError::Io {
        operation: "append watch signal log",
        detail: err.to_string(),
    })
}

fn create_dir_checked(path: &Path, operation: &'static str) -> Result<(), AppError> {
    fs::create_dir_all(path).map_err(|err| AppError::Io { operation, detail: err.to_string() })
}

/// Parse a `babl-f` JSONL signal log from UTF-8 text and admit every line into
/// a causal [`SignalLog`], failing closed on any unsupported `format_version`,
/// unknown field, domain violation, or causal admission refusal.
///
/// # Errors
///
/// Returns [`AppError`] when any non-empty JSONL line fails fail-closed decoding
/// or [`SignalLog::admit`] refuses causal admission.
pub fn parse_and_replay_signal_log(
    jsonl: &str,
) -> Result<(Vec<SignalLogRecord>, SignalLog), AppError> {
    let mut records = Vec::new();
    let mut log = SignalLog::with_defaults();
    for (idx, line) in jsonl.lines().enumerate() {
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        let record: SignalLogRecord =
            serde_json::from_str(trimmed).map_err(|err| AppError::InvalidConfig {
                field: "signal_log",
                detail: format!("invalid signal log line {}: {err}", idx + 1),
            })?;
        drop(log.admit(record.event_id, record.event.clone()).map_err(|refusal| {
            AppError::InvalidConfig {
                field: "signal_log",
                detail: format!("signal log line {} refused by SignalLog: {refusal:?}", idx + 1),
            }
        })?);
        records.push(record);
    }
    Ok((records, log))
}

/// Load and replay an existing `babl-f` JSONL signal log file from disk.
///
/// Returns an empty list and empty [`SignalLog`] when `path` does not yet exist.
///
/// # Errors
///
/// Returns [`AppError::Io`] on filesystem read failure or
/// [`AppError::InvalidConfig`] when existing content fails fail-closed decoding
/// or causal admission.
pub fn load_signal_log(path: &Path) -> Result<(Vec<SignalLogRecord>, SignalLog), AppError> {
    if !path.exists() {
        return Ok((Vec::new(), SignalLog::with_defaults()));
    }
    let content = fs::read_to_string(path).map_err(|err| AppError::Io {
        operation: "read watch signal log",
        detail: err.to_string(),
    })?;
    parse_and_replay_signal_log(&content)
}

pub(crate) fn write_signal_line_file(file: &mut File, line: &str) -> Result<(), AppError> {
    write_signal_line(file, line)
}

pub(crate) fn append_signal_line_with_io(
    path: &Path,
    line: &str,
    write_fn: fn(&mut File, &str) -> Result<(), AppError>,
    sync_fn: fn(&File) -> io::Result<()>,
) -> Result<(), AppError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_dir_checked(parent, "create signal log parent directory")?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path).map_err(|err| {
        AppError::Io { operation: "open watch signal log", detail: err.to_string() }
    })?;
    write_fn(&mut file, line)?;
    sync_fn(&file)
        .map_err(|err| AppError::Io { operation: "sync watch signal log", detail: err.to_string() })
}

pub(crate) fn parse_watch_scratch_dir(raw: String) -> Result<WatchScratchDir, AppError> {
    WatchScratchDir::try_new(raw)
        .map_err(|err| AppError::InvalidConfig { field: "scratch_dir", detail: err.to_string() })
}

pub(crate) fn parse_signal_log_path(raw: String) -> Result<SignalLogPath, AppError> {
    SignalLogPath::try_new(raw)
        .map_err(|err| AppError::InvalidConfig { field: "signal_log", detail: err.to_string() })
}

fn resolve_scratch_dir(
    options: &WatchOptions,
    temp_id: &dyn TempIdPort,
) -> Result<WatchScratchDir, AppError> {
    if let Some(dir) = &options.scratch_dir {
        return Ok(dir.clone());
    }
    let default_path = temp_id.temp_dir().join("symbiote-watch");
    parse_watch_scratch_dir(default_path.to_string_lossy().into_owned())
}

fn resolve_signal_log_path(
    options: &WatchOptions,
    scratch_dir: &WatchScratchDir,
) -> Result<SignalLogPath, AppError> {
    if let Some(path) = &options.signal_log_path {
        return Ok(path.clone());
    }
    let default_path = Path::new(scratch_dir.as_str()).join(WATCH_SIGNAL_LOG_FILE_NAME);
    parse_signal_log_path(default_path.to_string_lossy().into_owned())
}

pub(crate) fn run_git_command_with_program(
    runner: &mut dyn ProcessRunner,
    program: &str,
    repo_path: &WatchRepoPath,
    args: Vec<String>,
    timeout: CliTimeoutSecs,
) -> Result<String, AppError> {
    let mut full_args = Vec::with_capacity(args.len() + 2);
    full_args.push("-C".to_owned());
    full_args.push(repo_path.as_str().to_owned());
    full_args.extend(args);
    let spec = build_watch_command_spec(program, full_args, None)?;
    let output = runner
        .run_with_timeout(&spec, timeout)
        .map_err(|err| AppError::Io { operation: "run git command", detail: err.to_string() })?;
    if !output.exit.is_success() {
        let stderr = output.stderr.trim_ascii();
        return Err(AppError::Io {
            operation: "run git command",
            detail: format!("git exited with {}: {stderr}", output.exit),
        });
    }
    Ok(output.stdout)
}

fn run_git_command(
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    args: Vec<String>,
    timeout: CliTimeoutSecs,
) -> Result<String, AppError> {
    run_git_command_with_program(runner, "git", repo_path, args, timeout)
}

fn resolve_ref_commit_oid(
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    git_ref: &GitRefName,
    timeout: CliTimeoutSecs,
) -> Result<GitOid, AppError> {
    let rev = format!("{}^{{commit}}", git_ref.as_str());
    let stdout = run_git_command(
        runner,
        repo_path,
        vec!["rev-parse".to_owned(), "--verify".to_owned(), rev],
        timeout,
    )?;
    GitOid::try_new(&stdout).map_err(|err| AppError::InvalidConfig {
        field: "git_ref",
        detail: format!("invalid commit OID from git rev-parse: {err}"),
    })
}

fn cleanup_worktree_path(
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    worktree_path: &Path,
    target_dir: &Path,
    timeout: CliTimeoutSecs,
) {
    let wt_str = worktree_path.to_string_lossy().into_owned();
    drop(run_git_command(
        runner,
        repo_path,
        vec!["worktree".to_owned(), "remove".to_owned(), "--force".to_owned(), wt_str],
        timeout,
    ));
    drop(fs::remove_dir_all(worktree_path));
    drop(fs::remove_dir_all(target_dir));
    drop(run_git_command(
        runner,
        repo_path,
        vec!["worktree".to_owned(), "prune".to_owned()],
        timeout,
    ));
}

fn cleanup_stale_scratch_worktrees(
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    scratch_dir: &Path,
    timeout: CliTimeoutSecs,
) -> Result<u32, AppError> {
    if !scratch_dir.exists() {
        create_dir_checked(scratch_dir, "create watch scratch directory")?;
        return Ok(0);
    }
    let entries = fs::read_dir(scratch_dir).map_err(|err| AppError::Io {
        operation: "read watch scratch directory",
        detail: err.to_string(),
    })?;
    let mut stale_worktrees = Vec::new();
    let mut stale_targets = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(WATCH_WORKTREE_PREFIX) {
            stale_worktrees.push(entry.path());
        } else if name.starts_with(WATCH_TARGET_PREFIX) {
            stale_targets.push(entry.path());
        }
    }
    stale_worktrees.sort();
    stale_targets.sort();

    let mut cleaned = 0u32;
    for wt in &stale_worktrees {
        let wt_str = wt.to_string_lossy().into_owned();
        drop(run_git_command(
            runner,
            repo_path,
            vec!["worktree".to_owned(), "remove".to_owned(), "--force".to_owned(), wt_str],
            timeout,
        ));
        drop(fs::remove_dir_all(wt));
        cleaned = cleaned.saturating_add(1);
    }
    for target in &stale_targets {
        drop(fs::remove_dir_all(target));
    }
    if cleaned > 0 {
        drop(run_git_command(
            runner,
            repo_path,
            vec!["worktree".to_owned(), "prune".to_owned()],
            timeout,
        ));
    }
    Ok(cleaned)
}

fn pin_detached_worktree(
    runner: &mut dyn ProcessRunner,
    repo_path: &WatchRepoPath,
    scratch_dir: &Path,
    commit_oid: &GitOid,
    temp_id: &dyn TempIdPort,
    timeout: CliTimeoutSecs,
) -> Result<ActiveScratchWorktree, AppError> {
    let short_oid = &commit_oid.as_str()[..12];
    let suffix = format!("{short_oid}-{}-{}", temp_id.owner_id().get(), temp_id.next_seq());
    let worktree_path = scratch_dir.join(format!("{WATCH_WORKTREE_PREFIX}{suffix}"));
    let target_path = scratch_dir.join(format!("{WATCH_TARGET_PREFIX}{suffix}"));
    let worktree_dir = parse_watch_working_dir(worktree_path.to_string_lossy().into_owned())?;
    let target_dir = parse_watch_working_dir(target_path.to_string_lossy().into_owned())?;
    create_dir_checked(&target_path, "create isolated watch target directory")?;
    let add_result = run_git_command(
        runner,
        repo_path,
        vec![
            "worktree".to_owned(),
            "add".to_owned(),
            "--detach".to_owned(),
            worktree_dir.as_str().to_owned(),
            commit_oid.as_str().to_owned(),
        ],
        timeout,
    );
    if let Err(err) = add_result {
        cleanup_worktree_path(runner, repo_path, &worktree_path, &target_path, timeout);
        return Err(err);
    }
    Ok(ActiveScratchWorktree { worktree_path, worktree_dir, target_path, target_dir })
}

fn pass_command_args(pass: WatchPassKind, dst_seeds: SeedCount) -> CommandArgs {
    match pass {
        WatchPassKind::StaticVerify => {
            CommandArgs::from_array(["xtask".to_owned(), "verify".to_owned()])
        }
        WatchPassKind::DstSweep => CommandArgs::from_array([
            "xtask".to_owned(),
            "dst".to_owned(),
            "--profile".to_owned(),
            "bounded".to_owned(),
            "--seeds".to_owned(),
            dst_seeds.as_u32().to_string(),
        ]),
    }
}

fn format_pass_summary(
    pass: WatchPassKind,
    outcome: WatchPassOutcome,
    commit_oid: &GitOid,
    detail: Option<&str>,
) -> String {
    let short_oid = &commit_oid.as_str()[..12];
    let mut summary =
        format!("sym watch {} {} on commit {}", pass.as_str(), outcome.as_str(), short_oid);
    if let Some(extra) = detail {
        let single_line: String = extra.chars().filter(|ch| !ch.is_control()).take(200).collect();
        let trimmed = single_line.trim_ascii();
        if !trimmed.is_empty() {
            let _ = write!(summary, ": {trimmed}");
        }
    }
    summary
}

fn run_verification_pass(
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    cargo_program: &ProgramName,
    active: &ActiveScratchWorktree,
    pass: WatchPassKind,
    options: &WatchOptions,
    interrupt: &AtomicBool,
) -> (WatchPassOutcome, u64, Option<String>) {
    let spec = CommandSpec {
        program: cargo_program.clone(),
        args: pass_command_args(pass, options.dst_seeds),
        stdin: CommandStdin::empty(),
        working_dir: Some(active.worktree_dir.clone()),
    };
    let env_policy = ChildEnvPolicy::minimal()
        .with_build_cache(SharedBuildCacheMode::SharedTargetDir(active.target_dir.clone()));

    let started = clock.now();
    let run_result = runner.run_with_env_policy(
        &spec,
        &env_policy,
        Some(options.pass_budget_secs),
        Some(options.pass_budget_secs.as_millis()),
        Some(interrupt),
    );
    let elapsed_ms = clock.now().saturating_duration_since(started);

    let (outcome, detail) = match run_result {
        Ok(None) => (WatchPassOutcome::Preempted, None),
        Ok(Some(output)) if output.exit.is_success() => (WatchPassOutcome::Passed, None),
        Ok(Some(output)) => {
            let excerpt = if output.stderr.trim_ascii().is_empty() {
                format!("exited with {}", output.exit)
            } else {
                output.stderr
            };
            (WatchPassOutcome::Failed, Some(excerpt))
        }
        Err(failure) => match failure {
            ProcessFailure::Terminal(ProcessError::TimedOut { timeout })
            | ProcessFailure::Unconfirmed { error: ProcessError::TimedOut { timeout }, .. } => (
                WatchPassOutcome::TimedOut,
                Some(format!("exceeded pass budget of {}s", timeout.as_u16())),
            ),
            ProcessFailure::Terminal(err) | ProcessFailure::Unconfirmed { error: err, .. } => {
                (WatchPassOutcome::Failed, Some(err.to_string()))
            }
        },
    };
    (outcome, elapsed_ms, detail)
}

pub(crate) fn emit_signal_record_from_parts(
    signal_log_path: &Path,
    last_seq: &mut u64,
    commit_oid: &GitOid,
    pass: WatchPassKind,
    status: ClaimStatus,
    summary_raw: String,
    parent_ids: Vec<EventId>,
) -> Result<EventId, AppError> {
    let event_id = next_watch_event_id(*last_seq)?;
    let summary = parse_signal_summary(summary_raw)?;
    let causal_parents = build_causal_parents(parent_ids)?;
    let target_layer = pass.prevention_layer();
    let event = parse_signal_event_params(SignalEventParams {
        format_version: FormatVersion::V1,
        source: pass.signal_source(),
        stratum: pass.work_stratum(),
        status,
        commit_oid: commit_oid.clone(),
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents,
        body: SignalBody::Observation(ObservationPayload {
            summary: summary.clone(),
            target_layer: Some(target_layer),
            witness: None,
        }),
    })?;
    let line = encode_observation_record_json(event_id, &event, &summary, target_layer);
    append_signal_line_with_io(signal_log_path, &line, write_signal_line_file, sync_data)?;
    *last_seq = *event_id.seq();
    Ok(event_id)
}

fn emit_pass_signal(
    signal_log_path: &Path,
    last_seq: &mut u64,
    commit_oid: &GitOid,
    pass: WatchPassKind,
    outcome: WatchPassOutcome,
    detail: Option<&str>,
    causal_parent: Option<EventId>,
) -> Result<EventId, AppError> {
    let summary_raw = format_pass_summary(pass, outcome, commit_oid, detail);
    emit_signal_record_from_parts(
        signal_log_path,
        last_seq,
        commit_oid,
        pass,
        ClaimStatus::Observed,
        summary_raw,
        causal_parent.into_iter().collect(),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper encapsulating pinned-worktree pass execution so the caller enforces one RAII cleanup path"
)]
fn run_commit_passes(
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    cargo_program: &ProgramName,
    active: &ActiveScratchWorktree,
    commit_oid: &GitOid,
    options: &WatchOptions,
    log_path: &Path,
    last_seq: &mut u64,
    interrupt: &AtomicBool,
) -> Result<CommitPassesOutcome, AppError> {
    let mut planned = Vec::with_capacity(2);
    planned.push(WatchPassKind::StaticVerify);
    if options.max_passes.includes_dst() {
        planned.push(WatchPassKind::DstSweep);
    }

    let mut completed = true;
    let mut preempted_by = None;
    let mut emitted = 0u32;
    let mut prior_pass_event: Option<EventId> = None;
    let mut records = Vec::with_capacity(planned.len());

    for (pass_idx, pass) in planned.into_iter().enumerate() {
        if pass_idx > 0 {
            if interrupt.load(Ordering::Acquire) {
                completed = false;
                break;
            }
            let latest_oid = resolve_ref_commit_oid(
                runner,
                &options.repo_path,
                &options.git_ref,
                options.pass_budget_secs,
            )?;
            if latest_oid != *commit_oid {
                records.push(WatchPassRecord {
                    commit_oid: commit_oid.clone(),
                    pass,
                    outcome: WatchPassOutcome::Preempted,
                    elapsed_ms: 0,
                    event_id: None,
                });
                preempted_by = Some(latest_oid);
                completed = false;
                break;
            }
        }

        let (outcome, elapsed_ms, detail) =
            run_verification_pass(runner, clock, cargo_program, active, pass, options, interrupt);

        let event_id = if outcome.emits_signal() {
            let id = emit_pass_signal(
                log_path,
                last_seq,
                commit_oid,
                pass,
                outcome,
                detail.as_deref(),
                prior_pass_event,
            )?;
            emitted = emitted.saturating_add(1);
            prior_pass_event = Some(id);
            Some(id)
        } else {
            completed = false;
            None
        };

        records.push(WatchPassRecord {
            commit_oid: commit_oid.clone(),
            pass,
            outcome,
            elapsed_ms,
            event_id,
        });

        if !outcome.emits_signal() {
            break;
        }
    }

    Ok(CommitPassesOutcome { completed, preempted_by, emitted, records })
}

/// Execute `sym watch` using injectable [`ProcessRunner`], [`ClockPort`],
/// [`TempIdPort`], [`DrainWaitPort`], and cooperative interrupt flag seams.
///
/// # Errors
///
/// Returns [`AppError`] when resolving scratch/log paths, loading an existing
/// signal log, resolving the watched Git ref, pinning a detached worktree, or
/// appending to the `babl-f` JSONL signal log fails.
pub fn execute_watch_with_ports<R, Clk, T, W>(
    options: &WatchOptions,
    runner: &mut R,
    clock: &Clk,
    temp_id: &T,
    drain_wait: &W,
    interrupt: &AtomicBool,
) -> Result<WatchReport, AppError>
where
    R: ProcessRunner,
    Clk: ClockPort + ?Sized,
    T: TempIdPort + ?Sized,
    W: DrainWaitPort + ?Sized,
{
    execute_watch_dyn(options, runner, &clock, &temp_id, &drain_wait, interrupt)
}

#[expect(
    clippy::too_many_arguments,
    reason = "single internal helper pairing detached-worktree pin, pass execution, and unconditional cleanup"
)]
fn evaluate_pinned_commit(
    options: &WatchOptions,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    cargo_program: &ProgramName,
    scratch_path: &Path,
    log_path: &Path,
    commit_oid: &GitOid,
    last_seq: &mut u64,
    interrupt: &AtomicBool,
) -> Result<CommitPassesOutcome, AppError> {
    let active = pin_detached_worktree(
        runner,
        &options.repo_path,
        scratch_path,
        commit_oid,
        temp_id,
        options.pass_budget_secs,
    )?;
    let eval_result = run_commit_passes(
        runner,
        clock,
        cargo_program,
        &active,
        commit_oid,
        options,
        log_path,
        last_seq,
        interrupt,
    );
    cleanup_worktree_path(
        runner,
        &options.repo_path,
        &active.worktree_path,
        &active.target_path,
        options.pass_budget_secs,
    );
    eval_result
}

pub(crate) fn execute_watch_dyn_with_cargo(
    options: &WatchOptions,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    drain_wait: &dyn DrainWaitPort,
    interrupt: &AtomicBool,
    cargo_bin: &str,
) -> Result<WatchReport, AppError> {
    let cargo_program = ProgramName::try_new(cargo_bin.to_owned()).map_err(|err| {
        AppError::InvalidConfig { field: "watch_command", detail: err.to_string() }
    })?;
    let scratch_dir = resolve_scratch_dir(options, temp_id)?;
    let signal_log_path = resolve_signal_log_path(options, &scratch_dir)?;
    let scratch_path = Path::new(scratch_dir.as_str());
    let log_path = Path::new(signal_log_path.as_str());

    let (existing_records, _) = load_signal_log(log_path)?;
    let mut last_seq = existing_records
        .iter()
        .filter(|rec| *rec.event_id.producer() == WATCH_PRODUCER_ID)
        .map(|rec| *rec.event_id.seq())
        .max()
        .unwrap_or(0);

    let mut cleaned_worktrees = cleanup_stale_scratch_worktrees(
        runner,
        &options.repo_path,
        scratch_path,
        options.pass_budget_secs,
    )?;

    let mut cycles_executed = 0u32;
    let mut commits_evaluated = 0u32;
    let mut preemptions = 0u32;
    let mut signals_emitted = 0u32;
    let mut last_completed_commit: Option<GitOid> = None;
    let mut passes = Vec::new();
    let mut pending_commit: Option<GitOid> = None;

    let stop_reason = loop {
        if interrupt.load(Ordering::Acquire) {
            break WatchStopReason::Interrupted;
        }
        let commit_oid = match pending_commit.take() {
            Some(preempted_oid) => preempted_oid,
            None => resolve_ref_commit_oid(
                runner,
                &options.repo_path,
                &options.git_ref,
                options.pass_budget_secs,
            )?,
        };
        cycles_executed = cycles_executed.saturating_add(1);

        if last_completed_commit.as_ref() != Some(&commit_oid) {
            commits_evaluated = commits_evaluated.saturating_add(1);
            let eval = evaluate_pinned_commit(
                options,
                runner,
                clock,
                temp_id,
                &cargo_program,
                scratch_path,
                log_path,
                &commit_oid,
                &mut last_seq,
                interrupt,
            )?;
            cleaned_worktrees = cleaned_worktrees.saturating_add(1);
            signals_emitted = signals_emitted.saturating_add(eval.emitted);
            passes.extend(eval.records);
            if let Some(newer) = eval.preempted_by {
                preemptions = preemptions.saturating_add(1);
                pending_commit = Some(newer);
            }
            if eval.completed {
                last_completed_commit = Some(commit_oid);
            }
        }

        if let Some(reason) = options
            .cycle_limit
            .stop_reason_after_cycle(cycles_executed, interrupt.load(Ordering::Acquire))
        {
            break reason;
        }
        if pending_commit.is_none() {
            drain_wait
                .wait(DrainWaitKind::BlockedPoll, Duration::from_millis(options.poll_ms.as_u64()));
        }
    };

    Ok(WatchReport {
        git_ref: options.git_ref.clone(),
        repo_path: options.repo_path.clone(),
        scratch_dir,
        signal_log_path,
        stop_reason,
        cycles_executed,
        commits_evaluated,
        preemptions,
        signals_emitted,
        cleaned_worktrees,
        last_completed_commit,
        passes,
    })
}

pub(crate) fn execute_watch_dyn(
    options: &WatchOptions,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    drain_wait: &dyn DrainWaitPort,
    interrupt: &AtomicBool,
) -> Result<WatchReport, AppError> {
    execute_watch_dyn_with_cargo(options, runner, clock, temp_id, drain_wait, interrupt, "cargo")
}

#[cfg(test)]
#[path = "../tests/unit/watch.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/watch.rs"]
mod proptests;
