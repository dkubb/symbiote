//! Composition root and CLI/session policy library for the Symbiote Petri-net
//! agentic harness.
//!
//! Wires CLI argument validation, simulation commands, structured schema
//! export, provider-backed `Coordinator` execution, plan-runner budget and
//! publication policy, offline operator reconciliation, and read-only session
//! inspection.

#![forbid(unsafe_code)]

#[cfg(test)]
extern crate self as symbiote;

mod cli;
mod entry;
mod format;
mod plan_runner;
mod provenance;
mod reconcile;
mod session;
mod status;
mod telemetry;

pub use crate::entry::run_main;

use core::time::Duration;
use std::sync::atomic::AtomicBool;

use symbiote_adapter_cli::{
    ChildEnvPolicy, CliProviderKind, CliTimeoutSecs, CliWorkerPort, CommandSpec, ProcessError,
    ProcessFailure, ProcessOutput, ProcessRunner, ProcessSpawner, SpawnedProcess, StdProcessRunner,
};
pub use symbiote_adapter_cli::{CliExecutionMode, LivenessTimeoutSecs, SharedBuildCacheMode};
use symbiote_adapter_llm::{CurlHttpTransport, OpenResponsesWorkerPort};
use symbiote_runtime::{
    ClockDrainWait, ClockPort, DrainWaitPort, OsTempIdPort, SystemClock, TempIdPort,
};
#[cfg(feature = "sim")]
use symbiote_sim::{FaultProfile, run_hierarchical_splice_demo, run_seed_sweep};

struct DynProcessRunner<'a>(&'a mut dyn ProcessRunner);

impl ProcessRunner for DynProcessRunner<'_> {
    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        self.0.max_timeout()
    }

    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.0.run(spec)
    }

    fn run_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<ProcessOutput, ProcessError> {
        self.0.run_with_timeout(spec, timeout)
    }

    fn run_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<ProcessOutput, ProcessError> {
        self.0.run_with_budget(spec, timeout, budget_ms)
    }

    fn run_cancellable(
        &mut self,
        spec: &CommandSpec,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.0.run_cancellable(spec, cancelled)
    }

    fn run_cancellable_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.0.run_cancellable_with_timeout(spec, timeout, cancelled)
    }

    fn run_cancellable_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.0.run_cancellable_with_budget(spec, timeout, budget_ms, cancelled)
    }

    fn run_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.0.run_with_stop_handle(spec, timeout, budget_ms, cancelled)
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.0.run_with_env_policy(spec, env_policy, timeout, budget_ms, cancelled)
    }
}

struct ReadyProcessHandle(Option<ProcessOutput>);

impl SpawnedProcess for ReadyProcessHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        self.0
            .take()
            .map(Some)
            .ok_or_else(|| ProcessError::IoFailed("process handle already completed".to_owned()))
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        self.0 = None;
        Ok(())
    }
}

struct SyncRunnerSpawner<'a>(&'a mut dyn ProcessRunner);

impl ProcessSpawner for SyncRunnerSpawner<'_> {
    type Handle = ReadyProcessHandle;

    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        self.0.max_timeout()
    }

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        self.0.run(spec).map(|output| ReadyProcessHandle(Some(output)))
    }

    fn spawn_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<Self::Handle, ProcessError> {
        self.0.run_with_timeout(spec, timeout).map(|output| ReadyProcessHandle(Some(output)))
    }

    fn spawn_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<Self::Handle, ProcessError> {
        self.0
            .run_with_budget(spec, timeout, budget_ms)
            .map(|output| ReadyProcessHandle(Some(output)))
    }

    fn spawn_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        match self.0.run_with_stop_handle(spec, timeout, budget_ms, None)? {
            Some(output) => Ok(ReadyProcessHandle(Some(output))),
            None => Err(ProcessFailure::from_error(ProcessError::IoFailed(
                "process completed without captured output".to_owned(),
            ))),
        }
    }

    fn spawn_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        match self.0.run_with_env_policy(spec, env_policy, timeout, budget_ms, None)? {
            Some(output) => Ok(ReadyProcessHandle(Some(output))),
            None => Err(ProcessFailure::from_error(ProcessError::IoFailed(
                "process completed without captured output".to_owned(),
            ))),
        }
    }
}

