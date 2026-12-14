//! Composition root and CLI/session policy library for the Symbiote Petri-net
//! agentic harness.
//!
//! Wires CLI argument validation, simulation commands, structured schema
//! export, provider-backed `Coordinator` execution, plan-runner budget and
//! publication policy, offline operator reconciliation, and read-only session
//! inspection.

#![forbid(unsafe_code)]

mod cli;
mod entry;
mod format;
mod plan_runner;
mod reconcile;
mod session;
mod status;

pub use crate::entry::run_main;

use core::time::Duration;
use std::sync::atomic::AtomicBool;

pub use symbiote_adapter_cli::CliExecutionMode;
use symbiote_adapter_cli::{
    ChildEnvPolicy, CliProviderKind, CliTimeoutSecs, CliWorkerPort, CommandSpec, ProcessError,
    ProcessFailure, ProcessOutput, ProcessRunner, ProcessSpawner, SpawnedProcess, StdProcessRunner,
};
use symbiote_adapter_llm::{CurlHttpTransport, OpenResponsesWorkerPort};
use symbiote_runtime::{ClockPort, SystemClock};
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

fn execute_command_dyn<S, Clk, P, O>(
    command: &CliCommand,
    runner: &mut dyn ProcessRunner,
    spawner: S,
    clock: Clk,
    env_get: &dyn Fn(&str) -> Option<String>,
    sleep: P,
    progress: O,
) -> Result<String, AppError>
where
    S: ProcessSpawner,
    Clk: ClockPort + Clone,
    P: FnMut(Duration),
    O: FnMut(&str),
{
    match command {
        CliCommand::Help(text) | CliCommand::Version(text) => {
            Ok(text.as_str().trim_end_matches('\n').to_owned())
        }
        CliCommand::Demo(opts) => {
            let profile = match opts.mode {
                DemoMode::Chaos => FaultProfile::chaos(),
                DemoMode::Clean => FaultProfile::clean(),
            };
            let report = run_hierarchical_splice_demo(opts.seed.as_u64(), profile)?;
            Ok(format_demo_report(&report, opts.format))
        }
        CliCommand::Dst(opts) => {
            let reports = run_seed_sweep(
                opts.start_seed.as_u64(),
                opts.seeds.into_inner(),
                FaultProfile::chaos(),
            )?;
            Ok(format_dst_reports(opts.start_seed, &reports, opts.format))
        }
        CliCommand::Schema => Ok(format_provider_schema()),
        CliCommand::Run(opts) => {
            let catalog_ids = starter_catalog_ids();
            let dyn_runner = DynProcessRunner(runner);
            let summary = match opts.provider {
                ProviderChoice::Agy => {
                    let cfg = build_cli_provider_config(
                        CliProviderKind::Agy,
                        opts.model.clone(),
                        opts.worker_mode,
                    );
                    let worker = CliWorkerPort::new(cfg, dyn_runner, catalog_ids);
                    execute_session_with_worker(
                        ProviderChoice::Agy,
                        &opts.goal,
                        opts.max_ticks,
                        worker,
                    )?
                }
                ProviderChoice::Codex => {
                    let cfg = build_cli_provider_config(
                        CliProviderKind::Codex,
                        opts.model.clone(),
                        opts.worker_mode,
                    );
                    let worker = CliWorkerPort::new(cfg, dyn_runner, catalog_ids);
                    execute_session_with_worker(
                        ProviderChoice::Codex,
                        &opts.goal,
                        opts.max_ticks,
                        worker,
                    )?
                }
                ProviderChoice::OpenResponses => {
                    let cfg = resolve_openresponses_config(opts, env_get)?;
                    let transport = CurlHttpTransport::new(dyn_runner);
                    let worker = OpenResponsesWorkerPort::new(cfg, transport, catalog_ids);
                    execute_session_with_worker(
                        ProviderChoice::OpenResponses,
                        &opts.goal,
                        opts.max_ticks,
                        worker,
                    )?
                }
            };
            Ok(format_session_summary(&summary, opts.format))
        }
        CliCommand::RunPlan(opts) => {
            let output =
                execute_plan_with_spawner_and_clock(opts, spawner, clock, sleep, progress)?;
            Ok(format_plan_execution_output(&output, opts.format))
        }
        CliCommand::Status(opts) => {
            let status = inspect_session_status(&opts.state_dir)?;
            Ok(format_session_status(&status, opts.format))
        }
        CliCommand::Reconcile(opts) => {
            let summary = reconcile_session_jobs(opts)?;
            Ok(format_reconcile_summary(&summary, opts.format))
        }
    }
}

pub use crate::cli::{
    AppCommand, CatalogMode, CliCommand, CliInfoText, CliParseError, CliProviderChoice,
    DEFAULT_DST_SEEDS, DEFAULT_MAX_BLOCKED_POLLS, DEFAULT_MAX_TICKS, DEFAULT_PLAN_CAPACITY,
    DEFAULT_PLAN_MAX_TICKS, DEFAULT_POLL_INTERVAL_MS, DEFAULT_SEED, DemoMode, DemoOptions,
    DstOptions, ExecutionMode, GoalText, MAX_BLOCKED_POLLS, MAX_PLAN_CAPACITY, MaxBlockedPolls,
    MaxTicks, OutputFormat, PlanFilterMode, PlanPath, PollIntervalMs, ProviderChoice,
    ReconcileEvidence, ReconcileOptions, ReconcileTarget, ResumeMode, RunOptions, RunPlanOptions,
    SeedCount, StateDirPath, StatusOptions, parse_cli_args, parse_cli_args_os, usage_text,
};
pub use crate::format::{
    format_demo_report, format_dst_reports, format_plan_dry_run, format_plan_execution_output,
    format_plan_run_summary, format_provider_schema, format_reconcile_summary,
    format_session_status, format_session_summary,
};
pub use crate::plan_runner::{
    BlockedPollCount, BoundedListError, CompiledStepList, CompiledStepSummary, InDoubtJobList,
    InDoubtJobSummary, MAX_COMPILED_STEPS, MAX_TOTAL_BLOCKED_POLLS, PlanDryRunSummary,
    PlanExecutionOutput, PlanRunSummary, SyntheticStepPresence, build_plan_router,
    execute_plan_with_spawner_and_clock, format_fact_progress_ndjson,
    format_fact_progress_ndjson_with_diagnostic, load_and_compile_plan,
};
pub use crate::reconcile::{
    ReconcileResolution, ReconcileSummary, ReconciledJobEntry, ReconciledJobList,
    reconcile_session_jobs,
};
pub use crate::session::{
    AppError, BudgetStopResumability, CAP_CODE, CAP_DRAFT, CAP_INTEGRATE, CAP_PLAN, CAP_REMEDIATE,
    CAP_TESTS, CAP_VERIFY, DEFAULT_SESSION_CAPACITY, EXIT_CODE_FAILURE, EXIT_CODE_IN_DOUBT,
    EXIT_CODE_RESUMABLE_STOP, EXIT_CODE_SUCCESS, EXIT_CODE_USAGE, EventCount, HaltKind,
    MAX_SCOPE_ROLLUPS, PATTERN_FAN_OUT_IMPLEMENT, PATTERN_REMEDIATION, ScopeRollupList,
    ScopeRollupListError, SessionSummary, build_cli_provider_config, build_starter_catalog,
    build_starter_workflow, execute_session_with_worker, resolve_openresponses_config,
    starter_catalog_ids,
};
pub use symbiote_runtime::LogTailHealth;

