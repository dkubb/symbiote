//! Thin composition root library for the Symbiote Petri-net agentic harness.
//!
//! Wires CLI argument validation, simulation commands, structured schema
//! export, and provider-backed `Coordinator` execution with zero domain logic
//! inside the application crate.

#![forbid(unsafe_code)]

mod cli;
mod format;
mod session;

use std::sync::atomic::AtomicBool;

use symbiote_adapter_cli::{
    CliProviderKind, CliWorkerPort, CommandSpec, ProcessError, ProcessOutput, ProcessRunner,
    StdProcessRunner,
};
use symbiote_adapter_llm::{CurlHttpTransport, OpenResponsesWorkerPort};
use symbiote_sim::{FaultProfile, run_hierarchical_splice_demo, run_seed_sweep};

struct DynProcessRunner<'a>(&'a mut dyn ProcessRunner);

impl ProcessRunner for DynProcessRunner<'_> {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.0.run(spec)
    }

    fn run_cancellable(
        &mut self,
        spec: &CommandSpec,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.0.run_cancellable(spec, cancelled)
    }
}

fn execute_command_dyn(
    command: &CliCommand,
    runner: &mut dyn ProcessRunner,
    env_get: &dyn Fn(&str) -> Option<String>,
) -> Result<String, AppError> {
    match command {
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
                    let cfg = build_cli_provider_config(CliProviderKind::Agy, opts.model.clone());
                    let worker = CliWorkerPort::new(cfg, dyn_runner, catalog_ids);
                    execute_session_with_worker(
                        ProviderChoice::Agy,
                        &opts.goal,
                        opts.max_ticks,
                        worker,
                    )?
                }
                ProviderChoice::Codex => {
                    let cfg = build_cli_provider_config(CliProviderKind::Codex, opts.model.clone());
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
    }
}

pub use crate::cli::{
    AppCommand, CliCommand, CliParseError, DEFAULT_DST_SEEDS, DEFAULT_MAX_TICKS, DEFAULT_SEED,
    DemoMode, DemoOptions, DstOptions, GoalText, MaxTicks, OutputFormat, ProviderChoice,
    RunOptions, SeedCount, parse_cli_args, usage_text,
};
pub use crate::format::{
    format_demo_report, format_dst_reports, format_provider_schema, format_session_summary,
};
pub use crate::session::{
    AppError, CAP_CODE, CAP_DRAFT, CAP_INTEGRATE, CAP_PLAN, CAP_REMEDIATE, CAP_TESTS, CAP_VERIFY,
    DEFAULT_SESSION_CAPACITY, EventCount, HaltKind, MAX_SCOPE_ROLLUPS, PATTERN_FAN_OUT_IMPLEMENT,
    PATTERN_REMEDIATION, ScopeRollupList, ScopeRollupListError, SessionSummary,
    build_cli_provider_config, build_starter_catalog, build_starter_workflow,
    execute_session_with_worker, resolve_openresponses_config, starter_catalog_ids,
};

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
    execute_command_dyn(command, &mut runner, &env_get)
}

/// Parse CLI arguments and execute the selected [`AppCommand`] with production
/// [`StdProcessRunner`] and process environment lookup.
///
/// # Errors
///
/// Returns [`AppError`] if argument parsing, configuration validation,
/// simulation, or provider `Session` execution fails.
pub fn run_cli<I, S>(args: I) -> Result<String, AppError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let command = parse_cli_args(args)?;
    execute_command_with(&command, StdProcessRunner::new(), |key| std::env::var(key).ok())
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

    mod dyn_process_runner {
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};

        use symbiote_adapter_cli::{
            CommandArgs, CommandSpec, CommandStdin, FakeProcessRunner, ProcessExit, ProcessOutput,
            ProcessRunner, ProgramName,
        };

        use super::super::DynProcessRunner;

        #[test]
        fn forwards_run_cancellable_to_inner_runner() {
            let mut fake = FakeProcessRunner::new();
            fake.push_stdout("ok");
            let shared = Arc::new(Mutex::new(fake));
            let mut inner = Arc::clone(&shared);
            let spec = CommandSpec {
                program: ProgramName::AGY,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            };

            {
                let _held = shared.lock();
                let mut wrapper = DynProcessRunner(&mut inner);
                let cancelled = AtomicBool::new(true);
                assert_eq!(wrapper.run_cancellable(&spec, &cancelled), Ok(None));
            }

            let mut wrapper = DynProcessRunner(&mut inner);
            let active = AtomicBool::new(false);
            assert_eq!(
                wrapper.run_cancellable(&spec, &active),
                Ok(Some(ProcessOutput {
                    exit: ProcessExit::SUCCESS,
                    stdout: "ok".to_owned(),
                    stderr: String::new(),
                }))
            );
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
        }
    }
}