fn execute_run_command_dyn(
    opts: &RunOptions,
    runner: &mut dyn ProcessRunner,
    env_get: &dyn Fn(&str) -> Option<String>,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
) -> Result<String, AppError> {
    let catalog_ids = starter_catalog_ids();
    let dyn_runner = DynProcessRunner(runner);
    let cli_kind = match opts.provider {
        ProviderChoice::Agy => Some(CliProviderKind::Agy),
        ProviderChoice::Codex => Some(CliProviderKind::Codex),
        ProviderChoice::OpenResponses => None,
    };
    let summary = if let Some(kind) = cli_kind {
        let cfg = build_cli_provider_config(
            kind,
            opts.model.clone(),
            opts.worker_mode,
            &opts.env_passthrough,
        );
        let worker =
            CliWorkerPort::with_clock_and_temp_id(cfg, dyn_runner, clock, temp_id, catalog_ids)
                .into_ordered();
        execute_session_with_worker(opts.provider, &opts.goal, opts.max_ticks, worker)
    } else {
        let cfg = resolve_openresponses_config(opts, env_get)?;
        let transport = CurlHttpTransport::with_clock(dyn_runner, clock);
        let worker =
            OpenResponsesWorkerPort::with_clock(cfg, transport, clock, catalog_ids).into_ordered();
        execute_session_with_worker(
            ProviderChoice::OpenResponses,
            &opts.goal,
            opts.max_ticks,
            worker,
        )
    };
    summary.map(|summary| format_session_summary(&summary, opts.format))
}

fn execute_command_dyn(
    command: &CliCommand,
    runner: &mut dyn ProcessRunner,
    env_get: &dyn Fn(&str) -> Option<String>,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    drain_wait: &dyn DrainWaitPort,
    interrupt: &AtomicBool,
) -> Result<String, AppError> {
    match command {
        CliCommand::Help(text) | CliCommand::Version(text) => {
            Ok(text.as_str().trim_end_matches('\n').to_owned())
        }
        #[cfg(feature = "sim")]
        CliCommand::Demo(opts) => {
            let profile = match opts.mode {
                DemoMode::Chaos => FaultProfile::chaos(),
                DemoMode::Clean => FaultProfile::clean(),
            };
            run_hierarchical_splice_demo(opts.seed.as_u64(), profile)
                .map_err(AppError::from)
                .map(|report| format_demo_report(&report, opts.format))
        }
        #[cfg(feature = "sim")]
        CliCommand::Dst(opts) => {
            run_seed_sweep(opts.start_seed.as_u64(), opts.seeds.as_u64(), FaultProfile::chaos())
                .map_err(AppError::from)
                .map(|reports| format_dst_reports(opts.start_seed, &reports, opts.format))
        }
        CliCommand::Schema => Ok(format_provider_schema()),
        CliCommand::Run(opts) => execute_run_command_dyn(opts, runner, env_get, clock, temp_id),
        CliCommand::Status(opts) => {
            let status = inspect_session_status(&opts.state_dir)?;
            Ok(format_session_status(&status, opts.format))
        }
        CliCommand::Reconcile(opts) => reconcile_session_jobs(opts)
            .map(|summary| format_reconcile_summary(&summary, opts.format)),
        CliCommand::Review(opts) => {
            execute_review_with_runner_and_interrupt(opts, runner, interrupt)
                .map_err(AppError::from)
                .map(|summary| format_review_summary(&summary, opts.format))
        }
        CliCommand::BablF(cmd) => {
            execute_babl_f_with_ports_and_interrupt(cmd, runner, clock, temp_id, interrupt)
                .map_err(AppError::from)
                .map(|output| format_babl_f_output(&output, cmd.format()))
        }
        CliCommand::RunPlan(opts) => {
            let spawner = SyncRunnerSpawner(runner);
            let output = execute_plan_with_ports(
                opts,
                spawner,
                clock,
                temp_id,
                drain_wait,
                interrupt,
                noop_progress,
            )?;
            Ok(format_plan_execution_output(&output, opts.format))
        }
        CliCommand::Watch(opts) => symbiote_babl_runner::execute_watch_dyn(
            opts, runner, clock, temp_id, drain_wait, interrupt,
        )
        .map_err(AppError::from)
        .map(|report| format_watch_report(&report, opts.format)),
    }
}