pub use crate::status::{
    CancelRequestState, ContextLogTailHealth, ContextRecoveryStatus, JobStatusList,
    JobStatusSummary, MAX_STATUS_JOBS, SessionStatusSummary, StatusDiagnostic, StatusDisposition,
    inspect_session_status,
};

/// Compile and execute (or dry-run) a `dag-chart` `plan.yaml` through
/// [`symbiote_adapter_cli::ConcurrentCliWorkerPort`] using an injectable
/// [`ProcessSpawner`], production [`SystemClock`], sleep strategy, and live
/// NDJSON progress callback.
///
/// For deterministic virtual clocks (such as `ManualClock` or `SimClock`),
/// call [`execute_plan_with_spawner_and_clock`].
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

/// Execute a parsed [`CliCommand`] using an injectable [`ProcessRunner`] and
/// environment variable lookup closure.
///
/// # Errors
///
/// Returns [`AppError`] if simulation, configuration validation, or provider
/// `Session` execution fails.
pub fn execute_command_with<R, F>(
    command: &CliCommand,
    mut runner: R,
    env_get: F,
) -> Result<String, AppError>
where
    R: ProcessRunner,
    F: Fn(&str) -> Option<String>,
{
    let clock = SystemClock::new();
    match command {
        CliCommand::RunPlan(opts) => {
            let spawner = SyncRunnerSpawner(&mut runner);
            let output = execute_plan_with_spawner_and_clock(opts, spawner, clock, |_| {}, |_| {})?;
            Ok(format_plan_execution_output(&output, opts.format))
        }
        _ => execute_command_dyn(
            command,
            &mut runner,
            StdProcessRunner::with_clock(clock),
            clock,
            &env_get,
            |_| {},
            |_| {},
        ),
    }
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
    let command = parse_cli_args_os(args)?;
    let clock = SystemClock::new();
    let mut runner = StdProcessRunner::with_clock(clock);
    execute_command_dyn(
        &command,
        &mut runner,
        StdProcessRunner::with_clock(clock),
        clock,
        &|key| std::env::var(key).ok(),
        |duration| clock.sleep(duration),
        progress,
    )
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
    run_cli_with_progress(args, |_| {})
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use symbiote_adapter_cli::FakeProcessRunner;

    use super::{AppError, CliParseError, execute_command_with, parse_cli_args, run_cli};

    mod execute_command_with {
        use super::*;

        #[test]
        fn dispatches_demo_dst_schema_and_all_three_providers_with_fakes() {
            let demo_cmd = parse_cli_args(["demo", "--seed", "1", "--chaos", "--json"]);
            assert!(demo_cmd.is_ok());
            if let Ok(cmd) = demo_cmd {
                let output = execute_command_with(&cmd, FakeProcessRunner::new(), |_| None);
                assert!(output.is_ok());
                if let Ok(raw) = output {
                    let val = serde_json::from_str::<Value>(&raw);
                    assert!(val.is_ok());
                    if let Ok(v) = val {
                        assert_eq!(v["seed"], 1);
                        assert_eq!(v["splices_admitted"], 2);
                    }
                }
            }

            let dst_cmd = parse_cli_args(["dst", "--start-seed", "1", "--seeds", "2", "--json"]);
            assert!(dst_cmd.is_ok());
            if let Ok(cmd) = dst_cmd {
                let output = execute_command_with(&cmd, FakeProcessRunner::new(), |_| None);
                assert!(output.is_ok());
                if let Ok(raw) = output {
                    let val = serde_json::from_str::<Value>(&raw);
                    assert!(val.is_ok());
                    if let Ok(v) = val {
                        assert_eq!(v["seeds_executed"], 2);
                        assert_eq!(v["oracle_failures"], 0);
                    }
                }
            }

            let schema_cmd = parse_cli_args(["schema"]);
            assert!(schema_cmd.is_ok());
            if let Ok(cmd) = schema_cmd {
                let output = execute_command_with(&cmd, FakeProcessRunner::new(), |_| None);
                assert!(output.is_ok());
                if let Ok(raw) = output {
                    assert!(serde_json::from_str::<Value>(&raw).is_ok());
                }
            }
        }

        #[test]
        fn dispatches_run_for_agy_codex_and_openresponses_over_fake_runner() {
            // agy
            let mut agy_runner = FakeProcessRunner::new();
            for note in ["p1", "v1"] {
                agy_runner.push_stdout(
                    json!({
                        "status": "SUCCESS",
                        "structured_output": { "outcome": 1, "context_delta": [note] }
                    })
                    .to_string(),
                );
            }
            let agy_cmd = parse_cli_args(["run", "--provider", "agy", "--goal", "g", "--json"]);
            assert!(agy_cmd.is_ok());
            if let Ok(cmd) = agy_cmd {
                let res = execute_command_with(&cmd, agy_runner, |_| None);
                assert!(res.is_ok());
                if let Ok(raw) = res {
                    let parsed = serde_json::from_str::<Value>(&raw);
                    assert_eq!(
                        parsed.ok().and_then(|v| v["provider"].as_str().map(ToOwned::to_owned)),
                        Some("agy".to_owned())
                    );
                }
            }

            // codex
            let mut codex_runner = FakeProcessRunner::new();
            for note in ["p2", "v2"] {
                codex_runner.push_stdout(
                    json!({
                        "type": "item.completed",
                        "item": {
                            "type": "agent_message",
                            "text": json!({ "outcome": 1, "context_delta": [note] }).to_string()
                        }
                    })
                    .to_string(),
                );
            }
            let codex_cmd =
                parse_cli_args(["run", "--provider", "codex", "--goal", "g", "--model", "gpt-5.4"]);
            assert!(codex_cmd.is_ok());
            if let Ok(cmd) = codex_cmd {
                let res = execute_command_with(&cmd, codex_runner, |_| None);
                assert!(res.is_ok());
                if let Ok(text) = res {
                    assert!(text.contains("provider: codex"));
                    assert!(text.contains("final_context: [g, p2, v2]"));
                }
            }

            // openresponses via CurlHttpTransport<FakeProcessRunner>
            let mut curl_runner = FakeProcessRunner::new();
            for note in ["p3", "v3"] {
                let body = json!({
                    "id": "resp-1",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "content": [{
                            "type": "output_text",
                            "text": json!({ "outcome": 1, "context_delta": [note] }).to_string()
                        }]
                    }]
                });
                curl_runner.push_stdout(format!("{body}\n200"));
            }
            let llm_cmd =
                parse_cli_args(["run", "--provider", "openresponses", "--goal", "g", "--json"]);
            assert!(llm_cmd.is_ok());
            if let Ok(cmd) = llm_cmd {
                let res = execute_command_with(&cmd, curl_runner, |key| match key {
                    "OPENRESPONSES_BASE_URL" => Some("https://api.example.com/v1".to_owned()),
                    "OPENRESPONSES_MODEL" => Some("gpt-5.4".to_owned()),
                    "OPENRESPONSES_API_KEY" => Some("sk-secret-env".to_owned()),
                    _ => None,
                });
                assert!(res.is_ok());
                if let Ok(raw) = res {
                    assert!(!raw.contains("sk-secret-env"));
                    let parsed = serde_json::from_str::<Value>(&raw);
                    assert_eq!(
                        parsed.ok().and_then(|v| v["provider"].as_str().map(ToOwned::to_owned)),
                        Some("openresponses".to_owned())
                    );
                }
            }
        }

        #[test]
        fn forwards_worker_mode_workspace_write_to_agy_and_codex_run_commands() {
            let mut agy_fake = FakeProcessRunner::new();
            for note in ["p1", "v1"] {
                agy_fake.push_stdout(
                    json!({
                        "status": "SUCCESS",
                        "structured_output": { "outcome": 1, "context_delta": [note] }
                    })
                    .to_string(),
                );
            }
            let agy_shared = symbiote_adapter_cli::SharedProcessRunner::new(agy_fake);
            let agy_cmd = parse_cli_args([
                "run",
                "--provider",
                "agy",
                "--goal",
                "edit",
                "--worker-mode",
                "workspace-write",
            ]);
            assert!(agy_cmd.is_ok());
            if let Ok(cmd) = agy_cmd {
                assert!(execute_command_with(&cmd, agy_shared.clone(), |_| None).is_ok());
                let recorded = agy_shared.inspect(|r| r.recorded().to_vec()).unwrap_or_default();
                assert_eq!(recorded.len(), 2);
                for spec in recorded {
                    assert_eq!(
                        &spec.args.as_slice()[..5],
                        &["--sandbox", "--output-format", "json", "--mode", "auto"]
                    );
                }
            }

            let mut codex_fake = FakeProcessRunner::new();
            for note in ["p2", "v2"] {
                codex_fake.push_stdout(
                    json!({
                        "type": "item.completed",
                        "item": {
                            "type": "agent_message",
                            "text": json!({ "outcome": 1, "context_delta": [note] }).to_string()
                        }
                    })
                    .to_string(),
                );
            }
            let codex_shared = symbiote_adapter_cli::SharedProcessRunner::new(codex_fake);
            let codex_cmd = parse_cli_args([
                "run",
                "--provider",
                "codex",
                "--goal",
                "edit",
                "--worker-mode",
                "workspace-write",
            ]);
            assert!(codex_cmd.is_ok());
            if let Ok(cmd) = codex_cmd {
                assert!(execute_command_with(&cmd, codex_shared.clone(), |_| None).is_ok());
                let recorded = codex_shared.inspect(|r| r.recorded().to_vec()).unwrap_or_default();
                assert_eq!(recorded.len(), 2);
                for spec in recorded {
                    assert_eq!(
                        &spec.args.as_slice()[..7],
                        &[
                            "exec",
                            "--json",
                            "--ephemeral",
                            "--sandbox",
                            "workspace-write",
                            "--color",
                            "never",
                        ]
                    );
                }
            }
        }

        struct StubHandle;

        impl symbiote_adapter_cli::SpawnedProcess for StubHandle {
            fn try_wait(
                &mut self,
            ) -> Result<
                Option<symbiote_adapter_cli::ProcessOutput>,
                symbiote_adapter_cli::ProcessError,
            > {
                Ok(None)
            }

            fn kill(&mut self) -> Result<(), symbiote_adapter_cli::ProcessError> {
                Ok(())
            }
        }

        #[derive(Default)]
        struct ForwardingSpyRunner {
            ceiling: Option<symbiote_adapter_cli::CliTimeoutSecs>,
            last_budget_ms: Option<u64>,
            last_timeout: Option<symbiote_adapter_cli::CliTimeoutSecs>,
            last_env_policy: Option<symbiote_adapter_cli::ChildEnvPolicy>,
            last_cancelled: Option<bool>,
            next_stop_mode: u8,
        }

        impl symbiote_adapter_cli::ProcessRunner for ForwardingSpyRunner {
            fn max_timeout(&self) -> Option<symbiote_adapter_cli::CliTimeoutSecs> {
                self.ceiling
            }

            fn run(
                &mut self,
                _spec: &symbiote_adapter_cli::CommandSpec,
            ) -> Result<symbiote_adapter_cli::ProcessOutput, symbiote_adapter_cli::ProcessError>
            {
                Ok(symbiote_adapter_cli::ProcessOutput::new(
                    symbiote_adapter_cli::ProcessExit::SUCCESS,
                    "run".to_owned(),
                    String::new(),
                ))
            }

            fn run_with_budget(
                &mut self,
                _spec: &symbiote_adapter_cli::CommandSpec,
                timeout: symbiote_adapter_cli::CliTimeoutSecs,
                budget_ms: u64,
            ) -> Result<symbiote_adapter_cli::ProcessOutput, symbiote_adapter_cli::ProcessError>
            {
                self.last_timeout = Some(timeout);
                self.last_budget_ms = Some(budget_ms);
                Ok(symbiote_adapter_cli::ProcessOutput::new(
                    symbiote_adapter_cli::ProcessExit::SUCCESS,
                    "budget".to_owned(),
                    String::new(),
                ))
            }

            fn run_cancellable_with_budget(
                &mut self,
                spec: &symbiote_adapter_cli::CommandSpec,
                timeout: symbiote_adapter_cli::CliTimeoutSecs,
                budget_ms: u64,
                _cancelled: &std::sync::atomic::AtomicBool,
            ) -> Result<
                Option<symbiote_adapter_cli::ProcessOutput>,
                symbiote_adapter_cli::ProcessError,
            > {
                self.run_with_budget(spec, timeout, budget_ms).map(Some)
            }

            fn run_with_stop_handle(
                &mut self,
                _spec: &symbiote_adapter_cli::CommandSpec,
                timeout: Option<symbiote_adapter_cli::CliTimeoutSecs>,
                budget_ms: Option<u64>,
                _cancelled: Option<&std::sync::atomic::AtomicBool>,
            ) -> Result<
                Option<symbiote_adapter_cli::ProcessOutput>,
                symbiote_adapter_cli::ProcessFailure,
            > {
                self.last_timeout = timeout;
                self.last_budget_ms = budget_ms;
                match self.next_stop_mode {
                    0 => Ok(Some(symbiote_adapter_cli::ProcessOutput::new(
                        symbiote_adapter_cli::ProcessExit::SUCCESS,
                        "stop-ok".to_owned(),
                        String::new(),
                    ))),
                    1 => Ok(None),
                    _ => Err(symbiote_adapter_cli::ProcessFailure::with_unconfirmed_stop(
                        symbiote_adapter_cli::ProcessError::UnconfirmedTermination(
                            "still alive".to_owned(),
                        ),
                        symbiote_adapter_cli::BoxedSpawnedProcess::new(Box::new(StubHandle)),
                    )),
                }
            }

            fn run_with_env_policy(
                &mut self,
                spec: &symbiote_adapter_cli::CommandSpec,
                env_policy: &symbiote_adapter_cli::ChildEnvPolicy,
                timeout: Option<symbiote_adapter_cli::CliTimeoutSecs>,
                budget_ms: Option<u64>,
                cancelled: Option<&std::sync::atomic::AtomicBool>,
            ) -> Result<
                Option<symbiote_adapter_cli::ProcessOutput>,
                symbiote_adapter_cli::ProcessFailure,
            > {
                self.last_env_policy = Some(env_policy.clone());
                self.last_cancelled =
                    cancelled.map(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
                self.run_with_stop_handle(spec, timeout, budget_ms, cancelled)
            }
        }

        #[test]
        fn dyn_process_runner_forwards_run_cancellable_to_inner_runner() {
            use std::sync::atomic::AtomicBool;
            use symbiote_adapter_cli::{
                CommandArgs, CommandSpec, CommandStdin, ProcessExit, ProcessOutput, ProcessRunner,
                ProgramName, SharedProcessRunner,
            };

            let mut fake = FakeProcessRunner::new();
            fake.push_stdout("ok");
            let shared = SharedProcessRunner::new(fake);
            let mut inner = shared.clone();
            let spec = CommandSpec {
                program: ProgramName::AGY,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };

            assert_eq!(
                shared.inspect(|_| {
                    let mut wrapper = super::super::DynProcessRunner(&mut inner);
                    let cancelled = AtomicBool::new(true);
                    wrapper.run_cancellable(&spec, &cancelled)
                }),
                Ok(Ok(None))
            );

            let mut wrapper = super::super::DynProcessRunner(&mut inner);
            let active = AtomicBool::new(false);
            assert_eq!(
                wrapper.run_cancellable(&spec, &active),
                Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new())))
            );
        }

        #[test]
        fn dyn_process_runner_forwards_ceiling_budget_and_stop_handle() {
            use core::str::FromStr;
            use std::sync::atomic::AtomicBool;
            use symbiote_adapter_cli::{
                CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ProcessError,
                ProcessFailure, ProcessRunner, ProgramName,
            };

            let ceiling = CliTimeoutSecs::const_new::<12>();
            let call_timeout = CliTimeoutSecs::const_new::<7>();
            let spec = ProgramName::from_str("echo").ok().map(|program| CommandSpec {
                program,
                args: CommandArgs::default(),
                stdin: CommandStdin::default(),
                working_dir: None,
            });
            assert!(spec.is_some());
            let Some(spec) = spec else {
                return;
            };

            let mut spy = ForwardingSpyRunner { ceiling: Some(ceiling), ..Default::default() };
            let cancel = AtomicBool::new(false);
            {
                let mut dyn_runner = super::super::DynProcessRunner(&mut spy);
                assert_eq!(dyn_runner.max_timeout(), Some(ceiling));
                let out = dyn_runner.run_with_budget(&spec, call_timeout, 432);
                assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("budget"));
                let out_c =
                    dyn_runner.run_cancellable_with_budget(&spec, call_timeout, 321, &cancel);
                assert!(out_c.is_ok());
            }
            assert_eq!(spy.last_timeout, Some(call_timeout));
            assert_eq!(spy.last_budget_ms, Some(321));

            spy.next_stop_mode = 2;
            {
                let mut dyn_runner = super::super::DynProcessRunner(&mut spy);
                let err = dyn_runner.run_with_stop_handle(
                    &spec,
                    Some(call_timeout),
                    Some(210),
                    Some(&cancel),
                );
                assert!(matches!(
                    err,
                    Err(ProcessFailure::Unconfirmed {
                        error: ProcessError::UnconfirmedTermination(_),
                        stop_handle: Some(_)
                    })
                ));
            }
            assert_eq!(spy.last_budget_ms, Some(210));
        }

        #[test]
        fn dyn_process_runner_forwards_env_policy_for_direct_and_run_commands() {
            use core::str::FromStr;
            use std::sync::atomic::AtomicBool;
            use symbiote_adapter_cli::{
                ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin,
                ProcessError, ProcessFailure, ProcessRunner, ProgramName, SharedProcessRunner,
            };

            let call_timeout = CliTimeoutSecs::const_new::<7>();
            let spec = ProgramName::from_str("echo").ok().map(|program| CommandSpec {
                program,
                args: CommandArgs::default(),
                stdin: CommandStdin::default(),
                working_dir: None,
            });
            assert!(spec.is_some());
            let Some(spec) = spec else {
                return;
            };

            let mut spy = ForwardingSpyRunner::default();
            let policy = ChildEnvPolicy::codex_operational();
            let cancel = AtomicBool::new(true);
            {
                let mut dyn_runner = super::super::DynProcessRunner(&mut spy);
                let out = dyn_runner.run_with_env_policy(
                    &spec,
                    &policy,
                    Some(call_timeout),
                    Some(345),
                    Some(&cancel),
                );
                assert_eq!(
                    out.as_ref().ok().and_then(|o| o.as_ref().map(|p| p.stdout.as_str())),
                    Some("stop-ok")
                );
            }
            assert_eq!(spy.last_env_policy, Some(policy.clone()));
            assert_eq!(spy.last_timeout, Some(call_timeout));
            assert_eq!(spy.last_budget_ms, Some(345));
            assert_eq!(spy.last_cancelled, Some(true));

            spy.next_stop_mode = 2;
            {
                let mut dyn_runner = super::super::DynProcessRunner(&mut spy);
                let err = dyn_runner.run_with_env_policy(
                    &spec,
                    &ChildEnvPolicy::network_proxy_and_ca(),
                    None,
                    Some(123),
                    None,
                );
                assert!(matches!(
                    err,
                    Err(ProcessFailure::Unconfirmed {
                        error: ProcessError::UnconfirmedTermination(_),
                        stop_handle: Some(_)
                    })
                ));
            }
            assert_eq!(spy.last_env_policy, Some(ChildEnvPolicy::network_proxy_and_ca()));
            assert_eq!(spy.last_cancelled, None);

            // End-to-end `sym run` via execute_command_with forwards provider env policies.
            let mut agy_fake = FakeProcessRunner::new();
            for note in ["p1", "v1"] {
                agy_fake.push_stdout(
                    json!({
                        "status": "SUCCESS",
                        "structured_output": { "outcome": 1, "context_delta": [note] }
                    })
                    .to_string(),
                );
            }
            let agy_shared = SharedProcessRunner::new(agy_fake);
            let agy_cmd = parse_cli_args(["run", "--provider", "agy", "--goal", "g"]);
            assert!(agy_cmd.is_ok());
            if let Ok(cmd) = agy_cmd {
                assert!(execute_command_with(&cmd, agy_shared.clone(), |_| None).is_ok());
                let policies =
                    agy_shared.inspect(|r| r.recorded_env_policies().to_vec()).unwrap_or_default();
                assert_eq!(policies, vec![ChildEnvPolicy::network_proxy_and_ca(); 2]);
            }

            let mut codex_fake = FakeProcessRunner::new();
            for note in ["p2", "v2"] {
                codex_fake.push_stdout(
                    json!({
                        "type": "item.completed",
                        "item": {
                            "type": "agent_message",
                            "text": json!({ "outcome": 1, "context_delta": [note] }).to_string()
                        }
                    })
                    .to_string(),
                );
            }
            let codex_shared = SharedProcessRunner::new(codex_fake);
            let codex_cmd = parse_cli_args(["run", "--provider", "codex", "--goal", "g"]);
            assert!(codex_cmd.is_ok());
            if let Ok(cmd) = codex_cmd {
                assert!(execute_command_with(&cmd, codex_shared.clone(), |_| None).is_ok());
                let policies = codex_shared
                    .inspect(|r| r.recorded_env_policies().to_vec())
                    .unwrap_or_default();
                assert_eq!(policies, vec![ChildEnvPolicy::codex_operational(); 2]);
            }
        }

        #[test]
        fn sync_runner_spawner_executes_and_handles_completed_or_killed_handles() {
            use symbiote_adapter_cli::{
                CommandArgs, CommandSpec, CommandStdin, ProcessSpawner, ProgramName, SpawnedProcess,
            };

            let mut fake = FakeProcessRunner::new();
            fake.push_stdout("done");
            fake.push_stdout("kill-me");
            let spec = CommandSpec {
                program: ProgramName::AGY,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };

            let mut spawner = super::super::SyncRunnerSpawner(&mut fake);
            let h1 = spawner.spawn(&spec);
            assert!(h1.is_ok());
            if let Ok(mut handle) = h1 {
                assert!(matches!(handle.try_wait(), Ok(Some(out)) if out.stdout == "done"));
                assert!(handle.try_wait().is_err());
            }
            let h2 = spawner.spawn(&spec);
            assert!(h2.is_ok());
            if let Ok(mut handle) = h2 {
                assert_eq!(handle.kill(), Ok(()));
                assert!(handle.try_wait().is_err());
            }
        }

        #[test]
        fn sync_runner_spawner_forwards_ceiling_budget_and_stop_handle() {
            use core::str::FromStr;
            use symbiote_adapter_cli::{
                CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ProcessError,
                ProcessFailure, ProcessSpawner, ProgramName, SpawnedProcess,
            };

            let ceiling = CliTimeoutSecs::const_new::<12>();
            let call_timeout = CliTimeoutSecs::const_new::<7>();
            let spec = ProgramName::from_str("echo").ok().map(|program| CommandSpec {
                program,
                args: CommandArgs::default(),
                stdin: CommandStdin::default(),
                working_dir: None,
            });
            assert!(spec.is_some());
            let Some(spec) = spec else {
                return;
            };

            let mut spy = ForwardingSpyRunner { ceiling: Some(ceiling), ..Default::default() };
            spy.next_stop_mode = 0;
            {
                let mut spawner = super::super::SyncRunnerSpawner(&mut spy);
                assert_eq!(spawner.max_timeout(), Some(ceiling));
                let budgeted = spawner.spawn_with_budget(&spec, call_timeout, 555);
                assert!(budgeted.is_ok());
                if let Ok(mut h) = budgeted {
                    assert_eq!(
                        h.try_wait().as_ref().map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                        Ok(Some("budget"))
                    );
                }
                let ok_stop = spawner.spawn_with_stop_handle(&spec, Some(call_timeout), Some(666));
                assert!(ok_stop.is_ok());
                if let Ok(mut h) = ok_stop {
                    assert_eq!(
                        h.try_wait().as_ref().map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                        Ok(Some("stop-ok"))
                    );
                }
            }
            assert_eq!(spy.last_budget_ms, Some(666));

            spy.next_stop_mode = 1;
            {
                let mut spawner = super::super::SyncRunnerSpawner(&mut spy);
                assert!(matches!(
                    spawner.spawn_with_stop_handle(&spec, Some(call_timeout), Some(777)),
                    Err(ProcessFailure::Terminal(ProcessError::IoFailed(_)))
                ));
            }

            spy.next_stop_mode = 2;
            {
                let mut spawner = super::super::SyncRunnerSpawner(&mut spy);
                assert!(matches!(
                    spawner.spawn_with_stop_handle(&spec, Some(call_timeout), Some(888)),
                    Err(ProcessFailure::Unconfirmed {
                        error: ProcessError::UnconfirmedTermination(_),
                        stop_handle: Some(_)
                    })
                ));
            }
        }

        #[test]
        fn sync_runner_spawner_forwards_env_policy_across_all_outcomes() {
            use core::str::FromStr;
            use symbiote_adapter_cli::{
                ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin,
                ProcessError, ProcessFailure, ProcessSpawner, ProgramName, SpawnedProcess,
            };

            let call_timeout = CliTimeoutSecs::const_new::<7>();
            let spec = ProgramName::from_str("echo").ok().map(|program| CommandSpec {
                program,
                args: CommandArgs::default(),
                stdin: CommandStdin::default(),
                working_dir: None,
            });
            assert!(spec.is_some());
            let Some(spec) = spec else {
                return;
            };

            let mut spy = ForwardingSpyRunner::default();
            let codex_policy = ChildEnvPolicy::codex_operational();
            spy.next_stop_mode = 0;
            {
                let mut spawner = super::super::SyncRunnerSpawner(&mut spy);
                let ok_env = spawner.spawn_with_env_policy(
                    &spec,
                    &codex_policy,
                    Some(call_timeout),
                    Some(666),
                );
                assert!(ok_env.is_ok());
                if let Ok(mut h) = ok_env {
                    assert_eq!(
                        h.try_wait().as_ref().map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                        Ok(Some("stop-ok"))
                    );
                }
            }
            assert_eq!(spy.last_env_policy, Some(codex_policy.clone()));
            assert_eq!(spy.last_timeout, Some(call_timeout));
            assert_eq!(spy.last_budget_ms, Some(666));
            assert_eq!(spy.last_cancelled, None);

            spy.next_stop_mode = 1;
            {
                let mut spawner = super::super::SyncRunnerSpawner(&mut spy);
                assert!(matches!(
                    spawner.spawn_with_env_policy(
                        &spec,
                        &ChildEnvPolicy::network_proxy_and_ca(),
                        Some(call_timeout),
                        Some(777),
                    ),
                    Err(ProcessFailure::Terminal(ProcessError::IoFailed(_)))
                ));
            }
            assert_eq!(spy.last_env_policy, Some(ChildEnvPolicy::network_proxy_and_ca()));

            spy.next_stop_mode = 2;
            {
                let mut spawner = super::super::SyncRunnerSpawner(&mut spy);
                assert!(matches!(
                    spawner.spawn_with_env_policy(
                        &spec,
                        &codex_policy,
                        Some(call_timeout),
                        Some(888),
                    ),
                    Err(ProcessFailure::Unconfirmed {
                        error: ProcessError::UnconfirmedTermination(_),
                        stop_handle: Some(_)
                    })
                ));
            }
            assert_eq!(spy.last_env_policy, Some(codex_policy));
        }

        #[test]
        fn sync_runner_spawner_forwards_run_plan_provider_env_policies() {
            use std::fs;
            use std::path::PathBuf;
            use std::sync::atomic::{AtomicU64, Ordering};
            use symbiote_adapter_cli::{ChildEnvPolicy, SharedProcessRunner};

            static COUNTER: AtomicU64 = AtomicU64::new(0);
            struct ScopedDir(PathBuf);
            impl Drop for ScopedDir {
                fn drop(&mut self) {
                    drop(fs::remove_dir_all(&self.0));
                }
            }

            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = ScopedDir(
                std::env::temp_dir()
                    .join(format!("symbiote-lib-sync-spawner-env-{}-{seq}", std::process::id())),
            );
            assert!(fs::create_dir_all(&dir.0).is_ok());
            let plan_file = dir.0.join("plan.yaml");
            assert!(
                fs::write(&plan_file, "tasks:\n- id: T-1\n  title: First\n  status: pending\n")
                    .is_ok()
            );
            let Some(plan_str) = plan_file.to_str() else {
                return;
            };

            let mut agy_fake = FakeProcessRunner::new();
            agy_fake.push_stdout(
                json!({
                    "status": "SUCCESS",
                    "structured_output": { "outcome": 1, "context_delta": ["t1-agy"] }
                })
                .to_string(),
            );
            let agy_shared = SharedProcessRunner::new(agy_fake);
            let agy_cmd = parse_cli_args(["run-plan", plan_str, "--provider", "agy", "--json"]);
            assert!(agy_cmd.is_ok());
            if let Ok(cmd) = agy_cmd {
                assert!(execute_command_with(&cmd, agy_shared.clone(), |_| None).is_ok());
                let policies =
                    agy_shared.inspect(|r| r.recorded_env_policies().to_vec()).unwrap_or_default();
                assert_eq!(policies, vec![ChildEnvPolicy::network_proxy_and_ca()]);
            }

            let mut codex_fake = FakeProcessRunner::new();
            codex_fake.push_stdout(
                json!({
                    "type": "item.completed",
                    "item": {
                        "type": "agent_message",
                        "text": json!({ "outcome": 1, "context_delta": ["t1-codex"] }).to_string()
                    }
                })
                .to_string(),
            );
            let codex_shared = SharedProcessRunner::new(codex_fake);
            let codex_cmd = parse_cli_args(["run-plan", plan_str, "--provider", "codex", "--json"]);
            assert!(codex_cmd.is_ok());
            if let Ok(cmd) = codex_cmd {
                assert!(execute_command_with(&cmd, codex_shared.clone(), |_| None).is_ok());
                let policies = codex_shared
                    .inspect(|r| r.recorded_env_policies().to_vec())
                    .unwrap_or_default();
                assert_eq!(policies, vec![ChildEnvPolicy::codex_operational()]);
            }
        }
    }

    mod run_cli {
        use super::*;

        #[test]
        fn runs_demo_dst_schema_and_rejects_invalid_args() {
            let demo_out = run_cli(["demo"]);
            assert!(demo_out.is_ok());
            if let Ok(text) = demo_out {
                assert!(text.contains("splices_admitted: 2"));
            }

            let dst_out = run_cli(["dst", "--seeds", "2"]);
            assert!(dst_out.is_ok());
            if let Ok(text) = dst_out {
                assert!(text.contains("seeds_executed: 2"));
                assert!(text.contains("oracle_failures: 0"));
            }

            let schema_out = run_cli(["schema"]);
            assert!(schema_out.is_ok());
            if let Ok(text) = schema_out {
                assert!(serde_json::from_str::<Value>(&text).is_ok());
            }

            assert_eq!(
                run_cli(Vec::<String>::new()),
                Err(AppError::Parse(CliParseError::MissingSubcommand))
            );
        }
    }

    mod execute_run_plan_command {
        use std::fs;
        use std::io;
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicU64, Ordering};

        use super::*;

        static CMD_PLAN_COUNTER: AtomicU64 = AtomicU64::new(0);
        const MAX_CMD_PLAN_DIR_ATTEMPTS: usize = 64;

        struct TempCmdDir {
            path: PathBuf,
        }

        impl TempCmdDir {
            fn new() -> io::Result<Self> {
                Self::create_in(&std::env::temp_dir(), &CMD_PLAN_COUNTER, MAX_CMD_PLAN_DIR_ATTEMPTS)
            }

            fn create_in(
                base: &Path,
                counter: &AtomicU64,
                max_attempts: usize,
            ) -> io::Result<Self> {
                let pid = std::process::id();
                for _ in 0..max_attempts {
                    let seq = counter.fetch_add(1, Ordering::Relaxed);
                    let path = base.join(format!("symbiote-lib-run-plan-{pid}-{seq}"));
                    match fs::create_dir(&path) {
                        Ok(()) => return Ok(Self { path }),
                        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(err) => return Err(err),
                    }
                }
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "failed to create exclusive command temp dir under `{}` after {max_attempts} attempts",
                        base.display()
                    ),
                ))
            }

            fn path(&self) -> &Path {
                &self.path
            }
        }

        impl Drop for TempCmdDir {
            fn drop(&mut self) {
                drop(fs::remove_dir_all(&self.path));
            }
        }

        #[test]
        fn dispatches_run_plan_dry_run_and_execute_via_execute_command_with() {
            let tmp = TempCmdDir::new();
            assert!(tmp.is_ok());
            let Ok(tmp) = tmp else {
                return;
            };
            let dir = tmp.path();
            let plan_file = dir.join("plan.yaml");
            assert!(
                fs::write(&plan_file, "tasks:\n- id: T-1\n  title: First\n  status: pending\n",)
                    .is_ok()
            );
            if let Some(path_str) = plan_file.to_str() {
                let dry_cmd = parse_cli_args(["run-plan", path_str, "--dry-run", "--json"]);
                assert!(dry_cmd.is_ok());
                if let Ok(cmd) = dry_cmd {
                    let dry_out = execute_command_with(&cmd, FakeProcessRunner::new(), |_| None);
                    assert!(dry_out.is_ok());
                    if let Ok(raw) = dry_out {
                        let parsed = serde_json::from_str::<Value>(&raw);
                        assert_eq!(parsed.ok().map(|v| v["mode"].clone()), Some(json!("dry-run")));
                    }
                }

                let mut runner = FakeProcessRunner::new();
                runner.push_stdout(
                    json!({
                        "status": "SUCCESS",
                        "structured_output": { "outcome": 1, "context_delta": ["t1-ok"] }
                    })
                    .to_string(),
                );
                let exec_cmd = parse_cli_args([
                    "run-plan",
                    path_str,
                    "--state-dir",
                    dir.join("state").to_str().unwrap_or("state"),
                    "--json",
                ]);
                assert!(exec_cmd.is_ok());
                if let Ok(cmd) = exec_cmd {
                    let exec_out = execute_command_with(&cmd, runner, |_| None);
                    assert!(exec_out.is_ok());
                    if let Ok(raw) = exec_out {
                        let parsed = serde_json::from_str::<Value>(&raw);
                        assert_eq!(parsed.ok().map(|v| v["mode"].clone()), Some(json!("execute")));
                    }
                }

                if let Some(state_str) = dir.join("state").to_str() {
                    let status_cmd = parse_cli_args(["status", state_str, "--json"]);
                    assert!(status_cmd.is_ok());
                    if let Ok(cmd) = status_cmd {
                        let status_out =
                            execute_command_with(&cmd, FakeProcessRunner::new(), |_| None);
                        assert!(status_out.is_ok());
                        if let Ok(raw) = status_out {
                            let parsed = serde_json::from_str::<Value>(&raw);
                            assert_eq!(
                                parsed.ok().map(|v| v["disposition"].clone()),
                                Some(json!("completed"))
                            );
                        }
                    }
                }
            }
        }

        #[test]
        fn temp_cmd_dir_preserves_preexisting_marker_on_collision_and_early_error() {
            let sandbox = TempCmdDir::new();
            assert!(sandbox.is_ok());
            let Ok(sandbox) = sandbox else {
                return;
            };
            let pid = std::process::id();
            let colliding = sandbox.path().join(format!("symbiote-lib-run-plan-{pid}-0"));
            let marker = colliding.join("owner");
            assert!(fs::create_dir(&colliding).is_ok());
            assert!(fs::write(&marker, b"previous owner").is_ok());

            assert!(TempCmdDir::create_in(sandbox.path(), &AtomicU64::new(0), 1).is_err());
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

            let owned = TempCmdDir::create_in(sandbox.path(), &AtomicU64::new(0), 4);
            assert!(owned.is_ok());
            if let Ok(dir) = owned {
                let owned_path = dir.path().to_path_buf();
                assert_ne!(owned_path, colliding);
                let bad_plan = owned_path.join("bad.yaml");
                assert!(fs::write(&bad_plan, "not: [valid").is_ok());
                let raw = bad_plan.to_str();
                assert!(raw.is_some());
                if let Some(raw) = raw {
                    let parsed = parse_cli_args(["run-plan", raw, "--dry-run"]);
                    assert!(parsed.is_ok());
                    if let Ok(cmd) = parsed {
                        assert!(
                            execute_command_with(&cmd, FakeProcessRunner::new(), |_| None).is_err()
                        );
                    }
                }
                drop(dir);
                assert!(!owned_path.exists());
            }
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
        }
    }

    mod execute_plan_with_spawner {
        use symbiote_adapter_cli::ThreadedProcessSpawner;

        use super::super::{
            CatalogMode, CliExecutionMode, CliProviderChoice, ExecutionMode, MaxBlockedPolls,
            MaxTicks, OutputFormat, PlanExecutionOutput, PlanFilterMode, PlanPath, PollIntervalMs,
            ResumeMode, RunPlanOptions, execute_plan_with_spawner,
        };
        use super::*;

        #[test]
        fn delegates_to_composition_root_system_clock_for_dry_run() {
            let unique = std::process::id();
            let dir = std::env::temp_dir().join(format!("symbiote-lib-exec-plan-{unique}"));
            drop(std::fs::create_dir_all(&dir));
            let plan_file = dir.join("plan.yaml");
            let write_ok = std::fs::write(
                &plan_file,
                "tasks:\n  - id: T-1\n    title: Check\n    status: pending\n    depends_on: []\n",
            );
            assert!(write_ok.is_ok());
            if let Some(raw) = plan_file.to_str()
                && let Ok(plan_path) = PlanPath::try_new(raw.to_owned())
            {
                let opts = RunPlanOptions {
                    plan_path,
                    provider: CliProviderChoice::Agy,
                    worker_mode: CliExecutionMode::ReadOnly,
                    model: None,
                    capacity: symbiote_scheduler::Capacity::const_new::<1>(),
                    filter: PlanFilterMode::Runnable,
                    catalog: CatalogMode::None,
                    state_dir: None,
                    resume: ResumeMode::Fresh,
                    execution_mode: ExecutionMode::DryRun,
                    max_ticks: MaxTicks::const_new::<16>(),
                    poll_ms: PollIntervalMs::const_new::<1>(),
                    max_blocked_polls: MaxBlockedPolls::const_new::<16>(),
                    format: OutputFormat::Json,
                };
                let out = execute_plan_with_spawner(
                    &opts,
                    ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                    |_| {},
                    |_| {},
                );
                assert!(matches!(out, Ok(PlanExecutionOutput::DryRun(_))));
            }
            drop(std::fs::remove_dir_all(&dir));
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use serde_json::Value;
    use symbiote_adapter_cli::FakeProcessRunner;

    use super::{execute_command_with, parse_cli_args};

    mod execute_command_with {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn demo_json_command_is_deterministic_for_any_seed(seed in any::<u64>()) {
                let seed_arg = seed.to_string();
                let parsed = parse_cli_args(["demo", "--seed", seed_arg.as_str(), "--json"]);
                prop_assert!(parsed.is_ok());
                if let Ok(cmd) = parsed {
                    let first = execute_command_with(&cmd, FakeProcessRunner::new(), |_| None);
                    let second = execute_command_with(&cmd, FakeProcessRunner::new(), |_| None);
                    prop_assert_eq!(&first, &second);
                    if let Ok(raw) = first {
                        let val = serde_json::from_str::<Value>(&raw);
                        prop_assert!(val.is_ok());
                        if let Ok(v) = val {
                            prop_assert_eq!(v["seed"].as_u64(), Some(seed));
                            prop_assert_eq!(v["splices_admitted"].as_u64(), Some(2));
                        }
                    }
                }
            }

            #[test]
            fn run_command_forwards_provider_env_policy_through_dyn_process_runner(
                use_codex in any::<bool>(),
                budget_ms in 1u64..=10_000,
                cancelled_flag in any::<bool>(),
            ) {
                use std::sync::atomic::{AtomicBool, Ordering};
                use serde_json::json;
                use symbiote_adapter_cli::{
                    ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin,
                    ProcessError, ProcessExit, ProcessFailure, ProcessOutput, ProcessRunner,
                    ProgramName, SharedProcessRunner,
                };

                #[derive(Default)]
                struct PropEnvSpyRunner {
                    env_policy: Option<ChildEnvPolicy>,
                    timeout: Option<CliTimeoutSecs>,
                    budget_ms: Option<u64>,
                    cancelled: Option<bool>,
                }

                impl ProcessRunner for PropEnvSpyRunner {
                    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                        Ok(ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new()))
                    }

                    fn run_with_env_policy(
                        &mut self,
                        _spec: &CommandSpec,
                        env_policy: &ChildEnvPolicy,
                        timeout: Option<CliTimeoutSecs>,
                        budget_ms: Option<u64>,
                        cancelled: Option<&AtomicBool>,
                    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
                        self.env_policy = Some(env_policy.clone());
                        self.timeout = timeout;
                        self.budget_ms = budget_ms;
                        self.cancelled = cancelled.map(|flag| flag.load(Ordering::Acquire));
                        Ok(Some(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            "ok".to_owned(),
                            String::new(),
                        )))
                    }
                }

                let expected_policy = if use_codex {
                    ChildEnvPolicy::codex_operational()
                } else {
                    ChildEnvPolicy::network_proxy_and_ca()
                };
                let mut spy = PropEnvSpyRunner::default();
                let spec = CommandSpec {
                    program: ProgramName::AGY,
                    args: CommandArgs::empty(),
                    stdin: CommandStdin::empty(),
                    working_dir: None,
                };
                let limit = CliTimeoutSecs::const_new::<5>();
                let cancel = AtomicBool::new(cancelled_flag);
                let direct_res = super::super::DynProcessRunner(&mut spy).run_with_env_policy(
                    &spec,
                    &expected_policy,
                    Some(limit),
                    Some(budget_ms),
                    Some(&cancel),
                );
                prop_assert!(direct_res.is_ok());
                prop_assert_eq!(spy.env_policy, Some(expected_policy.clone()));
                prop_assert_eq!(spy.timeout, Some(limit));
                prop_assert_eq!(spy.budget_ms, Some(budget_ms));
                prop_assert_eq!(spy.cancelled, Some(cancelled_flag));

                let mut fake = FakeProcessRunner::new();
                for note in ["p", "v"] {
                    let payload = if use_codex {
                        json!({
                            "type": "item.completed",
                            "item": {
                                "type": "agent_message",
                                "text": json!({ "outcome": 1, "context_delta": [note] }).to_string()
                            }
                        })
                    } else {
                        json!({
                            "status": "SUCCESS",
                            "structured_output": { "outcome": 1, "context_delta": [note] }
                        })
                    };
                    fake.push_stdout(payload.to_string());
                }
                let shared = SharedProcessRunner::new(fake);
                let provider = if use_codex { "codex" } else { "agy" };
                let parsed = parse_cli_args(["run", "--provider", provider, "--goal", "g"]);
                prop_assert!(parsed.is_ok());
                if let Ok(cmd) = parsed {
                    let res = execute_command_with(&cmd, shared.clone(), |_| None);
                    prop_assert!(res.is_ok());
                    let recorded = shared
                        .inspect(|r| r.recorded_env_policies().to_vec())
                        .unwrap_or_default();
                    prop_assert_eq!(recorded, vec![expected_policy; 2]);
                }
            }

            #[test]
            fn sync_runner_spawner_forwards_env_policy_and_maps_all_runner_outcomes(
                use_codex in any::<bool>(),
                budget_ms in 1u64..=10_000,
            ) {
                use std::sync::atomic::AtomicBool;
                use symbiote_adapter_cli::{
                    ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin,
                    ProcessError, ProcessExit, ProcessFailure, ProcessOutput, ProcessRunner,
                    ProcessSpawner, ProgramName, SpawnedProcess,
                };

                struct PropSyncSpy {
                    mode: u8,
                    env_policy: Option<ChildEnvPolicy>,
                    timeout: Option<CliTimeoutSecs>,
                    budget_ms: Option<u64>,
                }

                impl ProcessRunner for PropSyncSpy {
                    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                        Ok(ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new()))
                    }

                    fn run_with_env_policy(
                        &mut self,
                        _spec: &CommandSpec,
                        env_policy: &ChildEnvPolicy,
                        timeout: Option<CliTimeoutSecs>,
                        budget_ms: Option<u64>,
                        _cancelled: Option<&AtomicBool>,
                    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
                        self.env_policy = Some(env_policy.clone());
                        self.timeout = timeout;
                        self.budget_ms = budget_ms;
                        match self.mode {
                            0 => Ok(Some(ProcessOutput::new(
                                ProcessExit::SUCCESS,
                                "env-ok".to_owned(),
                                String::new(),
                            ))),
                            1 => Ok(None),
                            _ => Err(ProcessFailure::from_error(ProcessError::TimedOut {
                                timeout: timeout.unwrap_or(CliTimeoutSecs::DEFAULT),
                            })),
                        }
                    }
                }

                let policy = if use_codex {
                    ChildEnvPolicy::codex_operational()
                } else {
                    ChildEnvPolicy::network_proxy_and_ca()
                };
                let limit = CliTimeoutSecs::const_new::<6>();
                let spec = CommandSpec {
                    program: ProgramName::AGY,
                    args: CommandArgs::empty(),
                    stdin: CommandStdin::empty(),
                    working_dir: None,
                };
                for outcome_mode in 0u8..=2u8 {
                    let mut spy = PropSyncSpy {
                        mode: outcome_mode,
                        env_policy: None,
                        timeout: None,
                        budget_ms: None,
                    };
                    let res = super::super::SyncRunnerSpawner(&mut spy).spawn_with_env_policy(
                        &spec,
                        &policy,
                        Some(limit),
                        Some(budget_ms),
                    );
                    prop_assert_eq!(spy.env_policy, Some(policy.clone()));
                    prop_assert_eq!(spy.timeout, Some(limit));
                    prop_assert_eq!(spy.budget_ms, Some(budget_ms));
                    match outcome_mode {
                        0 => {
                            prop_assert!(res.is_ok());
                            if let Ok(mut handle) = res {
                                let waited = handle.try_wait();
                                prop_assert_eq!(
                                    waited.as_ref().map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                                    Ok(Some("env-ok"))
                                );
                            }
                        }
                        1 => {
                            let is_missing_output = matches!(
                                res,
                                Err(ProcessFailure::Terminal(ProcessError::IoFailed(_)))
                            );
                            prop_assert!(is_missing_output);
                        }
                        _ => {
                            let is_timeout = matches!(
                                res,
                                Err(ProcessFailure::Terminal(ProcessError::TimedOut { timeout }))
                                    if timeout == limit
                            );
                            prop_assert!(is_timeout);
                        }
                    }
                }
            }
        }
    }

    mod execute_plan_with_spawner {
        use proptest::prelude::*;
        use symbiote_adapter_cli::{FakeProcessRunner, ThreadedProcessSpawner};

        use super::super::{
            CatalogMode, CliExecutionMode, CliProviderChoice, ExecutionMode, MaxBlockedPolls,
            MaxTicks, OutputFormat, PlanFilterMode, PlanPath, PollIntervalMs, ResumeMode,
            RunPlanOptions, execute_plan_with_spawner,
        };

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn rejects_nonexistent_plan_path_fail_closed(suffix in "[a-z0-9]{4,12}") {
                let path = format!("/nonexistent-symbiote-plan-{suffix}/plan.yaml");
                if let Ok(plan_path) = PlanPath::try_new(path) {
                    let opts = RunPlanOptions {
                        plan_path,
                        provider: CliProviderChoice::Agy,
                        worker_mode: CliExecutionMode::ReadOnly,
                        model: None,
                        capacity: symbiote_scheduler::Capacity::const_new::<1>(),
                        filter: PlanFilterMode::Runnable,
                        catalog: CatalogMode::None,
                        state_dir: None,
                        resume: ResumeMode::Fresh,
                        execution_mode: ExecutionMode::DryRun,
                        max_ticks: MaxTicks::const_new::<16>(),
                        poll_ms: PollIntervalMs::const_new::<1>(),
                        max_blocked_polls: MaxBlockedPolls::const_new::<16>(),
                        format: OutputFormat::Json,
                    };
                    let out = execute_plan_with_spawner(
                        &opts,
                        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                        |_| {},
                        |_| {},
                    );
                    prop_assert!(out.is_err());
                }
            }
        }
    }
}