fn noop_progress(_line: &str) {}

fn system_env_var(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// Build the system spawner used by `run-plan` for callers of [`execute_plan_with_ports`].
/// The runner always allows one hour. Each job and gate command can set a shorter limit.
/// Only execution probes containment.
#[must_use]
pub fn plan_process_runner(
    mode: ExecutionMode,
    clock: SystemClock,
) -> StdProcessRunner<SystemClock> {
    match mode {
        ExecutionMode::Execute => StdProcessRunner::with_detected_containment(clock),
        ExecutionMode::DryRun => StdProcessRunner::with_clock(clock),
    }
    .with_timeout(CliTimeoutSecs::MAX)
}

fn execute_cli_command_with_system(
    command: &CliCommand,
    interrupt: &AtomicBool,
    progress: &mut dyn FnMut(&str),
) -> Result<String, AppError> {
    let clock = SystemClock::new();
    let temp_id = OsTempIdPort::new();
    let drain_wait = ClockDrainWait::new(clock);
    if let CliCommand::RunPlan(opts) = command {
        let spawner = plan_process_runner(opts.execution_mode, clock);
        // Reported before the first progress line, so a dry run or a plan that
        // fails to load writes no progress.
        let mut containment = Some(format_process_containment_ndjson(spawner.containment_tier()));
        let output = execute_plan_with_ports(
            opts,
            spawner,
            &clock,
            &temp_id,
            &drain_wait,
            interrupt,
            |line: &str| {
                if let Some(first) = containment.take() {
                    progress(&first);
                }
                progress(line);
            },
        )?;
        Ok(format_plan_execution_output(&output, opts.format))
    } else if matches!(command, CliCommand::Run(_)) {
        let mut runner = StdProcessRunner::with_detected_containment(clock);
        progress(&format_process_containment_ndjson(runner.containment_tier()));
        execute_command_dyn(
            command,
            &mut runner,
            &system_env_var,
            &clock,
            &temp_id,
            &drain_wait,
            interrupt,
        )
    } else {
        let mut runner = StdProcessRunner::with_clock(clock);
        execute_command_dyn(
            command,
            &mut runner,
            &system_env_var,
            &clock,
            &temp_id,
            &drain_wait,
            interrupt,
        )
    }
}

pub use crate::cli::{
    AppCommand, CatalogMode, CliCommand, CliEnvPassthrough, CliInfoText, CliParseError,
    CliProviderChoice, DEFAULT_DST_SEEDS, DEFAULT_MAX_BLOCKED_POLLS, DEFAULT_MAX_TICKS,
    DEFAULT_PLAN_CAPACITY, DEFAULT_PLAN_MAX_TICKS, DEFAULT_POLL_INTERVAL_MS, DEFAULT_SEED,
    DemoMode, ExecutionMode, GoalText, MAX_BLOCKED_POLLS, MAX_PLAN_CAPACITY, MaxBlockedPolls,
    MaxTicks, OutputFormat, PlanCapacity, PlanFilterMode, PlanPath, PollIntervalMs, ProviderChoice,
    ReconcileEvidence, ReconcileOptions, ReconcileTarget, ResumeMode, RunOptions, RunPlanOptions,
    SeedCount, StateDirPath, StatusOptions, TaskTimeout, parse_cli_args, parse_cli_args_os,
    requested_output_format_os, usage_text,
};
#[cfg(feature = "sim")]
pub use crate::cli::{DemoOptions, DstOptions};
pub use crate::format::{
    CliOutputFormatVersion, format_babl_f_backtest, format_babl_f_decide, format_babl_f_output,
    format_babl_f_propose, format_babl_f_report, format_cli_error, format_plan_dry_run,
    format_plan_execution_output, format_plan_run_summary, format_provider_schema,
    format_reconcile_summary, format_review_summary, format_session_status, format_session_summary,
    format_watch_report,
};
#[cfg(feature = "sim")]
pub use crate::format::{format_demo_report, format_dst_reports};
pub use crate::plan_runner::{
    ArtifactsDirFreshState, BlockedPollCount, BoundedListError, CompiledStepList,
    CompiledStepSummary, ContextLogFreshState, EventLogFreshState, FreshStartDecision,
    FreshStateDirObservation, GateCliConfig, GateCommandLine, GateCommandSpec,
    GateSpecFormatVersion, GateSpecPath, GateSpecSource, InDoubtJobList, InDoubtJobSummary,
    MAX_COMPILED_STEPS, MAX_GATE_COMMANDS, MAX_GATE_EXCERPT_BYTES, MAX_GATE_FEEDBACK_BYTES,
    MAX_GATE_SPEC_BYTES, MAX_TOTAL_BLOCKED_POLLS, PlanBindingsFreshState, PlanDryRunSummary,
    PlanExecutionOutput, PlanRunSummary, SymbioteTempFileKind, SyntheticStepPresence,
    WorkerTelemetryEvent, bounded_excerpt_limit, build_plan_router, classify_fresh_start,
    classify_symbiote_temp_file_name, execute_plan_with_ports,
    execute_plan_with_ports_and_warnings, execute_plan_with_spawner_clock_and_temp_id,
    execute_plan_with_spawner_clock_temp_id_and_interrupt, format_fact_progress_ndjson,
    format_fact_progress_ndjson_with_diagnostic, format_interrupted_ndjson,
    format_process_containment_ndjson, format_steering_applied_ndjson,
    format_worker_telemetry_ndjson, is_unstarted_without_event_log, is_valid_bindings_temp_prefix,
    load_and_compile_plan, load_and_compile_plan_with_mode, validate_concurrent_write_workdirs,
};
pub use crate::provenance::{
    GitCommitOid, MAX_PROVENANCE_ARTIFACT_BYTES, MAX_PROVENANCE_LOG_BYTES,
    MAX_PROVENANCE_LOG_LINES, MAX_RECONCILE_PROVENANCE_PER_JOB, PROVENANCE_LOG_FILE_NAME,
    ProvenanceFormatVersion, ReconcileProvenanceList, ReconcileRationaleProvenance,
    WorktreeCommitChange, WorktreeCommitProvenance, WorktreeCommitSpan, probe_git_head_oid,
};
pub use crate::reconcile::{
    ReconcileResolution, ReconcileSummary, ReconciledJobEntry, ReconciledJobList,
    reconcile_session_jobs,
};
pub use crate::session::{
    AppError, BudgetStopResumability, CAP_CODE, CAP_DRAFT, CAP_INTEGRATE, CAP_PLAN, CAP_REMEDIATE,
    CAP_TESTS, CAP_VERIFY, CliErrorKind, CliExitCode, DEFAULT_SESSION_CAPACITY, EXIT_CODE_FAILURE,
    EXIT_CODE_IN_DOUBT, EXIT_CODE_INTERRUPTED, EXIT_CODE_RESUMABLE_STOP, EXIT_CODE_SUCCESS,
    EXIT_CODE_USAGE, EventCount, HaltKind, InterruptResumability, MAX_SCOPE_ROLLUPS,
    PATTERN_FAN_OUT_IMPLEMENT, PATTERN_REMEDIATION, ScopeRollupList, ScopeRollupListError,
    SessionSummary, build_cli_provider_config, build_starter_catalog, build_starter_workflow,
    execute_session_with_worker, resolve_openresponses_config, starter_catalog_ids,
};
pub use symbiote_babl_runner::{
    ActiveStratumContext, BABLF_BACKTEST_PRODUCER_ID, BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID,
    BABLF_HUMAN_RULING_PRODUCER_ID, BABLF_PROPOSAL_PRODUCER_ID, BABLF_SIGNAL_FORMAT_VERSION,
    BACKTEST_SCRATCH_ROOT_DIR_NAME, BACKTEST_TARGET_PREFIX, BACKTEST_WORKTREE_PREFIX,
    BablFAlignmentList, BablFBacktestOptions, BablFBacktestOutput, BablFChallengeList,
    BablFCommand, BablFCompactionList, BablFDecideOptions, BablFDecideOutput, BablFOutput,
    BablFPreferenceCounts, BablFProposeOptions, BablFProposeOutput, BablFRecordMode,
    BablFReportOptions, BablFReportOutput, BablFSubcommand, BablFTradeOffInput, BurndownReport,
    CommonGitDir, CrossReviewProfile, CrossReviewReviewer, DEFAULT_BACKTEST_PLAN_FILE,
    DEFAULT_BACKTEST_REPO, DEFAULT_BACKTEST_TIMEOUT_SECS, DEFAULT_GIT_DISCOVERY_TIMEOUT_SECS,
    DEFAULT_PREFERENCES_REL_PATH, DEFAULT_WATCH_DST_SEEDS, DEFAULT_WATCH_MAX_PASSES,
    DEFAULT_WATCH_PASS_BUDGET_SECS, DEFAULT_WATCH_POLL_MS, DEFAULT_WATCH_REF, DEFAULT_WATCH_REPO,
    DetectorTier, DraftBranchName, DstCovReading, DstCovReadingError, DstFailureScope,
    DstFailureWitness, DstFinishedWindowReceipt, ExitSemantics, FindingDisposition, GitRefName,
    GitRefSpec, GitRefSpecShapeError, HardConstraint, LoadedRubric, LocalPreference,
    LockedWatchScratchDir, MAX_AUTHORITY_ORDER_ENTRIES, MAX_CONSECUTIVE_HARNESS_FAILURES,
    MAX_PACK_DETECTORS, MAX_PACK_HARD_CONSTRAINTS, MAX_PACK_MANIFEST_BYTES, MAX_PACK_REVIEWERS,
    MAX_PACK_RUBRIC_FILES, MAX_PARSED_DST_FAILURES, MAX_PREFERENCES_BYTES, MAX_RUBRIC_FILE_BYTES,
    MAX_SEED_CURSOR, MAX_SIGNAL_SUMMARY_BYTES, MAX_WATCH_CYCLES, MAX_WATCH_PASS_BUDGET_SECS,
    MAX_WATCH_PASS_OUTPUT_BYTES, MAX_WATCH_PASSES, MAX_WATCH_PROBE_CADENCE,
    MAX_WATCH_WINDOW_BUDGET_MS, PACK_MANIFEST_FILE_NAME, PackDetector, PackId, PackManifest,
    PackManifestPath, PackSchemaVersion, PackValidationError, PackVersion, PackVersionShape,
    PackVersionShapeError, PatchFileParity, PinnedRange, PreferencesPath, ReviewIsolation,
    ReviewMode, ReviewOptions, ReviewSummary, RevisionRange, RevisionRangeError, RubricFileRef,
    RunnerError, SafeGitRef, SafeGitRefError, SafeGitRefSpec, SeedWindow, SeedWindowError,
    SignalLogPath, SignalLogRecord, StratumRubric, WATCH_ARTIFACTS_DIR_NAME, WATCH_DST_FAILURE_TAG,
    WATCH_PRODUCER_ID, WATCH_SCRATCH_LOCK_FILE_NAME, WATCH_SCRATCH_ROOT_DIR_NAME,
    WATCH_SIGNAL_LOG_DIR_NAME, WATCH_SIGNAL_LOG_FILE_NAME, WATCH_TARGET_PREFIX,
    WATCH_WORKTREE_PREFIX, WatchBuildCacheAction, WatchCycleLimit, WatchDstSweepScope,
    WatchExplorationMode, WatchExplorationSummary, WatchLogFormatVersion, WatchMaxCycles,
    WatchMaxPasses, WatchOptions, WatchPassBudgetSecs, WatchPassKind, WatchPassOutcome,
    WatchPassRecord, WatchProbeCadence, WatchRepoPath, WatchReport, WatchScratchDir,
    WatchSignalLogDecodeError, WatchStopReason, WatchWindowBudgetMs, allows_harness_retry,
    append_signals_jsonl, bounded_output_split_budgets, decode_babl_f_signal_log_str,
    default_scratch_dir_under, default_signal_log_path, default_watch_scratch_dir,
    execute_babl_f_backtest_with_ports, execute_babl_f_decide, execute_babl_f_propose,
    execute_babl_f_report, execute_babl_f_with_ports, execute_babl_f_with_ports_and_interrupt,
    execute_review_with_runner, execute_review_with_runner_and_default_preferences,
    execute_review_with_runner_and_interrupt, execute_watch_with_ports, format_bounded_pass_output,
    has_dst_finished_window_receipt, load_active_stratum_rubrics, load_signal_log,
    next_harness_failure_streak, parse_and_replay_signal_log, parse_autofix_tool_kind_arg,
    parse_babl_f_preferences_markdown, parse_burndown_mode_arg, parse_candidate_detector_kind_arg,
    parse_dst_cov_reading, parse_dst_failure_line, parse_dst_failure_records,
    parse_dst_failure_witnesses, parse_dst_finished_window_receipt_line, parse_event_id_arg,
    parse_human_verdict_arg, parse_pack_manifest, parse_preferences_markdown,
    parse_surviving_mutant_witness, plan_build_cache_action, resolve_common_git_dir,
    resolve_default_signal_log_path, resolve_pack_paths, resolve_pinned_range,
    resolve_signal_log_path, scratch_dir_key, watch_artifacts_dir,
};
pub use symbiote_plan::{MaxTaskTries, TaskAttempt, TaskTryNumber};
pub use symbiote_runtime::{LogDigestStatus, LogIntegrity, LogTailHealth};

pub use crate::status::{
    CancelRequestState, ContextLogTailHealth, ContextRecoveryStatus, EventLogTailHealth,
    JobProducerProvenance, JobStatusList, JobStatusSummary, MAX_STATUS_JOBS,
    ProvenanceLogTailHealth, SessionRecordList, SessionStatusSummary, StatusDiagnostic,
    StatusDisposition, inspect_session_status,
};
pub use crate::telemetry::{
    CostBudgetMicros, DEFAULT_MAX_COST_MICROS, DEFAULT_MAX_DEFERRED_SIGNALS,
    DEFAULT_MAX_LATENCY_MS, DEFAULT_MAX_TOTAL_TOKENS, DeferredSignalLimit, JobTelemetrySample,
    LatencyBudgetMs, OperationalSignalKind, RunPlanTelemetryEmitter, SignalLogOpenFailureKind,
    SignalSinkMode, TelemetryBudget, TokenBudgetLimit, build_operational_signal_event,
    classify_open_failure, for_state_dir_telemetry_emitter, is_provider_parse_rejection,
    observe_execution_soft_limits_with_log, observe_refusal_soft_limit_with_log,
    open_durable_telemetry_emitter, operational_signal_stratum, operational_signal_subgraph,
    operational_signal_subgraph_spec, operational_signal_target_layer,
    persist_soft_limit_crossings, resolve_telemetry_commit_oid, sanitize_signal_summary,
    worker_telemetry_to_sample, write_unsaved_signals_warning,
};

/// Compile and execute (or dry-run) a `dag-chart` `plan.yaml` through
/// [`symbiote_adapter_cli::ConcurrentCliWorkerPort`] using an injectable
/// [`ProcessSpawner`], [`ClockPort`], cooperative interrupt flag, sleep
/// strategy, live NDJSON progress callback, and production [`OsTempIdPort`].
///
/// For fully deterministic temporary file naming and typed drain waits, call
/// [`execute_plan_with_ports`] or
/// [`execute_plan_with_spawner_clock_temp_id_and_interrupt`].
///
/// # Errors
///
/// Returns [`AppError`] when loading, parsing, compiling, routing, persistence,
/// recovery, cooperative interruption, or `Coordinator` execution fails.
pub fn execute_plan_with_spawner_clock_and_interrupt<S, Clk, P, O>(
    options: &RunPlanOptions,
    spawner: S,
    clock: Clk,
    interrupt: &AtomicBool,
    sleep: P,
    progress: O,
) -> Result<PlanExecutionOutput, AppError>
where
    S: ProcessSpawner,
    Clk: ClockPort,
    P: FnMut(Duration),
    O: FnMut(&str),
{
    execute_plan_with_spawner_clock_temp_id_and_interrupt(
        options,
        spawner,
        clock,
        OsTempIdPort::new(),
        interrupt,
        sleep,
        progress,
    )
}

/// Compile and execute (or dry-run) a `dag-chart` `plan.yaml` through
/// [`symbiote_adapter_cli::ConcurrentCliWorkerPort`] using an injectable
/// [`ProcessSpawner`], [`ClockPort`], sleep strategy, live NDJSON progress
/// callback, and production [`OsTempIdPort`].
///
/// # Errors
///
/// Returns [`AppError`] when loading, parsing, compiling, routing, persistence,
/// recovery, or `Coordinator` execution fails.
pub fn execute_plan_with_spawner_and_clock<S, Clk, P, O>(
    options: &RunPlanOptions,
    spawner: S,
    clock: Clk,
    sleep: P,
    progress: O,
) -> Result<PlanExecutionOutput, AppError>
where
    S: ProcessSpawner,
    Clk: ClockPort,
    P: FnMut(Duration),
    O: FnMut(&str),
{
    let interrupt = AtomicBool::new(false);
    execute_plan_with_spawner_clock_and_interrupt(
        options, spawner, clock, &interrupt, sleep, progress,
    )
}

/// Compile and execute (or dry-run) a `dag-chart` `plan.yaml` through
/// [`symbiote_adapter_cli::ConcurrentCliWorkerPort`] using an injectable
/// [`ProcessSpawner`], production [`SystemClock`] and [`OsTempIdPort`], sleep
/// strategy, and live NDJSON progress callback.
///
/// For deterministic virtual clocks, temp IDs, and drain waits, call
/// [`execute_plan_with_ports`] or [`execute_plan_with_spawner_clock_and_temp_id`].
///
/// # Errors
///
/// Returns [`AppError`] when loading, parsing, compiling, routing, persistence,
/// recovery, or `Coordinator` execution fails.
pub fn execute_plan_with_spawner<S, P, O>(
    options: &RunPlanOptions,
    spawner: S,
    sleep: P,
    progress: O,
) -> Result<PlanExecutionOutput, AppError>
where
    S: ProcessSpawner,
    P: FnMut(Duration),
    O: FnMut(&str),
{
    execute_plan_with_spawner_and_clock(options, spawner, SystemClock::new(), sleep, progress)
}

/// Execute a parsed [`CliCommand`] using injectable [`ProcessRunner`],
/// environment variable lookup closure, [`ClockPort`], [`TempIdPort`], and
/// [`DrainWaitPort`] seams.
///
/// Enables in-process application DST to drive `run-plan` and `run` timeouts,
/// durable deadlines, atomic temp-file writes, and drain/poll waits completely
/// deterministically under virtual time.
///
/// # Errors
///
/// Returns [`AppError`] if simulation, configuration validation, plan
/// execution, or provider `Session` execution fails.
pub fn execute_command_with_ports<R, F, Clk, T, W>(
    command: &CliCommand,
    mut runner: R,
    env_get: F,
    clock: &Clk,
    temp_id: &T,
    drain_wait: &W,
) -> Result<String, AppError>
where
    R: ProcessRunner,
    F: Fn(&str) -> Option<String>,
    Clk: ClockPort + ?Sized,
    T: TempIdPort + ?Sized,
    W: DrainWaitPort + ?Sized,
{
    let interrupt = AtomicBool::new(false);
    execute_command_dyn(command, &mut runner, &env_get, &clock, &temp_id, &drain_wait, &interrupt)
}

/// Execute a parsed [`CliCommand`] using injectable [`ProcessRunner`],
/// environment variable lookup closure, [`ClockPort`], and [`TempIdPort`],
/// routing drain/poll waits through [`ClockDrainWait`] on `clock`.
///
/// # Errors
///
/// Returns [`AppError`] if simulation, configuration validation, plan
/// execution, or provider `Session` execution fails.
pub fn execute_command_with_clock_and_temp_id<R, F, Clk, T>(
    command: &CliCommand,
    runner: R,
    env_get: F,
    clock: &Clk,
    temp_id: &T,
) -> Result<String, AppError>
where
    R: ProcessRunner,
    F: Fn(&str) -> Option<String>,
    Clk: ClockPort + ?Sized,
    T: TempIdPort + ?Sized,
{
    let drain_wait = ClockDrainWait::new(clock);
    execute_command_with_ports(command, runner, env_get, clock, temp_id, &drain_wait)
}

/// Execute a parsed [`CliCommand`] using an injectable [`ProcessRunner`] and
/// environment variable lookup closure backed by production [`SystemClock`]
/// and [`OsTempIdPort`].
///
/// # Errors
///
/// Returns [`AppError`] if simulation, configuration validation, or provider
/// `Session` execution fails.
pub fn execute_command_with<R, F>(
    command: &CliCommand,
    runner: R,
    env_get: F,
) -> Result<String, AppError>
where
    R: ProcessRunner,
    F: Fn(&str) -> Option<String>,
{
    let clock = SystemClock::new();
    let temp_id = OsTempIdPort::new();
    execute_command_with_clock_and_temp_id(command, runner, env_get, &clock, &temp_id)
}

/// Parse OS-native CLI arguments and execute the selected [`AppCommand`] with
/// production [`StdProcessRunner`], process environment lookup, cooperative
/// interrupt flag, and an injectable live NDJSON progress callback.
///
/// # Errors
///
/// Returns [`AppError`] if argument parsing, configuration validation,
/// simulation, plan execution, cooperative interruption, or provider `Session`
/// execution fails.
pub fn run_cli_os_with_progress_and_interrupt<I, S, O>(
    args: I,
    interrupt: &AtomicBool,
    mut progress: O,
) -> Result<String, AppError>
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString>,
    O: FnMut(&str),
{
    parse_cli_args_os(args)
        .map_err(AppError::from)
        .and_then(|command| execute_cli_command_with_system(&command, interrupt, &mut progress))
}

/// Parse OS-native CLI arguments and execute the selected [`AppCommand`] with
/// production [`StdProcessRunner`] (both `ProcessRunner` and concurrent
/// `ProcessSpawner`), process environment lookup, and an injectable live NDJSON
/// progress callback.
///
/// # Errors
///
/// Returns [`AppError`] if argument parsing, configuration validation,
/// simulation, plan execution, or provider `Session` execution fails.
pub fn run_cli_os_with_progress<I, S, O>(args: I, progress: O) -> Result<String, AppError>
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString>,
    O: FnMut(&str),
{
    let interrupt = AtomicBool::new(false);
    run_cli_os_with_progress_and_interrupt(args, &interrupt, progress)
}

/// Dispatch a validated [`BablFCommand`] using production [`StdProcessRunner`],
/// [`SystemClock`], and [`OsTempIdPort`].
///
/// # Errors
///
/// Propagates [`AppError`] from the selected `babl-f` subcommand.
pub fn execute_babl_f(command: &BablFCommand) -> Result<BablFOutput, AppError> {
    let clock = SystemClock::new();
    let temp_id = OsTempIdPort::new();
    let mut runner = StdProcessRunner::with_clock(clock);
    execute_babl_f_with_ports(command, &mut runner, &clock, &temp_id).map_err(AppError::from)
}

/// Parse CLI arguments and execute the selected [`AppCommand`] with production
/// [`StdProcessRunner`] (both `ProcessRunner` and concurrent `ProcessSpawner`),
/// process environment lookup, and an injectable live NDJSON progress callback.
///
/// # Errors
///
/// Returns [`AppError`] if argument parsing, configuration validation,
/// simulation, plan execution, or provider `Session` execution fails.
pub fn run_cli_with_progress<I, S, O>(args: I, progress: O) -> Result<String, AppError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
    O: FnMut(&str),
{
    run_cli_os_with_progress(
        args.into_iter().map(|s| std::ffi::OsString::from(s.as_ref())),
        progress,
    )
}

/// Parse CLI arguments and execute the selected [`AppCommand`] with production
/// [`StdProcessRunner`] and process environment lookup.
///
/// # Errors
///
/// Returns [`AppError`] if argument parsing, configuration validation,
/// simulation, plan execution, or provider `Session` execution fails.
pub fn run_cli<I, S>(args: I) -> Result<String, AppError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    run_cli_with_progress(args, noop_progress)
}

#[cfg(test)]
#[path = "../tests/unit/lib.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/lib.rs"]
mod proptests;
