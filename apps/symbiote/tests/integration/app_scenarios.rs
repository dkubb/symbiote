//! Executable behavioral scenarios bound 1:1 to `spec/features/app.feature`.

#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

#[cfg(unix)]
#[path = "app_scenarios/long_log.rs"]
mod long_log;
#[path = "../support/manifest_dir.rs"]
mod manifest_dir;
#[cfg(target_os = "macos")]
#[path = "app_scenarios/no_ps.rs"]
mod no_ps;
#[path = "app_scenarios/run_signals.rs"]
mod run_signals;
#[cfg(unix)]
#[path = "app_scenarios/stop_signals.rs"]
mod stop_signals;
#[path = "../support/worker_wait.rs"]
mod worker_wait;

use core::str::FromStr;
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};

use serde_json::{Value, json};
use symbiote::{
    AppError, CAP_PLAN, CAP_REMEDIATE, CAP_VERIFY, CatalogMode, CliExecutionMode, CliParseError,
    CliProviderChoice, ContextRecoveryStatus, ExecutionMode, GoalText, HaltKind, MaxBlockedPolls,
    MaxTicks, OutputFormat, PlanCapacity, PlanExecutionOutput, PlanFilterMode, PlanPath,
    PollIntervalMs, ProviderChoice, ResumeMode, RunPlanOptions, StateDirPath, StatusDisposition,
    execute_command_with, execute_plan_with_spawner, execute_plan_with_spawner_and_clock,
    execute_session_with_worker, inspect_session_status, parse_cli_args,
    resolve_openresponses_config, run_cli, starter_catalog_ids,
};
#[cfg(feature = "sim")]
use symbiote_adapter_cli::{ChildEnvPolicy, CliTimeoutSecs, StdProcessRunner};
use symbiote_adapter_cli::{
    CommandSpec, FakeProcessRunner, ProcessError, ProcessExit, ProcessOutput, ProcessRunner,
    SharedProcessRunner, ThreadedProcessSpawner,
};
use symbiote_adapter_llm::{FakeHttpTransport, OpenResponsesWorkerPort};
#[cfg(feature = "sim")]
use symbiote_kernel::EpochMillis;
use symbiote_kernel::{CapabilityId, FailureKind, JobId, JobPhase, ROOT_SCOPE_ID, RevisionId};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};
#[cfg(feature = "sim")]
use symbiote_runtime::{ClockPort, MonotonicInstant};
use symbiote_runtime::{
    DispatchedJob, ExpansionProposal, ManualClock, WorkerError, WorkerPort, WorkerReport,
};
use symbiote_scheduler::Capacity;
#[cfg(feature = "sim")]
use symbiote_sim::{EXPECTED_DEMO_CONTEXT, SimChildScript, SimClock, SimProcessControlPort};

#[cfg(feature = "sim")]
fn canonical_context() -> Vec<String> {
    EXPECTED_DEMO_CONTEXT.iter().map(|s| (*s).to_owned()).collect()
}

fn assert_executed(
    res: Result<PlanExecutionOutput, AppError>,
    label: &str,
) -> Option<PlanExecutionOutput> {
    assert!(matches!(res, Ok(PlanExecutionOutput::Executed(_))), "{label} failed: {res:?}");
    res.ok()
}

fn run_tracked_plan_with_manual_clock<R>(
    opts: &RunPlanOptions,
    runner: R,
    on_line: impl FnMut(&str),
    label: &str,
) -> Option<PlanExecutionOutput>
where
    R: ProcessRunner + Clone + Send + 'static,
{
    let (spawner, sleep) = worker_wait::tracked_threaded_spawner(runner);
    assert_executed(
        execute_plan_with_spawner_and_clock(
            opts,
            spawner,
            Arc::new(ManualClock::new()),
            sleep,
            on_line,
        ),
        label,
    )
}

/// Bound to `spec/features/app.feature` (`@APP-01`).
#[cfg(feature = "sim")]
#[test]
fn app_01_clean_demo_emits_human_readable_metrics_scope_rollup_and_canonical_context() {
    let result = run_cli(["demo"]);
    assert!(result.is_ok());
    if let Ok(text) = result {
        assert!(text.contains("seed: 1"));
        assert!(text.contains("splices_admitted: 2"));
        assert!(text.contains("crashes_recovered: 0"));
        assert!(text.contains("retries_executed: 0"));
        assert!(text.contains("confluence_trials_passed: 12"));
        assert!(text.contains("scope=1 parent=root revision=3 open_jobs=0"));
        assert!(text.contains("scope=2 parent=1"));
        let expected_joined = format!("final_context: [{}]", EXPECTED_DEMO_CONTEXT.join(", "));
        assert!(text.contains(&expected_joined));
    }
}

/// Bound to `spec/features/app.feature` (`@APP-02`).
#[cfg(feature = "sim")]
#[test]
fn app_02_chaos_json_demo_emits_structured_metrics_scope_rollup_and_canonical_context() {
    let result = run_cli(["demo", "--seed", "7", "--chaos", "--json"]);
    assert!(result.is_ok());
    if let Ok(raw) = result {
        let parsed = serde_json::from_str::<Value>(&raw);
        assert!(parsed.is_ok());
        if let Ok(val) = parsed {
            assert_eq!(val["seed"], 7);
            assert!(val["ticks"].as_u64().is_some_and(|n| n > 0));
            assert!(val["accepted_events"].as_u64().is_some_and(|n| n > 0));
            assert!(val["rejected_events"].is_u64());
            assert_eq!(val["splices_admitted"], 2);
            assert!(val["retries_executed"].is_u64());
            assert!(val["crashes_recovered"].is_u64());
            assert_eq!(val["confluence_trials_passed"], 12);

            let scopes = val["scope_rollup"].as_array();
            assert_eq!(scopes.map(Vec::len), Some(2));
            if let Some(arr) = scopes {
                assert!(arr.iter().all(|s| {
                    s["output_state"] == "returned"
                        && s["drain_state"] == "drained"
                        && s["open_jobs"] == 0
                }));
            }

            let items: Vec<String> = val["final_context"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect();
            assert_eq!(items, canonical_context());
        }
    }
}

/// Bound to `spec/features/app.feature` (`@APP-03`).
#[cfg(feature = "sim")]
#[test]
fn app_03_dst_multi_seed_chaos_sweep_reports_zero_oracle_failures_in_text_and_json() {
    let text_res = run_cli(["dst", "--start-seed", "1", "--seeds", "5"]);
    assert!(text_res.is_ok());
    if let Ok(text) = text_res {
        assert!(text.contains("start_seed: 1"));
        assert!(text.contains("seeds_executed: 5"));
        assert!(text.contains("oracle_failures: 0"));
        assert!(text.contains("total_splices_admitted: 10"));
    }

    let json_res = run_cli(["dst", "--start-seed", "1", "--seeds", "5", "--json"]);
    assert!(json_res.is_ok());
    if let Ok(raw) = json_res {
        let parsed = serde_json::from_str::<Value>(&raw);
        assert!(parsed.is_ok());
        if let Ok(val) = parsed {
            assert_eq!(val["start_seed"], 1);
            assert_eq!(val["seeds_executed"], 5);
            assert_eq!(val["oracle_failures"], 0);
            assert_eq!(val["total_splices_admitted"], 10);
            assert_eq!(val["reports"].as_array().map(Vec::len), Some(5));
        }
    }
}

/// Bound to `spec/features/app.feature` (`@APP-04`).
#[test]
fn app_04_schema_emits_pretty_provider_response_json_schema() {
    let res = run_cli(["schema"]);
    assert!(res.is_ok());
    if let Ok(raw) = res {
        assert!(raw.contains('\n'));
        let parsed = serde_json::from_str::<Value>(&raw);
        assert!(parsed.is_ok());
        if let Ok(val) = parsed {
            assert_eq!(val["type"], "object");
            assert!(val["properties"]["outcome"].is_object());
            assert!(val["properties"]["context_delta"].is_object());
            assert!(val["properties"]["expansion"].is_object());
            assert!(val["$defs"].is_object());
        }
    }
}

/// Bound to `spec/features/app.feature` (`@APP-05`).
#[test]
fn app_05_run_wires_agy_and_codex_with_fake_process_runner_and_pattern_ref_splices() {
    // 1. agy splicing `remediation` from starter PatternCatalog.
    let mut agy_runner = FakeProcessRunner::new();
    agy_runner.push_stdout(
        json!({
            "status": "SUCCESS",
            "structured_output": {
                "outcome": 1,
                "context_delta": ["agy-plan"],
                "expansion": { "PatternRef": { "id": "remediation", "version": 1 } }
            }
        })
        .to_string(),
    );
    agy_runner.push_stdout(
        json!({
            "status": "SUCCESS",
            "structured_output": { "outcome": 1, "context_delta": ["agy-remediate"] }
        })
        .to_string(),
    );
    agy_runner.push_stdout(
        json!({
            "status": "SUCCESS",
            "structured_output": { "outcome": 1, "context_delta": ["agy-verify"] }
        })
        .to_string(),
    );

    let agy_cmd = parse_cli_args(["run", "--provider", "agy", "--goal", "ship app", "--json"]);
    assert!(agy_cmd.is_ok());
    if let Ok(cmd) = agy_cmd {
        let out = execute_command_with(&cmd, agy_runner, |_| None);
        assert!(out.is_ok());
        if let Ok(raw) = out {
            let parsed = serde_json::from_str::<Value>(&raw);
            assert!(parsed.is_ok());
            if let Ok(val) = parsed {
                assert_eq!(val["provider"], "agy");
                assert_eq!(val["splices_admitted"], 1);
                assert_eq!(val["scope_rollup"][0]["revision"], 2);
                assert_eq!(val["scope_rollup"][0]["output_state"], "returned");
                assert_eq!(val["scope_rollup"][0]["drain_state"], "drained");
                assert_eq!(
                    val["final_context"],
                    json!(["ship app", "agy-plan", "agy-remediate", "agy-verify"])
                );
            }
        }
    }

    // 2. codex splicing `fan-out-implement` (draft -> [code, tests] -> integrate) before Verify.
    let mut codex_runner = FakeProcessRunner::new();
    let codex_steps = [
        json!({
            "outcome": 1,
            "context_delta": ["codex-plan"],
            "expansion": { "PatternRef": { "id": "fan-out-implement", "version": 1 } }
        }),
        json!({ "outcome": 1, "context_delta": ["draft"] }),
        json!({ "outcome": 1, "context_delta": ["code"] }),
        json!({ "outcome": 1, "context_delta": ["tests"] }),
        json!({ "outcome": 1, "context_delta": ["integrate"] }),
        json!({ "outcome": 1, "context_delta": ["codex-verify"] }),
    ];
    for payload in codex_steps {
        codex_runner.push_stdout(
            json!({
                "type": "item.completed",
                "item": { "type": "agent_message", "text": payload.to_string() }
            })
            .to_string(),
        );
    }

    let codex_cmd = parse_cli_args(["run", "--provider", "codex", "--goal", "ship app", "--json"]);
    assert!(codex_cmd.is_ok());
    if let Ok(cmd) = codex_cmd {
        let out = execute_command_with(&cmd, codex_runner, |_| None);
        assert!(out.is_ok());
        if let Ok(raw) = out {
            let parsed = serde_json::from_str::<Value>(&raw);
            assert!(parsed.is_ok());
            if let Ok(val) = parsed {
                assert_eq!(val["provider"], "codex");
                assert_eq!(val["splices_admitted"], 1);
                assert_eq!(
                    val["final_context"],
                    json!([
                        "ship app",
                        "codex-plan",
                        "draft",
                        "code",
                        "tests",
                        "integrate",
                        "codex-verify"
                    ])
                );
            }
        }
    }
}

/// Bound to `spec/features/app.feature` (`@APP-06`).
#[test]
fn app_06_run_wires_openresponses_over_fake_http_transport_and_curl_without_leaking_secrets() {
    // 1. Direct injectable execute_session_with_worker over FakeHttpTransport.
    let cmd = parse_cli_args(["run", "--provider", "openresponses", "--goal", "verify llm"]);
    assert!(cmd.is_ok());
    if let Ok(symbiote::CliCommand::Run(opts)) = cmd {
        let env_fn = |key: &str| match key {
            "OPENRESPONSES_BASE_URL" => Some("https://api.example.com/v1".to_owned()),
            "OPENRESPONSES_MODEL" => Some("gpt-5.4".to_owned()),
            "OPENRESPONSES_API_KEY" => Some("sk-app-scenario-secret".to_owned()),
            _ => None,
        };
        let cfg = resolve_openresponses_config(&opts, env_fn);
        assert!(cfg.is_ok());
        if let Ok(resolved) = cfg {
            let mut transport = FakeHttpTransport::new();
            for note in ["http-plan", "http-verify"] {
                let body = symbiote_adapter_llm::HttpResponseBody::try_new(
                    json!({
                        "id": "resp-1",
                        "status": "completed",
                        "output": [{
                            "type": "message",
                            "content": [{
                                "type": "output_text",
                                "text": json!({ "outcome": 1, "context_delta": [note] }).to_string()
                            }]
                        }]
                    })
                    .to_string(),
                );
                assert!(body.is_ok());
                if let Ok(body) = body {
                    transport.push_json_ok(body);
                }
            }
            let worker = OpenResponsesWorkerPort::new(resolved, transport, starter_catalog_ids());
            let goal = GoalText::from_str("verify llm");
            assert!(goal.is_ok());
            if let Ok(g) = goal {
                let summary = execute_session_with_worker(
                    ProviderChoice::OpenResponses,
                    &g,
                    MaxTicks::const_new::<64>(),
                    worker,
                );
                assert!(summary.is_ok());
                if let Ok(rep) = summary {
                    assert_eq!(rep.provider, ProviderChoice::OpenResponses);
                    assert_eq!(
                        rep.final_context.items(),
                        ["verify llm", "http-plan", "http-verify"]
                    );
                    assert_eq!(rep.scope_rollup[0].scope_id, ROOT_SCOPE_ID);
                    assert_eq!(rep.scope_rollup[0].revision, RevisionId::const_new::<1>());
                    assert!(rep.scope_rollup[0].output_state.is_returned());
                    assert!(rep.scope_rollup[0].drain_state.is_drained());
                }
            }
        }
    }

    // 2. End-to-end execute_command_with over CurlHttpTransport<FakeProcessRunner>.
    let mut curl_runner = FakeProcessRunner::new();
    for note in ["curl-plan", "curl-verify"] {
        let body = json!({
            "id": "resp-curl",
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
    let run_cmd =
        parse_cli_args(["run", "--provider", "openresponses", "--goal", "verify curl", "--json"]);
    assert!(run_cmd.is_ok());
    if let Ok(parsed_cmd) = run_cmd {
        let output = execute_command_with(&parsed_cmd, curl_runner, |key| match key {
            "OPENAI_BASE_URL" => Some("https://openai.example.com/v1".to_owned()),
            "OPENRESPONSES_MODEL" => Some("gpt-5.4".to_owned()),
            "OPENAI_API_KEY" => Some("sk-never-leak-me".to_owned()),
            _ => None,
        });
        assert!(output.is_ok());
        if let Ok(raw) = output {
            assert!(!raw.contains("sk-never-leak-me"));
            let val = serde_json::from_str::<Value>(&raw);
            assert!(val.is_ok());
            if let Ok(v) = val {
                assert_eq!(v["provider"], "openresponses");
                assert_eq!(v["final_context"], json!(["verify curl", "curl-plan", "curl-verify"]));
            }
        }
    }
}

/// Bound to `spec/features/app.feature` (`@APP-07`).
#[test]
fn app_07_invalid_flags_domain_violations_and_secret_cli_flags_fail_closed() {
    assert_eq!(parse_cli_args(Vec::<String>::new()), Err(CliParseError::MissingSubcommand));
    assert_eq!(
        parse_cli_args(["bogus"]),
        Err(CliParseError::UnknownSubcommand("bogus".to_owned()))
    );
    #[cfg(feature = "sim")]
    {
        assert_eq!(
            parse_cli_args(["demo", "--unknown"]),
            Err(CliParseError::UnknownFlag("--unknown".to_owned()))
        );
        assert!(matches!(
            parse_cli_args(["dst", "--seeds", "0"]),
            Err(CliParseError::InvalidFlagValue { flag: "--seeds", .. })
        ));
    }
    #[cfg(not(feature = "sim"))]
    {
        assert_eq!(
            parse_cli_args(["demo"]),
            Err(CliParseError::UnknownSubcommand("demo".to_owned()))
        );
        assert_eq!(
            parse_cli_args(["dst"]),
            Err(CliParseError::UnknownSubcommand("dst".to_owned()))
        );
    }
    assert_eq!(
        parse_cli_args(["run", "--provider", "openresponses", "--goal", "g", "--api-key", "sk-x"]),
        Err(CliParseError::SecretFlagForbidden("--api-key"))
    );
    let inline_secret = parse_cli_args([
        "run",
        "--provider",
        "openresponses",
        "--goal",
        "g",
        "--api-key=sk-inline-marker-999",
    ]);
    assert_eq!(inline_secret, Err(CliParseError::SecretFlagForbidden("--api-key")));
    if let Err(err) = inline_secret {
        assert!(!err.to_string().contains("sk-inline-marker-999"));
        assert!(!format!("{err:?}").contains("sk-inline-marker-999"));
    }
    assert_eq!(
        parse_cli_args([
            "run",
            "--provider",
            "agy",
            "--goal",
            "g",
            "--base-url",
            "https://api.example.com/v1",
        ]),
        Err(CliParseError::UnsupportedFlagForProvider {
            flag: "--base-url",
            provider: ProviderChoice::Agy,
        })
    );
}

#[cfg(feature = "sim")]
fn assert_app_08_sim_subcommands(bin: &str) {
    let demo = Command::new(bin).arg("demo").output();
    assert!(demo.is_ok());
    if let Ok(out) = demo {
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("splices_admitted: 2"));
        assert!(stdout.contains("confluence_trials_passed: 12"));
    }

    let chaos_json = Command::new(bin).args(["demo", "--chaos", "--json"]).output();
    assert!(chaos_json.is_ok());
    if let Ok(out) = chaos_json {
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        let parsed = serde_json::from_str::<Value>(&stdout);
        assert!(parsed.is_ok());
        if let Ok(val) = parsed {
            assert_eq!(val["splices_admitted"], 2);
            assert_eq!(val["confluence_trials_passed"], 12);
        }
    }

    let dst = Command::new(bin).args(["dst", "--seeds", "3"]).output();
    assert!(dst.is_ok());
    if let Ok(out) = dst {
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("seeds_executed: 3"));
        assert!(stdout.contains("oracle_failures: 0"));
    }
}

/// Bound to `spec/features/app.feature` (`@APP-08`).
#[test]
fn app_08_live_symbiote_binary_executes_demo_dst_schema_and_rejects_invalid_flags() {
    let bin = env!("CARGO_BIN_EXE_sym");

    #[cfg(feature = "sim")]
    assert_app_08_sim_subcommands(bin);

    let schema = Command::new(bin).arg("schema").output();
    assert!(schema.is_ok());
    if let Ok(out) = schema {
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(serde_json::from_str::<Value>(&stdout).is_ok());
    }

    let bad = Command::new(bin).args(["schema", "--not-a-flag"]).output();
    assert!(bad.is_ok());
    if let Ok(out) = bad {
        assert_eq!(out.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("unknown flag `--not-a-flag`"));
    }

    let secret_inline =
        Command::new(bin).args(["schema", "--api-key=sk-binary-secret-marker-42"]).output();
    assert!(secret_inline.is_ok());
    if let Ok(out) = secret_inline {
        assert_eq!(out.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("secret flag `--api-key` is forbidden"));
        assert!(!stderr.contains("sk-binary-secret-marker-42"));
    }

    for help_args in [
        vec!["--help"],
        vec!["-h"],
        vec!["help"],
        #[cfg(feature = "sim")]
        vec!["demo", "--help"],
        vec!["schema", "--help"],
    ] {
        let help = Command::new(bin).args(&help_args).output();
        assert!(help.is_ok());
        if let Ok(out) = help {
            assert_eq!(out.status.code(), Some(0));
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.contains("Usage:"));
        }
    }

    for ver_args in [vec!["--version"], vec!["-V"]] {
        let ver = Command::new(bin).args(&ver_args).output();
        assert!(ver.is_ok());
        if let Ok(out) = ver {
            assert_eq!(out.status.code(), Some(0));
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.starts_with("sym "));
        }
    }

    let alias_bin = env!("CARGO_BIN_EXE_symbiote");
    let alias_ver = Command::new(alias_bin).arg("--version").output();
    assert!(alias_ver.is_ok());
    if let Ok(out) = alias_ver {
        assert_eq!(out.status.code(), Some(0));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.starts_with("sym "));
    }

    let missing_status =
        Command::new(bin).args(["status", "/nonexistent-symbiote-dir-404"]).output();
    assert!(missing_status.is_ok());
    if let Ok(out) = missing_status {
        assert_eq!(out.status.code(), Some(1));
    }

    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let raw_secret = OsString::from_vec(b"--api-key=\xff\xfe-leak-guard".to_vec());
        let non_utf8_secret = Command::new(bin).arg("schema").arg(raw_secret).output();
        assert!(non_utf8_secret.is_ok());
        if let Ok(out) = non_utf8_secret {
            assert_eq!(out.status.code(), Some(2));
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(stderr.contains("secret flag `--api-key` is forbidden"));
            assert!(!stderr.contains("leak-guard"));
        }
    }
}

/// Regression test: closing the read end of stdout (`symbiote schema`) or stderr
/// (`symbiote unknown`) exits cleanly according to the broken-pipe policy without
/// panicking with Rust exit code 101.
#[test]
fn symbiote_binary_handles_broken_stdout_and_stderr_pipes_without_panicking() {
    use std::io;
    use std::process::Stdio;

    let bin = env!("CARGO_BIN_EXE_sym");

    let checked = (|| -> Option<()> {
        // 1. Broken stdout pipe on `symbiote schema` exits 0 with empty stderr (no panic).
        let (stdout_read, stdout_write) = io::pipe().ok()?;
        drop(stdout_read);
        let schema_broken = Command::new(bin)
            .arg("schema")
            .stdout(Stdio::from(stdout_write))
            .stderr(Stdio::piped())
            .output()
            .ok()?;
        assert_eq!(schema_broken.status.code(), Some(0));
        assert_eq!(schema_broken.stderr, [] as [u8; 0]);

        // 2. Broken stderr pipe on unknown subcommand exits 2 (usage error, not 101) with empty stdout.
        let (stderr_read, stderr_write) = io::pipe().ok()?;
        drop(stderr_read);
        let unknown_broken = Command::new(bin)
            .arg("unknown")
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr_write))
            .output()
            .ok()?;
        assert_eq!(unknown_broken.status.code(), Some(2));
        assert_eq!(unknown_broken.stdout, [] as [u8; 0]);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

enum AsyncWorkerMode {
    CompleteAfterEmptyPolls(usize),
    StayBlocked,
    FailJob,
    EmitUnmatchedGuard,
}

struct AsyncScenarioWorker {
    mode: AsyncWorkerMode,
    pending: VecDeque<Option<WorkerReport<String>>>,
}

impl AsyncScenarioWorker {
    const fn new(mode: AsyncWorkerMode) -> Self {
        Self { mode, pending: VecDeque::new() }
    }

    fn guarded_child_workflow() -> Option<WorkflowNet<symbiote_kernel::CapabilityId, GuardTag>> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let tr = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, Some(GuardTag::const_new::<2>()))],
            vec![p2],
            CAP_REMEDIATE,
        )
        .ok()?;
        let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
        WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
    }
}

macro_rules! stateless_app_scenario_worker_port_boilerplate {
    () => {
        fn send_cancel(&mut self, _job: JobId, _signal: symbiote_runtime::CancelSignal) {}

        fn poll_durable_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
            self.poll_report()
        }

        fn poll_sequenced_report(
            &mut self,
        ) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
            None
        }

        fn acknowledge_report(&mut self, _job: JobId) {}

        fn unacknowledged_report(&self) -> Option<symbiote_runtime::WorkerReport<String>> {
            None
        }

        fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
            None
        }

        fn job_ownership(&self, _job: JobId) -> symbiote_runtime::WorkerJobOwnership {
            symbiote_runtime::WorkerJobOwnership::Unknown
        }

        fn next_job_deadline(
            &self,
            _target: symbiote_runtime::JobDeadlineTarget,
        ) -> Option<symbiote_kernel::EpochMillis> {
            None
        }

        fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
            None
        }

        fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
            None
        }

        fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
            symbiote_runtime::WorkerRetentionState::Clean
        }

        fn verify_session_binding(
            &self,
            expected: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            symbiote_runtime::verify_worker_session_binding(
                self.session_binding(),
                self.retention_state(),
                expected,
            )
        }

        fn bind_session(
            &mut self,
            _binding: symbiote_runtime::SessionBinding,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            Ok(())
        }

        fn session_initial_context(&self) -> Option<&symbiote_runtime::Context<String>> {
            None
        }

        fn verify_session_binding_with_context(
            &self,
            expected: symbiote_runtime::SessionBinding,
            _expected_initial_context: &symbiote_runtime::Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.verify_session_binding(expected)
        }

        fn bind_session_with_context(
            &mut self,
            binding: symbiote_runtime::SessionBinding,
            _initial_context: &symbiote_runtime::Context<String>,
        ) -> Result<(), symbiote_runtime::WorkerSessionError> {
            self.bind_session(binding)
        }

        fn restore_job_report_cursor(
            &mut self,
            _job: JobId,
            _cursor: symbiote_runtime::JobReportCursor,
        ) {
        }

        fn deliver_steering_guidance(
            &mut self,
            _job: JobId,
            _guidance: &[symbiote_runtime::SteeringGuidance],
        ) {
        }
    };
}

impl WorkerPort<String> for AsyncScenarioWorker {
    fn producer_provenance(
        &self,
        _job: &DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        symbiote_runtime::ProducerProvenance::Synthetic
    }

    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        let job_id = job.job_id;
        self.pending.push_back(Some(WorkerReport::Started { job: job_id }));
        match self.mode {
            AsyncWorkerMode::CompleteAfterEmptyPolls(empty_polls) => {
                let note = if *job.input.capability() == CAP_PLAN {
                    "delayed-plan".to_owned()
                } else {
                    "delayed-verify".to_owned()
                };
                for _ in 0..empty_polls {
                    self.pending.push_back(None);
                }
                self.pending.push_back(Some(WorkerReport::Succeeded {
                    job: job_id,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec![note],
                    expansion: None,
                }));
            }
            AsyncWorkerMode::StayBlocked => {}
            AsyncWorkerMode::FailJob => {
                self.pending.push_back(None);
                self.pending.push_back(Some(WorkerReport::Failed {
                    job: job_id,
                    reason: FailureKind::CapabilityError,
                }));
            }
            AsyncWorkerMode::EmitUnmatchedGuard => {
                self.pending.push_back(None);
                self.pending.push_back(Some(WorkerReport::Succeeded {
                    job: job_id,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec!["unmatched".to_owned()],
                    expansion: Self::guarded_child_workflow().map(ExpansionProposal::Inline),
                }));
            }
        }
        Ok(())
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.pending.pop_front().flatten()
    }

    stateless_app_scenario_worker_port_boilerplate!();
}

/// Bound to `spec/features/app.feature` (`@APP-09`).
#[test]
fn app_09_async_worker_polls_through_blocked_ticks_and_fails_closed_on_budget_stuck_or_idle() {
    let goal = GoalText::from_str("async scenario");
    assert!(goal.is_ok());
    if let Ok(g) = goal {
        // 1. One or more empty polls between Started and Succeeded complete cleanly.
        for empty_polls in [0usize, 1, 4] {
            let summary = execute_session_with_worker(
                ProviderChoice::Codex,
                &g,
                MaxTicks::const_new::<128>(),
                AsyncScenarioWorker::new(AsyncWorkerMode::CompleteAfterEmptyPolls(empty_polls)),
            );
            assert!(summary.is_ok());
            if let Ok(rep) = summary {
                assert_eq!(rep.provider, ProviderChoice::Codex);
                assert_eq!(
                    rep.final_context.items(),
                    ["async scenario", "delayed-plan", "delayed-verify"]
                );
                assert_eq!(rep.scope_rollup.len(), 1);
                assert_eq!(rep.scope_rollup[0].scope_id, ROOT_SCOPE_ID);
                assert_eq!(
                    rep.scope_rollup[0].output_state,
                    symbiote_kernel::ScopeOutputState::Returned
                );
                assert_eq!(
                    rep.scope_rollup[0].drain_state,
                    symbiote_kernel::ScopeDrainState::Drained
                );
            }
        }

        // 2. Remaining Blocked past MaxTicks returns AppError::TickBudgetExceeded (transient -> exit 1).
        let blocked_err = execute_session_with_worker(
            ProviderChoice::Codex,
            &g,
            MaxTicks::const_new::<10>(),
            AsyncScenarioWorker::new(AsyncWorkerMode::StayBlocked),
        );
        assert_eq!(
            blocked_err,
            Err(AppError::TickBudgetExceeded {
                limit: MaxTicks::const_new::<10>(),
                resumability: symbiote::BudgetStopResumability::Transient,
            })
        );
        assert_eq!(blocked_err.err().map(|e| e.exit_code()), Some(symbiote::EXIT_CODE_FAILURE));

        // 3. Terminal Stuck and Idle still halt immediately with narrow HaltKind.
        let stuck_err = execute_session_with_worker(
            ProviderChoice::Codex,
            &g,
            MaxTicks::const_new::<32>(),
            AsyncScenarioWorker::new(AsyncWorkerMode::EmitUnmatchedGuard),
        );
        assert_eq!(stuck_err, Err(AppError::SessionHalted(HaltKind::Stuck)));
        if let Err(err) = stuck_err {
            let msg = err.to_string();
            assert!(!msg.contains("without root exit"));
            assert!(msg.contains("unmatched guarded tokens"));
        }
        let idle_err = execute_session_with_worker(
            ProviderChoice::Codex,
            &g,
            MaxTicks::const_new::<32>(),
            AsyncScenarioWorker::new(AsyncWorkerMode::FailJob),
        );
        assert_eq!(idle_err, Err(AppError::SessionHalted(HaltKind::Idle)));
        if let Err(err) = idle_err {
            assert!(!err.to_string().contains("without root exit"));
        }
    }
}

/// Regression test: when `symbiote run` has already returned a root exit token
/// while an active side branch holds an unmatched guarded token, the CLI reports
/// `AppError::SessionHalted(HaltKind::Stuck)` with accurate non-misleading text.
#[test]
fn run_stuck_with_returned_root_exit_and_unmatched_side_branch_reports_accurate_diagnostic() {
    let checked = (|| -> Option<()> {
        let cmd = parse_cli_args(["run", "--provider", "agy", "--goal", "check", "--json"]).ok()?;
        let entry = PlaceId::const_new::<1>();
        let side = PlaceId::const_new::<2>();
        let exit = PlaceId::const_new::<3>();
        let fork = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(entry, None)],
            vec![exit, side],
            CapabilityId::const_new::<20>(),
        )
        .ok()?;
        let guarded = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(side, Some(GuardTag::const_new::<2>()))],
            vec![exit],
            CapabilityId::const_new::<21>(),
        )
        .ok()?;
        let net = PetriNet::try_new(vec![entry, side, exit], vec![fork, guarded]).ok()?;
        let wf = WorkflowNet::try_new(net, entry, exit, Vec::new()).ok()?;

        // Tag 1 sends one token directly to root exit while leaving an unmatched token on `side`.
        let mut stuck_runner = FakeProcessRunner::new();
        for payload in [
            json!({"outcome": 1, "context_delta": ["planned"]}),
            json!({"outcome": 1, "context_delta": ["verified"], "expansion": {"InlineWorkflow": wf.clone()}}),
            json!({"outcome": 1, "context_delta": ["returned"]}),
        ] {
            stuck_runner.push_stdout(
                json!({"status": "SUCCESS", "structured_output": payload}).to_string(),
            );
        }
        let stuck = execute_command_with(&cmd, stuck_runner, |_| None);
        assert_eq!(stuck, Err(AppError::SessionHalted(HaltKind::Stuck)));
        if let Err(err) = stuck {
            let msg = err.to_string();
            assert!(!msg.contains("without root exit"));
            assert!(msg.contains("stuck"));
            assert!(msg.contains("unmatched guarded tokens"));
        }

        // Control: tag 2 matches the side guard and completes cleanly with both exit tokens.
        let mut ok_runner = FakeProcessRunner::new();
        for payload in [
            json!({"outcome": 1, "context_delta": ["planned"]}),
            json!({"outcome": 1, "context_delta": ["verified"], "expansion": {"InlineWorkflow": wf}}),
            json!({"outcome": 2, "context_delta": ["returned"]}),
            json!({"outcome": 1, "context_delta": ["drained"]}),
        ] {
            ok_runner.push_stdout(
                json!({"status": "SUCCESS", "structured_output": payload}).to_string(),
            );
        }
        let ok_res = execute_command_with(&cmd, ok_runner, |_| None).ok()?;
        let summary: Value = serde_json::from_str(&ok_res).ok()?;
        assert_eq!(
            summary["final_context"],
            json!(["check", "planned", "verified", "returned", "drained"])
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/app.feature` (`@APP-10`).
#[test]
fn app_10_completed_session_joins_all_root_exit_tokens() {
    struct MultiExitWorker {
        pending: VecDeque<WorkerReport<String>>,
    }

    impl MultiExitWorker {
        fn inline_fork_to_exit() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let p3 = PlaceId::const_new::<3>();
            let p_exit = PlaceId::const_new::<4>();
            let t_fork = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2, p3],
                CapabilityId::const_new::<20>(),
            )
            .ok()?;
            let t_left = Transition::try_atomic(
                TransitionId::const_new::<2>(),
                vec![InputPort::dependency(p2, None)],
                vec![p_exit],
                CapabilityId::const_new::<21>(),
            )
            .ok()?;
            let t_right = Transition::try_atomic(
                TransitionId::const_new::<3>(),
                vec![InputPort::dependency(p3, None)],
                vec![p_exit],
                CapabilityId::const_new::<22>(),
            )
            .ok()?;
            let net =
                PetriNet::try_new(vec![p1, p2, p3, p_exit], vec![t_fork, t_left, t_right]).ok()?;
            WorkflowNet::try_new(net, p1, p_exit, Vec::new()).ok()
        }
    }

    impl WorkerPort<String> for MultiExitWorker {
        fn producer_provenance(
            &self,
            _job: &DispatchedJob<String>,
        ) -> symbiote_runtime::ProducerProvenance {
            symbiote_runtime::ProducerProvenance::Synthetic
        }

        fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
            let cap = *job.input.capability();
            let (delta, expansion) = if cap == CAP_PLAN {
                (vec!["plan".to_owned()], None)
            } else if cap == CAP_VERIFY {
                (
                    vec!["verify".to_owned()],
                    Self::inline_fork_to_exit().map(ExpansionProposal::Inline),
                )
            } else if cap == CapabilityId::const_new::<20>() {
                (vec!["fork".to_owned()], None)
            } else if cap == CapabilityId::const_new::<21>() {
                (vec!["left-exit".to_owned()], None)
            } else {
                (vec!["right-exit".to_owned()], None)
            };
            self.pending.push_back(WorkerReport::Started { job: job.job_id });
            self.pending.push_back(WorkerReport::Succeeded {
                job: job.job_id,
                outcome: GuardTag::const_new::<1>(),
                context_delta: delta,
                expansion,
            });
            Ok(())
        }

        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            self.pending.pop_front()
        }

        stateless_app_scenario_worker_port_boilerplate!();
    }

    let goal = GoalText::from_str("fork exit");
    assert!(goal.is_ok());
    if let Ok(g) = goal {
        let summary = execute_session_with_worker(
            ProviderChoice::Agy,
            &g,
            MaxTicks::const_new::<64>(),
            MultiExitWorker { pending: VecDeque::new() },
        );
        assert!(summary.is_ok(), "unexpected error: {summary:?}");
        if let Ok(rep) = summary {
            assert_eq!(
                rep.final_context.items(),
                ["fork exit", "plan", "verify", "fork", "left-exit", "right-exit"]
            );
        }
    }
}

/// Bound to `spec/features/app.feature` (`@APP-11`).
#[test]
fn app_11_run_plan_dry_run_compiles_live_plan_yaml_in_text_and_json() {
    let manifest_dir = manifest_dir::verified_manifest_dir();
    assert!(manifest_dir.is_ok(), "unexpected manifest mismatch: {manifest_dir:?}");
    let Ok(manifest_dir) = manifest_dir else {
        return;
    };
    let workspace_plan = manifest_dir.join("../../plan.yaml");
    assert!(workspace_plan.is_file(), "expected live plan.yaml at {}", workspace_plan.display());
    let live_plan = fs::read_to_string(&workspace_plan).unwrap_or_default();
    let task_ids: Vec<&str> =
        live_plan.lines().filter_map(|line| line.strip_prefix("- id: ")).collect();
    assert!(!task_ids.is_empty(), "expected tasks in {}", workspace_plan.display());
    let checked = workspace_plan.to_str().map(|plan_str| {
        // 1. Library run_cli --dry-run (text + JSON) with --filter all so test stays valid
        //    even after every task in plan.yaml reaches status: completed.
        let text_res = run_cli(["run-plan", plan_str, "--filter", "all", "--dry-run"]);
        assert!(text_res.is_ok(), "unexpected dry-run error: {text_res:?}");
        if let Ok(text) = text_res {
            assert!(text.contains("Symbiote Compiled Plan (Dry Run)"));
            assert!(text.contains("filter: all"));
            assert!(text.contains("worker_mode: read-only"));
            for task_id in &task_ids {
                let label = format!("label={task_id}");
                assert!(
                    text.split_whitespace().any(|word| word == label),
                    "the dry run does not show `{task_id}`"
                );
            }
        }

        let json_res = run_cli(["run-plan", plan_str, "--filter", "all", "--dry-run", "--json"]);
        assert!(json_res.is_ok(), "unexpected JSON dry-run error: {json_res:?}");
        if let Ok(raw) = json_res {
            let parsed = serde_json::from_str::<Value>(&raw);
            assert!(parsed.is_ok());
            if let Ok(val) = parsed {
                assert_eq!(val["mode"], "dry-run");
                assert_eq!(val["filter"], "all");
                assert_eq!(val["worker_mode"], "read-only");
                assert_eq!(val["task_count"], task_ids.len());
                assert!(val["steps"].as_array().is_some_and(|arr| !arr.is_empty()));
            }
        }

        // 2. Compiled binary symbiote run-plan --dry-run --json exits 0 with valid JSON stdout.
        let bin = env!("CARGO_BIN_EXE_sym");
        let out = Command::new(bin)
            .args([
                "run-plan",
                plan_str,
                "--filter",
                "all",
                "--worker-mode",
                "workspace-write",
                "--capacity",
                "1",
                "--dry-run",
                "--json",
            ])
            .output();
        assert!(out.is_ok());
        if let Ok(res) = out {
            assert!(res.status.success());
            let stdout = String::from_utf8_lossy(&res.stdout);
            let parsed = serde_json::from_str::<Value>(&stdout);
            assert!(parsed.is_ok());
            if let Ok(val) = parsed {
                assert_eq!(val["mode"], "dry-run");
                assert_eq!(val["worker_mode"], "workspace-write");
                assert!(val["transition_count"].as_u64().is_some_and(|n| n > 0));
            }
        }
    });
    assert_eq!(checked, Some(()));
}

static SCENARIO_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_SCENARIO_DIR_ATTEMPTS: usize = 64;

struct ScenarioTempDir(PathBuf);

impl ScenarioTempDir {
    fn new(label: &str) -> io::Result<Self> {
        Self::create_in(
            &std::env::temp_dir(),
            label,
            &SCENARIO_DIR_COUNTER,
            MAX_SCENARIO_DIR_ATTEMPTS,
        )
    }

    fn create_in(
        base: &Path,
        label: &str,
        counter: &AtomicU64,
        max_attempts: usize,
    ) -> io::Result<Self> {
        let pid = std::process::id();
        for _ in 0..max_attempts {
            let seq = counter.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-app-scenario-{label}-{pid}-{seq}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "failed to create exclusive scenario temp dir under `{}` after {max_attempts} attempts",
                base.display()
            ),
        ))
    }
}

impl Drop for ScenarioTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

#[derive(Clone)]
struct DiamondParallelScenarioRunner {
    barrier: Arc<Barrier>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl ProcessRunner for DiamondParallelScenarioRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        let payload = format!("{}\n{}", spec.args.as_slice().join(" "), spec.stdin.as_str());
        let label = if payload.contains("`T-BRANCH-A`") {
            let _ = self.barrier.wait();
            "branch-a"
        } else if payload.contains("`T-BRANCH-B`") {
            let _ = self.barrier.wait();
            "branch-b"
        } else {
            "merge-c"
        };
        if let Ok(mut guard) = self.calls.lock() {
            guard.push(label.to_owned());
        }
        Ok(ProcessOutput::new(
            ProcessExit::SUCCESS,
            json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 1, "context_delta": [label] }
            })
            .to_string(),
            String::new(),
        ))
    }
}

fn assert_binary_status_completed(state_str: &str) {
    let bin = env!("CARGO_BIN_EXE_sym");
    let status_text = Command::new(bin).args(["status", state_str]).output();
    assert!(status_text.is_ok());
    if let Ok(out) = status_text {
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("disposition: completed"));
        assert!(stdout.contains("merge-c"));
    }

    let status_json = Command::new(bin).args(["status", state_str, "--json"]).output();
    assert!(status_json.is_ok());
    if let Ok(out) = status_json {
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        let parsed = serde_json::from_str::<Value>(&stdout);
        assert!(parsed.is_ok());
        if let Ok(val) = parsed {
            assert_eq!(val["session_id"], 1);
            assert_eq!(val["disposition"], "completed");
            assert_eq!(val["context_status"], "verified");
            assert_eq!(val["admission_count"], 0);
            assert_eq!(val["jobs"].as_array().map(Vec::len), Some(4));
            assert!(val["final_context"].as_array().is_some_and(|arr| arr.len() >= 4));
        }
    }
}

const DIAMOND_SCENARIO_YAML: &str = "\
tasks:
- id: T-PREREQ
  title: Completed setup prerequisite
  status: completed
- id: T-BRANCH-A
  title: Parallel branch A
  description: Build branch A
  status: pending
  depends_on:
  - T-PREREQ
- id: T-BRANCH-B
  title: Parallel branch B
  description: Build branch B
  status: pending
  depends_on:
  - T-PREREQ
- id: T-MERGE
  title: Downstream merge task
  description: Merge A and B
  status: pending
  depends_on:
  - T-BRANCH-A
  - T-BRANCH-B
";

/// Bound to `spec/features/app.feature` (`@APP-12`).
#[test]
fn app_12_run_plan_executes_concurrent_diamond_recovers_via_resume_and_reports_status() {
    let checked = (|| -> Option<()> {
        let tmp = ScenarioTempDir::new("diamond-resume-status").ok()?;
        let plan_file = tmp.0.join("diamond.yaml");
        fs::write(&plan_file, DIAMOND_SCENARIO_YAML).ok()?;
        let plan_str = plan_file.to_str()?;
        let state_dir_path = tmp.0.join("session-state");
        let state_str = state_dir_path.to_str()?;
        let plan_path = PlanPath::from_str(plan_str).ok()?;
        let state_dir = StateDirPath::from_str(state_str).ok()?;

        let calls_part1 = Arc::new(Mutex::new(Vec::new()));
        let runner_part1 = DiamondParallelScenarioRunner {
            barrier: Arc::new(Barrier::new(2)),
            calls: Arc::clone(&calls_part1),
        };
        let part1_opts = RunPlanOptions {
            plan_path,
            provider: CliProviderChoice::Agy,
            worker_mode: CliExecutionMode::ReadOnly,
            env_passthrough: symbiote::CliEnvPassthrough::empty(),
            model: None,
            capacity: PlanCapacity::Explicit(Capacity::const_new::<2>()),
            filter: PlanFilterMode::Runnable,
            catalog: CatalogMode::None,
            state_dir: Some(state_dir.clone()),
            resume: ResumeMode::Fresh,
            execution_mode: ExecutionMode::Execute,
            max_ticks: MaxTicks::const_new::<13>(),
            poll_ms: PollIntervalMs::const_new::<1>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<5_000>(),
            task_timeout: None,
            liveness_timeout_secs: None,
            build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
            gate_config: None,
            format: OutputFormat::Json,
        };
        let mut part1_events = Vec::new();
        let part1_res = execute_plan_with_spawner(
            &part1_opts,
            ThreadedProcessSpawner::new(runner_part1),
            std::thread::sleep,
            |line| part1_events.push(line.to_owned()),
        );
        assert_eq!(
            part1_res,
            Err(AppError::TickBudgetExceeded {
                limit: MaxTicks::const_new::<13>(),
                resumability: symbiote::BudgetStopResumability::Resumable,
            })
        );
        assert_eq!(calls_part1.lock().ok().map(|c| c.len()), Some(2));
        assert!(part1_events.iter().all(|l| serde_json::from_str::<Value>(l).is_ok()));

        let st = inspect_session_status(&state_dir).ok()?;
        assert_eq!(st.disposition, StatusDisposition::Active);
        assert_eq!(st.context_status, ContextRecoveryStatus::Verified);
        assert_eq!(st.jobs.len(), 4);
        assert_eq!(st.jobs.iter().filter(|j| j.phase == JobPhase::Succeeded).count(), 3);
        assert_eq!(st.jobs.iter().filter(|j| j.phase == JobPhase::Created).count(), 1);
        assert_eq!(st.final_context, None);

        let mut merge_runner = FakeProcessRunner::new();
        merge_runner.push_stdout(
            json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 1, "context_delta": ["merge-c"] }
            })
            .to_string(),
        );
        let resume_opts = RunPlanOptions {
            resume: ResumeMode::Resume,
            max_ticks: MaxTicks::const_new::<32>(),
            ..part1_opts
        };
        let mut resume_events = Vec::new();
        let resumed = execute_plan_with_spawner(
            &resume_opts,
            ThreadedProcessSpawner::new(merge_runner),
            std::thread::sleep,
            |line| resume_events.push(line.to_owned()),
        )
        .ok()?;
        let PlanExecutionOutput::Executed(summary) = resumed else {
            return None;
        };
        assert_eq!(summary.resume, ResumeMode::Resume);
        assert_eq!(summary.task_count.into_inner(), 3);
        assert!(summary.final_context.items().iter().any(|item| item == "branch-a"));
        assert!(summary.final_context.items().iter().any(|item| item == "branch-b"));
        assert!(summary.final_context.items().iter().any(|item| item == "merge-c"));
        assert!(resume_events.iter().any(|l| l.contains("\"event\":\"session_recovered\"")));
        assert!(resume_events.iter().any(|l| l.contains("\"event\":\"completed\"")));

        assert_binary_status_completed(state_str);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct ScriptedCrashWorker {
    emit_started_on_dispatch: bool,
    reports: std::collections::VecDeque<symbiote_runtime::WorkerReport<String>>,
}

impl symbiote_runtime::WorkerPort<String> for ScriptedCrashWorker {
    fn producer_provenance(
        &self,
        _job: &symbiote_runtime::DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        symbiote_runtime::ProducerProvenance::Synthetic
    }

    fn dispatch(
        &mut self,
        job: symbiote_runtime::DispatchedJob<String>,
    ) -> Result<(), symbiote_runtime::WorkerError> {
        if self.emit_started_on_dispatch {
            self.reports.push_back(symbiote_runtime::WorkerReport::Started { job: job.job_id });
        }
        Ok(())
    }

    fn poll_report(&mut self) -> Option<symbiote_runtime::WorkerReport<String>> {
        self.reports.pop_front()
    }

    stateless_app_scenario_worker_port_boilerplate!();
}

fn simulate_mid_flight_crash(
    state_dir: &StateDirPath,
    capacity: Capacity,
    emit_started_on_dispatch: bool,
    ticks: usize,
) -> Option<()> {
    let persistence = symbiote_runtime::SessionPersistence::open(state_dir.as_str()).ok()?;
    let store = persistence.open_event_log().ok()?;
    let (context_log, contexts) = persistence.open_context_log::<String>().ok()?;
    let mut coord = symbiote_runtime::Coordinator::recover_with_context_sink(
        store,
        symbiote_atlas::InMemoryPatternCatalog::new(),
        ScriptedCrashWorker {
            emit_started_on_dispatch,
            reports: std::collections::VecDeque::new(),
        },
        symbiote_runtime::DeterministicEnv::new(),
        symbiote_scheduler::SchedulerPolicy::new(capacity, symbiote_scheduler::CausalFifoRanker),
        contexts,
        context_log,
    )
    .ok()?;
    for _ in 0..ticks {
        drop(coord.tick().ok()?);
    }
    drop(coord);
    Some(())
}

#[test]
fn run_plan_resume_auto_retries_interrupted_synthetic_plan_fork_to_completion() {
    let checked = (|| -> Option<()> {
        let tmp = ScenarioTempDir::new("resume-synthetic-fork").ok()?;
        let plan_file = tmp.0.join("diamond.yaml");
        fs::write(&plan_file, DIAMOND_SCENARIO_YAML).ok()?;
        let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;
        let state_dir = StateDirPath::from_str(tmp.0.join("state").to_str()?).ok()?;

        // Persist bindings and materialize PlanFork (tick 1: CreateJob), then simulate
        // a hard process crash right after SubmitJob before any completion report persists.
        let part1_opts = RunPlanOptions {
            plan_path,
            provider: CliProviderChoice::Agy,
            worker_mode: CliExecutionMode::ReadOnly,
            env_passthrough: symbiote::CliEnvPassthrough::empty(),
            model: None,
            capacity: PlanCapacity::Explicit(Capacity::const_new::<2>()),
            filter: PlanFilterMode::Runnable,
            catalog: CatalogMode::None,
            state_dir: Some(state_dir.clone()),
            resume: ResumeMode::Fresh,
            execution_mode: ExecutionMode::Execute,
            max_ticks: MaxTicks::const_new::<1>(),
            poll_ms: PollIntervalMs::const_new::<1>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<100>(),
            task_timeout: None,
            liveness_timeout_secs: None,
            build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
            gate_config: None,
            format: OutputFormat::Json,
        };
        let part1_res = execute_plan_with_spawner(
            &part1_opts,
            ThreadedProcessSpawner::new(FakeProcessRunner::new()),
            |_| {},
            |_| {},
        );
        assert_eq!(
            part1_res,
            Err(AppError::TickBudgetExceeded {
                limit: MaxTicks::const_new::<1>(),
                resumability: symbiote::BudgetStopResumability::Resumable,
            })
        );
        simulate_mid_flight_crash(&state_dir, Capacity::const_new::<2>(), false, 1)?;

        let mid = inspect_session_status(&state_dir).ok()?;
        assert_eq!(mid.jobs.len(), 1);
        assert_eq!(mid.jobs[0].phase, JobPhase::Submitted);

        // Resuming auto-marks PlanFork InDoubt, records typed-semantics RetrySafetyEvidence,
        // retries PlanFork, and drives the entire diamond plan to Completed!
        let calls = Arc::new(Mutex::new(Vec::new()));
        let runner = DiamondParallelScenarioRunner {
            barrier: Arc::new(Barrier::new(2)),
            calls: Arc::clone(&calls),
        };
        let resume_opts = RunPlanOptions {
            resume: ResumeMode::Resume,
            max_ticks: MaxTicks::const_new::<64>(),
            ..part1_opts
        };
        let mut resume_events = Vec::new();
        let (spawner, sleep) = worker_wait::tracked_threaded_spawner(runner);
        let resumed = execute_plan_with_spawner(&resume_opts, spawner, sleep, |line| {
            resume_events.push(line.to_owned());
        });
        assert!(
            matches!(resumed, Ok(PlanExecutionOutput::Executed(_))),
            "synthetic plan fork resume failed: {resumed:?}"
        );
        let Ok(PlanExecutionOutput::Executed(summary)) = resumed else {
            return None;
        };
        assert_eq!(summary.resume, ResumeMode::Resume);
        assert_eq!(summary.task_count.into_inner(), 3);
        assert_eq!(calls.lock().ok().map(|c| c.len()), Some(3));
        assert!(summary.final_context.items().iter().any(|item| item == "branch-a"));
        assert!(summary.final_context.items().iter().any(|item| item == "branch-b"));
        assert!(summary.final_context.items().iter().any(|item| item == "merge-c"));
        assert!(resume_events.iter().any(|l| l.contains("\"event\":\"job_in_doubt\"")));
        assert!(resume_events.iter().any(|l| l.contains("\"event\":\"retry_evidence_recorded\"")));
        assert!(resume_events.iter().any(|l| l.contains("\"event\":\"job_retried\"")));
        assert!(resume_events.iter().any(|l| l.contains("\"event\":\"completed\"")));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[derive(Clone)]
struct CountingScenarioRunner {
    calls: Arc<Mutex<usize>>,
    output: String,
}

impl ProcessRunner for CountingScenarioRunner {
    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        if let Ok(mut guard) = self.calls.lock() {
            *guard += 1;
        }
        Ok(ProcessOutput::new(ProcessExit::SUCCESS, self.output.clone(), String::new()))
    }
}

#[test]
fn run_plan_resume_halts_honestly_on_interrupted_external_task_without_reexecuting() {
    const SINGLE_TASK_YAML: &str = "\
tasks:
- id: T-EXTERNAL
  title: External side-effecting task
  description: Must never silently re-execute after crash
  status: pending
";

    // Test hard crash recovery at both Submitted and Running phases.
    for (label, emit_started, crash_ticks, expected_mid_phase) in [
        ("submitted", false, 1usize, JobPhase::Submitted),
        ("running", true, 2usize, JobPhase::Running),
    ] {
        let checked = (|| -> Option<()> {
            let tmp = ScenarioTempDir::new(&format!("resume-external-{label}")).ok()?;
            let plan_file = tmp.0.join("single.yaml");
            fs::write(&plan_file, SINGLE_TASK_YAML).ok()?;
            let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;
            let state_dir = StateDirPath::from_str(tmp.0.join("state").to_str()?).ok()?;

            let part1_opts = RunPlanOptions {
                plan_path,
                provider: CliProviderChoice::Agy,
                worker_mode: CliExecutionMode::ReadOnly,
                env_passthrough: symbiote::CliEnvPassthrough::empty(),
                model: None,
                capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
                filter: PlanFilterMode::Runnable,
                catalog: CatalogMode::None,
                state_dir: Some(state_dir.clone()),
                resume: ResumeMode::Fresh,
                execution_mode: ExecutionMode::Execute,
                max_ticks: MaxTicks::const_new::<1>(),
                poll_ms: PollIntervalMs::const_new::<1>(),
                max_blocked_polls: MaxBlockedPolls::const_new::<5_000>(),
                task_timeout: None,
                liveness_timeout_secs: None,
                build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
                gate_config: None,
                format: OutputFormat::Json,
            };
            let part1_res = execute_plan_with_spawner(
                &part1_opts,
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                std::thread::sleep,
                |_| {},
            );
            assert_eq!(
                part1_res,
                Err(AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<1>(),
                    resumability: symbiote::BudgetStopResumability::Resumable,
                })
            );
            simulate_mid_flight_crash(
                &state_dir,
                Capacity::const_new::<1>(),
                emit_started,
                crash_ticks,
            )?;

            let mid = inspect_session_status(&state_dir).ok()?;
            assert_eq!(mid.jobs.len(), 1);
            assert_eq!(mid.jobs[0].phase, expected_mid_phase);

            // Resuming must mark the external task InDoubt and exit cleanly with
            // AppError::JobsInDoubt without spawning any subprocess or sleeping!
            let resume_calls = Arc::new(Mutex::new(0usize));
            let resume_runner =
                CountingScenarioRunner { calls: Arc::clone(&resume_calls), output: String::new() };
            let resume_opts = RunPlanOptions {
                resume: ResumeMode::Resume,
                max_ticks: MaxTicks::const_new::<32>(),
                ..part1_opts
            };
            let mut sleep_calls = 0usize;
            let mut resume_events = Vec::new();
            let resumed = execute_plan_with_spawner(
                &resume_opts,
                ThreadedProcessSpawner::new(resume_runner),
                |_| sleep_calls += 1,
                |line| resume_events.push(line.to_owned()),
            );

            assert_eq!(resume_calls.lock().ok().map(|c| *c), Some(0));
            assert_eq!(sleep_calls, 0);
            assert!(
                matches!(
                    &resumed,
                    Err(AppError::JobsInDoubt(jobs))
                        if jobs.len() == 1
                            && jobs[0].job_id == JobId::const_new::<1>()
                            && jobs[0].task_id.as_ref().map(symbiote_plan::TaskId::as_str)
                                == Some("T-EXTERNAL")
                ),
                "expected honest JobsInDoubt for {label}, got {resumed:?}"
            );
            assert!(resume_events.iter().any(|l| l.contains("\"event\":\"job_in_doubt\"")));
            assert!(resume_events.iter().any(|l| l.contains("\"halt_kind\":\"in_doubt\"")));

            let after = inspect_session_status(&state_dir).ok()?;
            assert_eq!(after.jobs.len(), 1);
            assert_eq!(after.jobs[0].phase, JobPhase::InDoubt);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

#[derive(Clone)]
struct ChildScopeSpliceRunner {
    child_transition_id: u16,
    calls: Arc<Mutex<Vec<String>>>,
}

impl ProcessRunner for ChildScopeSpliceRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        let payload = format!("{}\n{}", spec.args.as_slice().join(" "), spec.stdin.as_str());
        let stdout = if payload.contains("`T-BRANCH-A`") {
            if let Ok(mut guard) = self.calls.lock() {
                guard.push("T-BRANCH-A".to_owned());
            }
            json!({
                "status": "SUCCESS",
                "structured_output": {
                    "outcome": 1,
                    "context_delta": ["branch-a"],
                    "expansion": {
                        "InlineWorkflow": {
                            "net": {
                                "places": [1, 2],
                                "transitions": [{
                                    "id": 1,
                                    "inputs": [{ "place": 1, "kind": "dependency" }],
                                    "outputs": [2],
                                    "body": {
                                        "Composite": {
                                            "net": {
                                                "places": [1, 2],
                                                "transitions": [{
                                                    "id": self.child_transition_id,
                                                    "inputs": [{ "place": 1, "kind": "dependency" }],
                                                    "outputs": [2],
                                                    "body": { "Atomic": 9001 }
                                                }]
                                            },
                                            "entry": 1,
                                            "exit": 2,
                                            "terminals": []
                                        }
                                    }
                                }]
                            },
                            "entry": 1,
                            "exit": 2,
                            "terminals": []
                        }
                    }
                }
            })
            .to_string()
        } else if payload.contains("`T-BRANCH-B`") {
            if let Ok(mut guard) = self.calls.lock() {
                guard.push("T-BRANCH-B".to_owned());
            }
            agy_success_stdout("branch-b")
        } else {
            if let Ok(mut guard) = self.calls.lock() {
                guard.push("child-9001".to_owned());
            }
            agy_success_stdout("child-done")
        };
        Ok(ProcessOutput::new(ProcessExit::SUCCESS, stdout, String::new()))
    }
}

fn child_scope_part1_options(plan_path: PlanPath, state_dir: StateDirPath) -> RunPlanOptions {
    RunPlanOptions {
        plan_path,
        provider: CliProviderChoice::Agy,
        worker_mode: CliExecutionMode::ReadOnly,
        env_passthrough: symbiote::CliEnvPassthrough::empty(),
        model: None,
        capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
        filter: PlanFilterMode::Runnable,
        catalog: CatalogMode::None,
        state_dir: Some(state_dir),
        resume: ResumeMode::Fresh,
        execution_mode: ExecutionMode::Execute,
        max_ticks: MaxTicks::const_new::<15>(),
        poll_ms: PollIntervalMs::const_new::<1>(),
        max_blocked_polls: MaxBlockedPolls::const_new::<5_000>(),
        task_timeout: None,
        liveness_timeout_secs: None,
        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
        gate_config: None,
        format: OutputFormat::Json,
    }
}

fn assert_child_scope_in_doubt_resume(label: &str, child_tr_raw: u16) -> Option<()> {
    let tmp = ScenarioTempDir::new(&format!("resume-child-scope-{label}")).ok()?;
    let plan_file = tmp.0.join("diamond.yaml");
    fs::write(&plan_file, DIAMOND_SCENARIO_YAML).ok()?;

    let child_tr = TransitionId::try_from_u16(child_tr_raw)?;
    let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;
    let state_dir = StateDirPath::from_str(tmp.0.join("state").to_str()?).ok()?;

    let part1_calls = Arc::new(Mutex::new(Vec::new()));
    let part1_runner =
        ChildScopeSpliceRunner { child_transition_id: child_tr_raw, calls: part1_calls };
    let part1_opts = child_scope_part1_options(plan_path, state_dir.clone());
    let mut part1_events = Vec::new();
    let part1_res = execute_plan_with_spawner(
        &part1_opts,
        ThreadedProcessSpawner::new(part1_runner),
        std::thread::sleep,
        |line| part1_events.push(line.to_owned()),
    );
    assert_eq!(
        part1_res,
        Err(AppError::TickBudgetExceeded {
            limit: MaxTicks::const_new::<15>(),
            resumability: symbiote::BudgetStopResumability::Resumable,
        })
    );
    simulate_mid_flight_crash(&state_dir, Capacity::const_new::<1>(), false, 1)?;

    let mid = inspect_session_status(&state_dir).ok()?;
    let child_job = mid.jobs.iter().find(|j| j.scope != ROOT_SCOPE_ID)?;
    assert_eq!(child_job.transition, child_tr);
    assert_eq!(child_job.capability, CapabilityId::const_new::<9001>());
    assert_eq!(child_job.phase, JobPhase::Submitted);

    let child_created: Value = part1_events
        .iter()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v["event"] == "job_created" && v["scope_id"] == child_job.scope.as_u64())?;
    assert_eq!(child_created["transition_id"], u64::from(child_tr_raw));
    assert_eq!(child_created["step_kind"], Value::Null);
    assert_eq!(child_created["task_id"], Value::Null);

    let resume_calls = Arc::new(Mutex::new(0usize));
    let resume_runner = CountingScenarioRunner {
        calls: Arc::clone(&resume_calls),
        output: agy_success_stdout("should-not-run"),
    };
    let resume_opts = RunPlanOptions {
        resume: ResumeMode::Resume,
        max_ticks: MaxTicks::const_new::<32>(),
        ..part1_opts
    };
    let mut sleep_calls = 0usize;
    let mut resume_events = Vec::new();
    let resumed = execute_plan_with_spawner(
        &resume_opts,
        ThreadedProcessSpawner::new(resume_runner),
        |_| sleep_calls += 1,
        |line| resume_events.push(line.to_owned()),
    );

    assert_eq!(resume_calls.lock().ok().map(|c| *c), Some(0));
    assert_eq!(sleep_calls, 0);
    assert!(!resume_events.iter().any(|l| l.contains("\"event\":\"retry_evidence_recorded\"")));
    assert!(!resume_events.iter().any(|l| l.contains("\"event\":\"job_retried\"")));
    assert!(
        matches!(
            &resumed,
            Err(AppError::JobsInDoubt(jobs))
                if jobs.len() == 1
                    && jobs[0].job_id == child_job.job_id
                    && jobs[0].scope_id == child_job.scope
                    && jobs[0].transition_id == child_tr
                    && jobs[0].task_id.is_none()
        ),
        "expected fail-closed AppError::JobsInDoubt for {label}, got {resumed:?}"
    );
    if let Err(err) = &resumed {
        let expected_fragment =
            format!("scope={}, transition={child_tr_raw}", child_job.scope.as_u64());
        assert!(err.to_string().contains(&expected_fragment));
    }

    let halted_event: Value = resume_events
        .iter()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v["event"] == "halted" && v["halt_kind"] == "in_doubt")?;
    assert_eq!(halted_event["in_doubt_jobs"][0]["scope_id"], child_job.scope.as_u64());
    assert_eq!(halted_event["in_doubt_jobs"][0]["transition_id"], u64::from(child_tr_raw));
    assert_eq!(halted_event["in_doubt_jobs"][0]["task_id"], Value::Null);
    Some(())
}

/// Bound to `spec/features/app.feature` (`@APP-14`).
#[test]
fn app_14_run_plan_resume_does_not_forge_retry_evidence_or_misattribute_child_scope_jobs() {
    for (label, child_tr_raw) in [("collides-plan-fork", 1u16), ("collides-root-task", 2u16)] {
        assert_eq!(assert_child_scope_in_doubt_resume(label, child_tr_raw), Some(()));
    }
}

fn agy_success_stdout(delta: &str) -> String {
    json!({
        "status": "SUCCESS",
        "structured_output": { "outcome": 1, "context_delta": [delta] }
    })
    .to_string()
}

fn make_workspace_write_plan_opts(plan_path: PlanPath, state_dir: StateDirPath) -> RunPlanOptions {
    RunPlanOptions {
        plan_path,
        provider: CliProviderChoice::Agy,
        worker_mode: CliExecutionMode::WorkspaceWrite,
        env_passthrough: symbiote::CliEnvPassthrough::empty(),
        model: None,
        capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
        filter: PlanFilterMode::Runnable,
        catalog: CatalogMode::None,
        state_dir: Some(state_dir),
        resume: ResumeMode::Fresh,
        execution_mode: ExecutionMode::Execute,
        max_ticks: MaxTicks::const_new::<4>(),
        poll_ms: PollIntervalMs::const_new::<1>(),
        max_blocked_polls: MaxBlockedPolls::const_new::<5_000>(),
        task_timeout: None,
        liveness_timeout_secs: None,
        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
        gate_config: None,
        format: OutputFormat::Json,
    }
}

/// Bound to `spec/features/app.feature` (`@APP-13`).
#[test]
fn app_13_worker_mode_opt_in_forwards_sandbox_flags_and_enforces_resume_parity() {
    const TWO_TASK_YAML: &str = "\
tasks:
- id: T-EDIT-1
  title: First edit task
  status: pending
- id: T-EDIT-2
  title: Second edit task
  status: pending
  depends_on:
  - T-EDIT-1
";
    assert_eq!(
        parse_cli_args([
            "run",
            "--provider",
            "openresponses",
            "--goal",
            "audit",
            "--worker-mode",
            "workspace-write",
        ]),
        Err(CliParseError::UnsupportedFlagForProvider {
            flag: "--worker-mode",
            provider: ProviderChoice::OpenResponses,
        })
    );

    let checked = (|| -> Option<()> {
        let tmp = ScenarioTempDir::new("worker-mode-scenario").ok()?;
        let plan_file = tmp.0.join("edits.yaml");
        fs::write(&plan_file, TWO_TASK_YAML).ok()?;
        let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;
        let state_dir = StateDirPath::from_str(tmp.0.join("state").to_str()?).ok()?;

        let mut part1_fake = FakeProcessRunner::new();
        part1_fake.push_stdout(agy_success_stdout("edit-1"));
        let part1_shared = symbiote_adapter_cli::SharedProcessRunner::new(part1_fake);
        let part1_opts = make_workspace_write_plan_opts(plan_path, state_dir);
        assert_eq!(
            execute_plan_with_spawner(
                &part1_opts,
                ThreadedProcessSpawner::new(part1_shared.clone()),
                std::thread::sleep,
                |_| {},
            ),
            Err(AppError::TickBudgetExceeded {
                limit: MaxTicks::const_new::<4>(),
                resumability: symbiote::BudgetStopResumability::Resumable,
            })
        );
        let recorded = part1_shared.inspect(|r| r.recorded().to_vec()).ok()?;
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            &recorded[0].args.as_slice()[..5],
            &["--sandbox", "--output-format", "json", "--mode", "auto"]
        );

        let mismatched = RunPlanOptions {
            resume: ResumeMode::Resume,
            worker_mode: CliExecutionMode::ReadOnly,
            env_passthrough: symbiote::CliEnvPassthrough::empty(),
            max_ticks: MaxTicks::const_new::<32>(),
            ..part1_opts.clone()
        };
        assert!(matches!(
            execute_plan_with_spawner(
                &mismatched,
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                |_| {},
                |_| {},
            ),
            Err(AppError::InvalidConfig { field: "worker_mode", .. })
        ));

        let mut part2_fake = FakeProcessRunner::new();
        part2_fake.push_stdout(agy_success_stdout("edit-2"));
        let matched = RunPlanOptions {
            resume: ResumeMode::Resume,
            max_ticks: MaxTicks::const_new::<32>(),
            ..part1_opts
        };
        let PlanExecutionOutput::Executed(summary) = execute_plan_with_spawner(
            &matched,
            ThreadedProcessSpawner::new(part2_fake),
            std::thread::sleep,
            |_| {},
        )
        .ok()?
        else {
            return None;
        };
        assert_eq!(summary.worker_mode, CliExecutionMode::WorkspaceWrite);
        assert!(summary.final_context.items().iter().any(|item| item == "edit-1"));
        assert!(summary.final_context.items().iter().any(|item| item == "edit-2"));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn scenario_temp_dir_preserves_preexisting_marker_on_collision_and_early_error() {
    let checked = (|| -> Option<()> {
        let sandbox = ScenarioTempDir::new("collision-sandbox").ok()?;
        let pid = std::process::id();
        let colliding = sandbox.0.join(format!("symbiote-app-scenario-audit-{pid}-0"));
        let marker = colliding.join("owner");
        fs::create_dir(&colliding).ok()?;
        fs::write(&marker, b"previous owner").ok()?;

        assert!(ScenarioTempDir::create_in(&sandbox.0, "audit", &AtomicU64::new(0), 1).is_err());
        assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

        let owned = ScenarioTempDir::create_in(&sandbox.0, "audit", &AtomicU64::new(0), 4).ok()?;
        let owned_path = owned.0.clone();
        assert_ne!(owned_path, colliding);
        let plan_file = owned_path.join("bad.yaml");
        fs::write(&plan_file, "not: [valid").ok()?;
        let cmd = parse_cli_args(["run-plan", plan_file.to_str()?, "--dry-run"]).ok()?;
        assert!(execute_command_with(&cmd, FakeProcessRunner::new(), |_| None).is_err());
        drop(owned);
        assert!(!owned_path.exists());
        assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn run_failed_plan_job_ndjson(opts: &RunPlanOptions, runner: FakeProcessRunner) -> Option<Value> {
    let mut lines = Vec::new();
    let clock = ManualClock::new();
    let res = execute_plan_with_spawner_and_clock(
        opts,
        ThreadedProcessSpawner::new(runner),
        &clock,
        |delay| {
            std::thread::yield_now();
            let _ = clock.advance(delay);
        },
        |line| lines.push(line.to_owned()),
    );
    assert_eq!(res, Err(AppError::SessionHalted(HaltKind::Idle)));
    lines
        .iter()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|val| val["event"] == "job_failed")
}

/// Bound to `spec/features/app.feature` (`@APP-15`).
#[test]
fn app_15_run_plan_progress_ndjson_surfaces_job_failed_diagnostics() {
    let checked = (|| -> Option<()> {
        let dir = ScenarioTempDir::new("app15-fail-diag").ok()?;
        let plan_file = dir.0.join("single.yaml");
        assert!(
            fs::write(
                &plan_file,
                "tasks:\n- id: T-FAIL\n  title: Failing task\n  status: pending\n"
            )
            .is_ok()
        );
        let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;
        let opts = RunPlanOptions {
            plan_path,
            provider: CliProviderChoice::Agy,
            worker_mode: CliExecutionMode::ReadOnly,
            env_passthrough: symbiote::CliEnvPassthrough::empty(),
            model: None,
            capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
            filter: PlanFilterMode::Runnable,
            catalog: CatalogMode::None,
            state_dir: None,
            resume: ResumeMode::Fresh,
            execution_mode: ExecutionMode::Execute,
            max_ticks: MaxTicks::const_new::<32>(),
            poll_ms: PollIntervalMs::const_new::<1>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<5_000>(),
            task_timeout: None,
            liveness_timeout_secs: None,
            build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
            gate_config: None,
            format: OutputFormat::Json,
        };

        // 1. Non-zero exit code surfaces failure_class=process_exit and exit_code=2 without echoing raw stderr.
        let mut exit_runner = FakeProcessRunner::new();
        exit_runner.push_output(ProcessOutput::new(
            ProcessExit::Exited(symbiote_adapter_cli::ExitCode::const_new::<2>()),
            String::new(),
            "unknown flag --bad\nTOKEN=stderr-secret".to_owned(),
        ));
        let exit_failed = run_failed_plan_job_ndjson(&opts, exit_runner)?;
        assert_eq!(exit_failed["reason"], "capability_error");
        assert_eq!(exit_failed["failure_class"], "process_exit");
        assert_eq!(exit_failed["exit_code"], 2);
        assert!(exit_failed["diagnostic"].as_str().is_some_and(|s| {
            s == "exit code 2"
                && !s.contains("unknown flag --bad")
                && !s.contains("TOKEN=stderr-secret")
        }));

        // 2. Prose response violating ProviderResponseDto surfaces structured parse error without leaking raw payload.
        let mut val_runner = FakeProcessRunner::new();
        val_runner.push_stdout(
            json!({
                "status": "SUCCESS",
                "response": "All tasks completed successfully without JSON. TOKEN=super-secret-value"
            })
            .to_string(),
        );
        let val_failed = run_failed_plan_job_ndjson(&opts, val_runner)?;
        assert_eq!(val_failed["reason"], "validation_rejected");
        assert_eq!(val_failed["failure_class"], "validation_rejected");
        assert_eq!(val_failed["exit_code"], Value::Null);
        assert!(val_failed["diagnostic"].as_str().is_some_and(|s| {
            s.contains("invalid provider response json")
                && s.contains("json syntax error at line 1 column 1")
                && !s.contains("TOKEN=super-secret-value")
                && !s.contains("All tasks completed successfully")
        }));

        // 3. Provider-reported error omits raw untrusted error message in stderr NDJSON.
        let mut provider_runner = FakeProcessRunner::new();
        provider_runner.push_stdout(
            json!({
                "status": "ERROR",
                "error": "upstream rejected Bearer sk-provider-secret"
            })
            .to_string(),
        );
        let provider_failed = run_failed_plan_job_ndjson(&opts, provider_runner)?;
        assert_eq!(provider_failed["reason"], "capability_error");
        assert_eq!(provider_failed["failure_class"], "provider_error");
        assert_eq!(provider_failed["exit_code"], Value::Null);
        assert!(provider_failed["diagnostic"].as_str().is_some_and(|s| {
            s == "local CLI provider reported an error"
                && !s.contains("sk-provider-secret")
                && !s.contains("upstream rejected")
        }));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/app.feature` (`@APP-15`).
#[test]
fn app_15_run_plan_progress_ndjson_surfaces_context_delta_byte_limit_diagnostic() {
    let checked = (|| -> Option<()> {
        let dir = ScenarioTempDir::new("app15-byte-limit-diag").ok()?;
        let plan_file = dir.0.join("single.yaml");
        assert!(
            fs::write(
                &plan_file,
                "tasks:\n- id: T-BIG\n  title: Oversized answer task\n  status: pending\n"
            )
            .is_ok()
        );
        let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;
        let opts = RunPlanOptions {
            plan_path,
            provider: CliProviderChoice::Agy,
            worker_mode: CliExecutionMode::ReadOnly,
            env_passthrough: symbiote::CliEnvPassthrough::empty(),
            model: None,
            capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
            filter: PlanFilterMode::Runnable,
            catalog: CatalogMode::None,
            state_dir: None,
            resume: ResumeMode::Fresh,
            execution_mode: ExecutionMode::Execute,
            max_ticks: MaxTicks::const_new::<32>(),
            poll_ms: PollIntervalMs::const_new::<1>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<5_000>(),
            task_timeout: None,
            liveness_timeout_secs: None,
            build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
            gate_config: None,
            format: OutputFormat::Json,
        };

        let byte_limit = symbiote_context::MAX_CONTEXT_TOTAL_BYTES;
        let secret = "SECRET_LARGE_ANSWER_CANARY_4242";
        let oversized_item = format!("{secret}{}", "x".repeat(byte_limit));
        let expected_bytes = oversized_item.len();
        let mut oversized_runner = FakeProcessRunner::new();
        oversized_runner.push_stdout(
            json!({
                "status": "SUCCESS",
                "structured_output": {
                    "outcome": 1,
                    "context_delta": [oversized_item]
                }
            })
            .to_string(),
        );
        let mut lines = Vec::new();
        let clock = ManualClock::new();
        let res = execute_plan_with_spawner_and_clock(
            &opts,
            ThreadedProcessSpawner::new(oversized_runner),
            &clock,
            |delay| {
                std::thread::yield_now();
                let _ = clock.advance(delay);
            },
            |line| lines.push(line.to_owned()),
        );
        assert_eq!(res, Err(AppError::SessionHalted(HaltKind::Idle)));
        assert_ne!(lines.len(), 0);

        let mut parsed_events = Vec::new();
        for line in &lines {
            assert!(!line.contains(secret), "captured NDJSON line leaked provider secret");
            if !line.trim().is_empty() {
                let parsed = serde_json::from_str::<Value>(line);
                assert!(parsed.is_ok(), "captured NDJSON line failed JSON parse: {line}");
                if let Ok(val) = parsed {
                    parsed_events.push(val);
                }
            }
        }
        let oversized_failed = parsed_events
            .iter()
            .find(|val| val.get("event").and_then(Value::as_str) == Some("job_failed"))?;
        let expected_diag =
            format!("context_delta size {expected_bytes} bytes exceeds maximum {byte_limit} bytes");
        assert_eq!(
            oversized_failed.get("reason").and_then(Value::as_str),
            Some("validation_rejected")
        );
        assert_eq!(
            oversized_failed.get("failure_class").and_then(Value::as_str),
            Some("validation_rejected")
        );
        assert_eq!(oversized_failed.get("exit_code"), Some(&Value::Null));
        assert_eq!(
            oversized_failed.get("diagnostic").and_then(Value::as_str),
            Some(expected_diag.as_str())
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct NeverCompletingHandle;

impl symbiote_adapter_cli::SpawnedProcess for NeverCompletingHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, symbiote_adapter_cli::ProcessError> {
        Ok(None)
    }

    fn kill(&mut self) -> Result<(), symbiote_adapter_cli::ProcessError> {
        Ok(())
    }
}

struct NeverCompletingSpawner;

impl symbiote_adapter_cli::ProcessSpawner for NeverCompletingSpawner {
    type Handle = NeverCompletingHandle;

    fn spawn(
        &mut self,
        _spec: &symbiote_adapter_cli::CommandSpec,
    ) -> Result<Self::Handle, symbiote_adapter_cli::ProcessError> {
        Ok(NeverCompletingHandle)
    }
}

/// Bound to `spec/features/app.feature` (`@APP-16`, BUG-014, BUG-015, BUG-027).
#[test]
fn app_16_reconcile_unstrands_in_doubt_session_and_resumes_to_completion() {
    use std::io::Write as _;

    let checked = (|| -> Option<()> {
        let tmp = ScenarioTempDir::new("app-16-reconcile").ok()?;
        let plan_file = tmp.0.join("plan.yaml");
        let state_path = tmp.0.join("state");
        fs::write(
            &plan_file,
            "tasks:\n- id: T-ONLY\n  title: Reconcile target\n  status: pending\n",
        )
        .ok()?;
        let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;
        let state_dir = StateDirPath::from_str(state_path.to_str()?).ok()?;

        // 1. Interrupt run-plan mid-flight with a hung spawner + tiny max_ticks = 2.
        //    Bounded drain cannot finish the hung job, so run-plan halts honestly with JobsInDoubt (rc=4), never rc=3.
        let mut opts = RunPlanOptions {
            plan_path,
            provider: CliProviderChoice::Agy,
            worker_mode: CliExecutionMode::ReadOnly,
            env_passthrough: symbiote::CliEnvPassthrough::empty(),
            model: None,
            capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
            filter: PlanFilterMode::Runnable,
            catalog: CatalogMode::None,
            state_dir: Some(state_dir.clone()),
            resume: ResumeMode::Fresh,
            execution_mode: ExecutionMode::Execute,
            max_ticks: MaxTicks::const_new::<2>(),
            poll_ms: PollIntervalMs::const_new::<1>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<5>(),
            task_timeout: None,
            liveness_timeout_secs: None,
            build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
            gate_config: None,
            format: OutputFormat::Json,
        };
        let first_err = execute_plan_with_spawner(&opts, NeverCompletingSpawner, |_| {}, |_| {});
        assert!(matches!(first_err, Err(AppError::JobsInDoubt(ref jobs)) if jobs.len() == 1));
        if let Err(ref err) = first_err {
            assert_eq!(err.exit_code(), symbiote::EXIT_CODE_IN_DOUBT);
        }

        // 2. Resuming before reconcile marks the orphaned job InDoubt and halts with JobsInDoubt (exit code 4).
        opts.resume = ResumeMode::Resume;
        opts.max_ticks = MaxTicks::const_new::<32>();
        let resumed_err = execute_plan_with_spawner(
            &opts,
            ThreadedProcessSpawner::new(FakeProcessRunner::new()),
            |_| {},
            |_| {},
        );
        assert!(matches!(resumed_err, Err(AppError::JobsInDoubt(_))));
        if let Err(ref err) = resumed_err {
            assert_eq!(err.exit_code(), symbiote::EXIT_CODE_IN_DOUBT);
        }

        // Live binary `symbiote run-plan --resume` also exits with code 4 on stranded InDoubt state.
        let bin = env!("CARGO_BIN_EXE_sym");
        let bin_resume = Command::new(bin)
            .args(["run-plan", plan_file.to_str()?, "--state-dir", state_dir.as_str(), "--resume"])
            .output()
            .ok()?;
        assert_eq!(bin_resume.status.code(), Some(4));

        // 3. `symbiote status` accurately reports `in_doubt` (BUG-015) and detects a torn trailing line (BUG-027).
        let mut ev_file =
            fs::OpenOptions::new().append(true).open(state_path.join("event_log.jsonl")).ok()?;
        ev_file.write_all(b"{\"kind\":\"accepted\",\"truncated_tail").ok()?;
        drop(ev_file);

        let before_reconcile = inspect_session_status(&state_dir).ok()?;
        assert_eq!(before_reconcile.disposition, StatusDisposition::InDoubt);
        assert_eq!(
            before_reconcile.event_log_tail_health,
            symbiote::EventLogTailHealth::TornTrailingLine
        );

        // 4. `symbiote reconcile --state-dir <DIR> --all --evidence "..." --json` via live binary
        //    auto-truncates the torn line, records RetrySafetyEvidence, and queues a replacement Job!
        let rec_args = [
            "reconcile",
            "--state-dir",
            state_dir.as_str(),
            "--all",
            "--evidence",
            "verified worker process terminated",
            "--json",
        ];
        let rec_out = Command::new(bin).args(rec_args).output().ok()?;
        assert_eq!(rec_out.status.code(), Some(0));
        let rec_json: Value = serde_json::from_slice(&rec_out.stdout).ok()?;
        assert_eq!(rec_json["remaining_in_doubt"], 0);
        assert_eq!(rec_json["disposition"], "active");
        assert_eq!(rec_json["reconciled_jobs"].as_array().map(Vec::len), Some(1));

        let after_reconcile = inspect_session_status(&state_dir).ok()?;
        assert_eq!(after_reconcile.disposition, StatusDisposition::Active);
        assert_eq!(after_reconcile.event_log_tail_health, symbiote::EventLogTailHealth::Clean);

        // 5. Resuming the reconciled state directory completes the Session to Completed!
        let mut ok_runner = FakeProcessRunner::new();
        ok_runner.push_stdout(agy_success_stdout("reconciled-complete"));
        let (spawner, sleep) = worker_wait::tracked_threaded_spawner(ok_runner);
        let completed = execute_plan_with_spawner(&opts, spawner, sleep, |_| {});
        assert!(
            matches!(completed, Ok(PlanExecutionOutput::Executed(_))),
            "reconciled resume failed: {completed:?}"
        );
        assert_eq!(
            inspect_session_status(&state_dir).ok()?.disposition,
            StatusDisposition::Completed
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn assert_durable_starter_catalog_resume(
    dir: &Path,
    base_opts: &RunPlanOptions,
    splice_proposal_stdout: String,
) -> Option<()> {
    let state_dir = StateDirPath::from_str(dir.join("state").to_str()?).ok()?;
    let part1_opts = RunPlanOptions {
        state_dir: Some(state_dir.clone()),
        max_ticks: MaxTicks::const_new::<6>(),
        ..base_opts.clone()
    };
    let mut part1_runner = FakeProcessRunner::new();
    part1_runner.push_stdout(splice_proposal_stdout);
    assert_eq!(
        execute_plan_with_spawner(
            &part1_opts,
            ThreadedProcessSpawner::new(part1_runner),
            std::thread::sleep,
            |_| {},
        ),
        Err(AppError::TickBudgetExceeded {
            limit: MaxTicks::const_new::<6>(),
            resumability: symbiote::BudgetStopResumability::Resumable,
        })
    );

    let mismatched_resume = RunPlanOptions {
        catalog: CatalogMode::None,
        resume: ResumeMode::Resume,
        max_ticks: MaxTicks::const_new::<64>(),
        ..part1_opts.clone()
    };
    assert!(matches!(
        execute_plan_with_spawner(
            &mismatched_resume,
            ThreadedProcessSpawner::new(FakeProcessRunner::new()),
            |_| {},
            |_| {},
        ),
        Err(AppError::InvalidConfig { field: "catalog", .. })
    ));

    let post_resume_splice_stdout = json!({
        "status": "SUCCESS",
        "structured_output": {
            "outcome": 1,
            "context_delta": ["post-resume-diagnosed"],
            "expansion": { "PatternRef": { "id": "remediation", "version": 1 } }
        }
    })
    .to_string();
    let matched_resume = RunPlanOptions {
        resume: ResumeMode::Resume,
        max_ticks: MaxTicks::const_new::<64>(),
        ..part1_opts
    };
    let mut part2_runner = FakeProcessRunner::new();
    part2_runner.push_stdout(post_resume_splice_stdout);
    part2_runner.push_stdout(agy_success_stdout("post-resume-remediated"));
    let part2_shared = symbiote_adapter_cli::SharedProcessRunner::new(part2_runner);
    let PlanExecutionOutput::Executed(resumed_summary) = execute_plan_with_spawner(
        &matched_resume,
        ThreadedProcessSpawner::new(part2_shared.clone()),
        std::thread::sleep,
        |_| {},
    )
    .ok()?
    else {
        return None;
    };
    assert_eq!(resumed_summary.splices_admitted.into_inner(), 2);
    assert!(resumed_summary.final_context.items().iter().any(|s| s == "diagnosed"));
    assert!(resumed_summary.final_context.items().iter().any(|s| s == "post-resume-diagnosed"));
    assert!(resumed_summary.final_context.items().iter().any(|s| s == "post-resume-remediated"));
    let resumed_spec = part2_shared.inspect(|r| r.recorded().first().cloned()).ok()??;
    let resumed_prompt =
        format!("{}\n{}", resumed_spec.args.as_slice().join(" "), resumed_spec.stdin.as_str());
    assert!(resumed_prompt.contains("remediation"));
    assert!(resumed_prompt.contains("fan-out-implement"));
    assert_eq!(inspect_session_status(&state_dir).ok()?.disposition, StatusDisposition::Completed);
    Some(())
}

/// Bound to `spec/features/app.feature` (`@APP-17`).
#[test]
fn app_17_run_plan_starter_catalog_executes_pattern_ref_splices_and_persists_catalog_mode() {
    let checked = (|| -> Option<()> {
        let dir = ScenarioTempDir::new("app17-starter-catalog").ok()?;
        let plan_file = dir.0.join("single.yaml");
        fs::write(
            &plan_file,
            "tasks:\n- id: T-FIX\n  title: Remediate failing check\n  status: pending\n",
        )
        .ok()?;
        let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;

        let splice_proposal_stdout = json!({
            "status": "SUCCESS",
            "structured_output": {
                "outcome": 1,
                "context_delta": ["diagnosed"],
                "expansion": { "PatternRef": { "id": "remediation", "version": 1 } }
            }
        })
        .to_string();

        // 1. Fresh in-memory run-plan --catalog starter advertises starter patterns, admits the
        //    PatternRef splice, and runs the spliced remediation child to Completed.
        let starter_opts = RunPlanOptions {
            plan_path,
            provider: CliProviderChoice::Agy,
            worker_mode: CliExecutionMode::ReadOnly,
            env_passthrough: symbiote::CliEnvPassthrough::empty(),
            model: None,
            capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
            filter: PlanFilterMode::Runnable,
            catalog: CatalogMode::Starter,
            state_dir: None,
            resume: ResumeMode::Fresh,
            execution_mode: ExecutionMode::Execute,
            max_ticks: MaxTicks::const_new::<64>(),
            poll_ms: PollIntervalMs::const_new::<1>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<5_000>(),
            task_timeout: None,
            liveness_timeout_secs: None,
            build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
            gate_config: None,
            format: OutputFormat::Json,
        };
        let mut mem_runner = FakeProcessRunner::new();
        mem_runner.push_stdout(splice_proposal_stdout.clone());
        mem_runner.push_stdout(agy_success_stdout("remediated"));
        let mem_shared = symbiote_adapter_cli::SharedProcessRunner::new(mem_runner);
        let PlanExecutionOutput::Executed(mem_summary) = execute_plan_with_spawner(
            &starter_opts,
            ThreadedProcessSpawner::new(mem_shared.clone()),
            std::thread::sleep,
            |_| {},
        )
        .ok()?
        else {
            return None;
        };
        assert_eq!(mem_summary.splices_admitted.into_inner(), 1);
        assert!(mem_summary.final_context.items().iter().any(|s| s == "diagnosed"));
        assert!(mem_summary.final_context.items().iter().any(|s| s == "remediated"));
        let first_spec = mem_shared.inspect(|r| r.recorded().first().cloned()).ok()??;
        let first_prompt =
            format!("{}\n{}", first_spec.args.as_slice().join(" "), first_spec.stdin.as_str());
        assert!(first_prompt.contains("remediation"));
        assert!(first_prompt.contains("fan-out-implement"));

        // 2. Programmatic CatalogMode::Starter + WorkspaceWrite fails closed.
        let bad_combo = RunPlanOptions {
            worker_mode: CliExecutionMode::WorkspaceWrite,
            env_passthrough: symbiote::CliEnvPassthrough::empty(),
            ..starter_opts.clone()
        };
        assert!(matches!(
            execute_plan_with_spawner(
                &bad_combo,
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                |_| {},
                |_| {},
            ),
            Err(AppError::InvalidConfig { field: "catalog", .. })
        ));

        // 3. Durable --state-dir run persists catalog=starter, rejects mismatched --catalog none
        //    on --resume, and completes when resumed with --catalog starter.
        assert_durable_starter_catalog_resume(&dir.0, &starter_opts, splice_proposal_stdout)?;
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/app.feature` (`@APP-18`).
#[test]
fn app_18_symbiote_binary_alias_matches_sym_cli_behavior() {
    let sym_bin = env!("CARGO_BIN_EXE_sym");
    let alias_bin = env!("CARGO_BIN_EXE_symbiote");

    for args in [vec!["--version"], vec!["--help"], vec!["schema"]] {
        let primary = Command::new(sym_bin).args(&args).output();
        let alias = Command::new(alias_bin).args(&args).output();
        assert!(primary.is_ok());
        assert!(alias.is_ok());
        if let (Ok(sym_out), Ok(alias_out)) = (primary, alias) {
            assert_eq!(sym_out.status.code(), Some(0));
            assert_eq!(alias_out.status.code(), Some(0));
            assert_eq!(alias_out.stdout, sym_out.stdout);
            if args == ["--version"] {
                let version_text = String::from_utf8_lossy(&alias_out.stdout);
                assert!(version_text.starts_with("sym "));
            }
            if args == ["schema"] {
                let parsed: Result<serde_json::Value, _> =
                    serde_json::from_slice(&alias_out.stdout);
                assert!(parsed.is_ok());
            }
        }
    }

    let unknown = Command::new(alias_bin).args(["schema", "--not-a-flag"]).output();
    assert!(unknown.is_ok());
    if let Ok(out) = unknown {
        assert_eq!(out.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("unknown flag `--not-a-flag`"));
    }

    let secret =
        Command::new(alias_bin).args(["schema", "--api-key=sk-alias-secret-marker"]).output();
    assert!(secret.is_ok());
    if let Ok(out) = secret {
        assert_eq!(out.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("secret flag `--api-key` is forbidden"));
        assert!(!stderr.contains("sk-alias-secret-marker"));
    }
}

#[derive(Clone)]
struct TaskCountingRunner {
    dispatched: Arc<Mutex<Vec<String>>>,
    barrier: Option<Arc<Barrier>>,
}

impl ProcessRunner for TaskCountingRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        let payload = format!("{}\n{}", spec.args.as_slice().join(" "), spec.stdin.as_str());
        let task_name = ["T-1", "T-2", "T-3", "T-4", "T-5"]
            .into_iter()
            .find(|id| payload.contains(&format!("`{id}`")))
            .unwrap_or("unknown");
        if let Ok(mut guard) = self.dispatched.lock() {
            guard.push(task_name.to_owned());
        }
        if let Some(ref barrier) = self.barrier
            && matches!(task_name, "T-1" | "T-2" | "T-3")
        {
            let _ = barrier.wait();
        }
        Ok(ProcessOutput::new(
            ProcessExit::SUCCESS,
            agy_success_stdout(&format!("done-{task_name}")),
            String::new(),
        ))
    }
}

struct CountingKillHandle {
    kills: Arc<std::sync::atomic::AtomicUsize>,
}

impl symbiote_adapter_cli::SpawnedProcess for CountingKillHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(None)
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        let _ = self.kills.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

struct CountingKillSpawner {
    kills: Arc<std::sync::atomic::AtomicUsize>,
}

impl symbiote_adapter_cli::ProcessSpawner for CountingKillSpawner {
    type Handle = CountingKillHandle;

    fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        Ok(CountingKillHandle { kills: Arc::clone(&self.kills) })
    }
}

fn assert_parallel_capacity_4_drains_and_resumes_exact_once() -> Option<()> {
    const PARALLEL_5_YAML: &str = "\
tasks:
- id: T-1
  title: Parallel worker one
  status: pending
- id: T-2
  title: Parallel worker two
  status: pending
- id: T-3
  title: Parallel worker three
  status: pending
- id: T-4
  title: Parallel worker four
  status: pending
- id: T-5
  title: Downstream join task
  status: pending
  depends_on:
  - T-1
  - T-2
  - T-3
  - T-4
";
    let tmp = ScenarioTempDir::new("app19-parallel-drain").ok()?;
    let plan_file = tmp.0.join("parallel.yaml");
    fs::write(&plan_file, PARALLEL_5_YAML).ok()?;
    let state_dir = StateDirPath::from_str(tmp.0.join("state").to_str()?).ok()?;

    // Ticks 1..4 finish PlanFork, 5..8 materialize T-1..T-4, 9..13 submit/start T-1..T-3 (3 in-flight, T-4 Created).
    let dispatched = Arc::new(Mutex::new(Vec::new()));
    let runner1 = TaskCountingRunner {
        dispatched: Arc::clone(&dispatched),
        barrier: Some(Arc::new(Barrier::new(3))),
    };
    let part1_opts = RunPlanOptions {
        plan_path: PlanPath::from_str(plan_file.to_str()?).ok()?,
        provider: CliProviderChoice::Agy,
        worker_mode: CliExecutionMode::ReadOnly,
        env_passthrough: symbiote::CliEnvPassthrough::empty(),
        model: None,
        capacity: PlanCapacity::Explicit(Capacity::const_new::<4>()),
        filter: PlanFilterMode::Runnable,
        catalog: CatalogMode::None,
        state_dir: Some(state_dir.clone()),
        resume: ResumeMode::Fresh,
        execution_mode: ExecutionMode::Execute,
        max_ticks: MaxTicks::const_new::<13>(),
        poll_ms: PollIntervalMs::const_new::<1>(),
        max_blocked_polls: MaxBlockedPolls::const_new::<5_000>(),
        task_timeout: None,
        liveness_timeout_secs: None,
        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
        gate_config: None,
        format: OutputFormat::Json,
    };
    let part1_res = execute_plan_with_spawner(
        &part1_opts,
        ThreadedProcessSpawner::new(runner1),
        std::thread::sleep,
        |_| {},
    );
    assert_eq!(
        part1_res,
        Err(AppError::TickBudgetExceeded {
            limit: MaxTicks::const_new::<13>(),
            resumability: symbiote::BudgetStopResumability::Resumable,
        })
    );
    assert_eq!(part1_res.err().map(|e| e.exit_code()), Some(symbiote::EXIT_CODE_RESUMABLE_STOP));

    // After drain, zero Submitted/Running/InDoubt jobs remain; T-1..T-3 Succeeded and T-4 is Created.
    let mid = inspect_session_status(&state_dir).ok()?;
    assert_eq!(mid.disposition, StatusDisposition::Active);
    assert_eq!(mid.admission_count.into_inner(), 0);
    assert!(
        mid.jobs.iter().all(|j| !matches!(
            j.phase,
            JobPhase::Submitted | JobPhase::Running | JobPhase::InDoubt
        ))
    );
    assert_eq!(mid.jobs.iter().filter(|j| j.phase == JobPhase::Created).count(), 1);
    assert_eq!(dispatched.lock().ok().map(|v| v.len()), Some(3));

    // Plain --resume completes with code 0 and EVERY task T-1..T-5 dispatched exactly once!
    let runner2 = TaskCountingRunner { dispatched: Arc::clone(&dispatched), barrier: None };
    let resume_opts = RunPlanOptions {
        resume: ResumeMode::Resume,
        max_ticks: MaxTicks::const_new::<64>(),
        ..part1_opts
    };
    let resumed = execute_plan_with_spawner(
        &resume_opts,
        ThreadedProcessSpawner::new(runner2),
        std::thread::sleep,
        |_| {},
    )
    .ok()?;
    let PlanExecutionOutput::Executed(summary) = resumed else {
        return None;
    };
    assert_eq!(summary.task_count.into_inner(), 5);
    let mut all_dispatched = dispatched.lock().ok()?.clone();
    all_dispatched.sort();
    assert_eq!(all_dispatched, vec!["T-1", "T-2", "T-3", "T-4", "T-5"]);
    assert_eq!(inspect_session_status(&state_dir).ok()?.disposition, StatusDisposition::Completed);
    Some(())
}

fn assert_single_task_completes_during_drain() -> Option<()> {
    let tmp = ScenarioTempDir::new("app19-single-drain-complete").ok()?;
    let plan_file = tmp.0.join("single.yaml");
    fs::write(&plan_file, "tasks:\n- id: T-1\n  title: Solo task\n  status: pending\n").ok()?;
    let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;
    let state_dir = StateDirPath::from_str(tmp.0.join("state").to_str()?).ok()?;

    let mut runner = FakeProcessRunner::new();
    runner.push_stdout(agy_success_stdout("solo-finished-in-drain"));
    let opts = RunPlanOptions {
        plan_path,
        provider: CliProviderChoice::Agy,
        worker_mode: CliExecutionMode::ReadOnly,
        env_passthrough: symbiote::CliEnvPassthrough::empty(),
        model: None,
        capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
        filter: PlanFilterMode::Runnable,
        catalog: CatalogMode::None,
        state_dir: Some(state_dir.clone()),
        resume: ResumeMode::Fresh,
        execution_mode: ExecutionMode::Execute,
        max_ticks: MaxTicks::const_new::<2>(),
        poll_ms: PollIntervalMs::const_new::<1>(),
        max_blocked_polls: MaxBlockedPolls::const_new::<5_000>(),
        task_timeout: None,
        liveness_timeout_secs: None,
        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
        gate_config: None,
        format: OutputFormat::Json,
    };
    let out = execute_plan_with_spawner(
        &opts,
        ThreadedProcessSpawner::new(runner),
        std::thread::sleep,
        |_| {},
    )
    .ok()?;
    let PlanExecutionOutput::Executed(summary) = out else {
        return None;
    };
    assert!(summary.final_context.items().iter().any(|item| item == "solo-finished-in-drain"));
    assert_eq!(inspect_session_status(&state_dir).ok()?.disposition, StatusDisposition::Completed);
    Some(())
}

fn assert_hung_worker_never_returns_resumable_rc3() -> Option<()> {
    let tmp = ScenarioTempDir::new("app19-hung-drain").ok()?;
    let plan_file = tmp.0.join("hung.yaml");
    fs::write(&plan_file, "tasks:\n- id: T-HUNG\n  title: Hung task\n  status: pending\n").ok()?;
    let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;

    // Case 1: max_ticks expires mid-flight and drain times out -> rc=4 (JobsInDoubt), never rc=3.
    let state_tick = StateDirPath::from_str(tmp.0.join("state-tick").to_str()?).ok()?;
    let kills_tick = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let tick_opts = RunPlanOptions {
        plan_path: plan_path.clone(),
        provider: CliProviderChoice::Agy,
        worker_mode: CliExecutionMode::ReadOnly,
        env_passthrough: symbiote::CliEnvPassthrough::empty(),
        model: None,
        capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
        filter: PlanFilterMode::Runnable,
        catalog: CatalogMode::None,
        state_dir: Some(state_tick.clone()),
        resume: ResumeMode::Fresh,
        execution_mode: ExecutionMode::Execute,
        max_ticks: MaxTicks::const_new::<2>(),
        poll_ms: PollIntervalMs::const_new::<1>(),
        max_blocked_polls: MaxBlockedPolls::const_new::<3>(),
        task_timeout: None,
        liveness_timeout_secs: None,
        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
        gate_config: None,
        format: OutputFormat::Json,
    };
    let tick_err = execute_plan_with_spawner(
        &tick_opts,
        CountingKillSpawner { kills: Arc::clone(&kills_tick) },
        |_| {},
        |_| {},
    );
    assert!(matches!(
        &tick_err,
        Err(AppError::JobsInDoubt(jobs))
            if jobs.len() == 1
                && jobs[0].task_id.as_ref().map(symbiote_plan::TaskId::as_str) == Some("T-HUNG")
    ));
    assert_eq!(tick_err.err().map(|e| e.exit_code()), Some(symbiote::EXIT_CODE_IN_DOUBT));
    assert!(kills_tick.load(Ordering::Relaxed) >= 1);
    assert_eq!(inspect_session_status(&state_tick).ok()?.disposition, StatusDisposition::InDoubt);

    // Case 2: blocked-poll budget expires on durable --state-dir -> rc=4 (JobsInDoubt), never rc=3.
    let state_poll = StateDirPath::from_str(tmp.0.join("state-poll").to_str()?).ok()?;
    let kills_poll = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let poll_opts = RunPlanOptions {
        state_dir: Some(state_poll.clone()),
        max_ticks: MaxTicks::const_new::<32>(),
        max_blocked_polls: MaxBlockedPolls::const_new::<3>(),
        ..tick_opts
    };
    let poll_err = execute_plan_with_spawner(
        &poll_opts,
        CountingKillSpawner { kills: Arc::clone(&kills_poll) },
        |_| {},
        |_| {},
    );
    assert!(matches!(
        &poll_err,
        Err(AppError::JobsInDoubt(jobs))
            if jobs.len() == 1
                && jobs[0].task_id.as_ref().map(symbiote_plan::TaskId::as_str) == Some("T-HUNG")
    ));
    assert_eq!(poll_err.err().map(|e| e.exit_code()), Some(symbiote::EXIT_CODE_IN_DOUBT));
    assert!(kills_poll.load(Ordering::Relaxed) >= 1);
    assert_eq!(inspect_session_status(&state_poll).ok()?.disposition, StatusDisposition::InDoubt);
    Some(())
}

/// Bound to `spec/features/app.feature` (`@APP-19`).
#[test]
fn app_19_mid_flight_budget_stops_drain_healthy_jobs_and_strand_hung_workers() {
    assert_eq!(assert_parallel_capacity_4_drains_and_resumes_exact_once(), Some(()));
    assert_eq!(assert_single_task_completes_during_drain(), Some(()));
    assert_eq!(assert_hung_worker_never_returns_resumable_rc3(), Some(()));
}

fn assert_app_20_mutated_capacity_dispositions(state_dir: &StateDirPath) -> Option<()> {
    let bindings_path = PathBuf::from(state_dir.as_str()).join("plan_bindings.json");
    let mut bindings_val =
        serde_json::from_str::<Value>(&fs::read_to_string(&bindings_path).ok()?).ok()?;
    assert_eq!(bindings_val["capacity"], 3);
    if let Some(obj) = bindings_val.as_object_mut() {
        drop(obj.insert("capacity".to_owned(), json!(2)));
    }
    fs::write(&bindings_path, serde_json::to_vec(&bindings_val).ok()?).ok()?;
    assert_eq!(inspect_session_status(state_dir).ok()?.disposition, StatusDisposition::InDoubt);

    if let Some(obj) = bindings_val.as_object_mut() {
        drop(obj.remove("capacity"));
    }
    fs::write(&bindings_path, serde_json::to_vec(&bindings_val).ok()?).ok()?;
    assert!(matches!(
        inspect_session_status(state_dir),
        Err(AppError::InvalidConfig { field: "capacity", .. })
    ));

    if let Some(obj) = bindings_val.as_object_mut() {
        drop(obj.remove("format_version"));
    }
    fs::write(&bindings_path, serde_json::to_vec(&bindings_val).ok()?).ok()?;
    assert_eq!(inspect_session_status(state_dir).ok()?.disposition, StatusDisposition::InDoubt);
    Some(())
}

/// Bound to `spec/features/app.feature` (`@APP-20`).
#[test]
fn app_20_status_uses_persisted_plan_capacity_for_active_vs_in_doubt_disposition() {
    const THREE_PARALLEL_YAML: &str = "\
tasks:
- id: T-1
  title: Parallel branch one
  status: pending
- id: T-2
  title: Parallel branch two
  status: pending
- id: T-3
  title: Parallel branch three
  status: pending
";
    let checked = (|| -> Option<()> {
        let tmp = ScenarioTempDir::new("app20-capacity-status").ok()?;
        let plan_file = tmp.0.join("three.yaml");
        fs::write(&plan_file, THREE_PARALLEL_YAML).ok()?;
        let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;
        let state_dir = StateDirPath::from_str(tmp.0.join("state").to_str()?).ok()?;

        // Start durable run-plan with --capacity 3 and stop right after PlanFork + 3 CreateJobs (7 ticks).
        let opts = RunPlanOptions {
            plan_path,
            provider: CliProviderChoice::Agy,
            worker_mode: CliExecutionMode::ReadOnly,
            env_passthrough: symbiote::CliEnvPassthrough::empty(),
            model: None,
            capacity: PlanCapacity::Explicit(Capacity::const_new::<3>()),
            filter: PlanFilterMode::Runnable,
            catalog: CatalogMode::None,
            state_dir: Some(state_dir.clone()),
            resume: ResumeMode::Fresh,
            execution_mode: ExecutionMode::Execute,
            max_ticks: MaxTicks::const_new::<7>(),
            poll_ms: PollIntervalMs::const_new::<1>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<100>(),
            task_timeout: None,
            liveness_timeout_secs: None,
            build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
            gate_config: None,
            format: OutputFormat::Json,
        };
        let (spawner, sleep) = worker_wait::tracked_threaded_spawner(FakeProcessRunner::new());
        assert_eq!(
            execute_plan_with_spawner(&opts, spawner, sleep, |_| {}),
            Err(AppError::TickBudgetExceeded {
                limit: MaxTicks::const_new::<7>(),
                resumability: symbiote::BudgetStopResumability::Resumable,
            })
        );

        // Simulate two jobs crashing to InDoubt while the third remains Created.
        simulate_mid_flight_crash(&state_dir, Capacity::const_new::<3>(), false, 2)?;
        let persistence = symbiote_runtime::SessionPersistence::open(state_dir.as_str()).ok()?;
        let (store, ctx_log, ctxs) = persistence.open_session_logs::<String>().ok()?;
        let mut coord = symbiote_runtime::Coordinator::recover_with_context_sink(
            store,
            symbiote_atlas::InMemoryPatternCatalog::new(),
            ScriptedCrashWorker {
                emit_started_on_dispatch: false,
                reports: std::collections::VecDeque::new(),
            },
            symbiote_runtime::DeterministicEnv::new(),
            symbiote_scheduler::SchedulerPolicy::new(
                Capacity::const_new::<3>(),
                symbiote_scheduler::CausalFifoRanker,
            ),
            ctxs,
            ctx_log,
        )
        .ok()?;
        drop(coord.mark_in_doubt(JobId::const_new::<2>()).ok()?);
        drop(coord.mark_in_doubt(JobId::const_new::<3>()).ok()?);
        drop(coord);

        // At persisted capacity 3, 2 InDoubt + 1 Created -> sym status reports Active!
        let active = inspect_session_status(&state_dir).ok()?;
        assert_eq!(active.disposition, StatusDisposition::Active);
        assert_eq!(active.jobs.iter().filter(|j| j.phase == JobPhase::InDoubt).count(), 2);
        assert_eq!(active.jobs.iter().filter(|j| j.phase == JobPhase::Created).count(), 1);

        assert_app_20_mutated_capacity_dispositions(&state_dir)?;
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/app.feature` (`@APP-21`).
#[test]
fn app_21_status_reports_corrupt_for_deleted_truncated_or_torn_referenced_contexts() {
    const TWO_STEP_YAML: &str = "\
tasks:
- id: T-1
  title: First step
  status: pending
- id: T-2
  title: Second step
  status: pending
  depends_on:
  - T-1
";
    let checked = (|| -> Option<()> {
        let tmp = ScenarioTempDir::new("app21-corrupt-contexts").ok()?;
        let plan_file = tmp.0.join("two.yaml");
        fs::write(&plan_file, TWO_STEP_YAML).ok()?;
        let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;
        let state_dir = StateDirPath::from_str(tmp.0.join("state").to_str()?).ok()?;

        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(agy_success_stdout("step-1-ctx"));
        let opts = RunPlanOptions {
            plan_path,
            provider: CliProviderChoice::Agy,
            worker_mode: CliExecutionMode::ReadOnly,
            env_passthrough: symbiote::CliEnvPassthrough::empty(),
            model: None,
            capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
            filter: PlanFilterMode::Runnable,
            catalog: CatalogMode::None,
            state_dir: Some(state_dir.clone()),
            resume: ResumeMode::Fresh,
            execution_mode: ExecutionMode::Execute,
            max_ticks: MaxTicks::const_new::<4>(),
            poll_ms: PollIntervalMs::const_new::<1>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<100>(),
            task_timeout: None,
            liveness_timeout_secs: None,
            build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
            gate_config: None,
            format: OutputFormat::Json,
        };
        let (spawner, sleep) = worker_wait::tracked_threaded_spawner(runner);
        assert_eq!(
            execute_plan_with_spawner(&opts, spawner, sleep, |_| {}),
            Err(AppError::TickBudgetExceeded {
                limit: MaxTicks::const_new::<4>(),
                resumability: symbiote::BudgetStopResumability::Resumable,
            })
        );

        let ctx_path = PathBuf::from(state_dir.as_str()).join("contexts.jsonl");
        let original = fs::read_to_string(&ctx_path).ok()?;
        let lines: Vec<&str> = original.lines().collect();
        assert!(lines.len() >= 2);
        let bin = env!("CARGO_BIN_EXE_sym");

        // 1. Truncated contexts.jsonl missing last referenced ContextId -> disposition: corrupt.
        fs::write(&ctx_path, format!("{}\n", lines[0])).ok()?;
        let trunc_out =
            Command::new(bin).args(["status", state_dir.as_str(), "--json"]).output().ok()?;
        assert_eq!(trunc_out.status.code(), Some(0));
        let trunc_json: Value = serde_json::from_slice(&trunc_out.stdout).ok()?;
        assert_eq!(trunc_json["disposition"], "corrupt");
        assert_eq!(trunc_json["context_status"], "unavailable");
        assert_eq!(trunc_json["context_log_tail_health"], "clean");

        // 2. Torn trailing line cutting off referenced ContextId -> corrupt + torn_trailing_line.
        fs::write(&ctx_path, format!("{}\n{}", lines[0], &lines[1][..lines[1].len() / 2])).ok()?;
        let torn = inspect_session_status(&state_dir).ok()?;
        assert_eq!(torn.disposition, StatusDisposition::Corrupt);
        assert_eq!(torn.context_status, ContextRecoveryStatus::Unavailable);
        assert_eq!(torn.context_log_tail_health, symbiote::ContextLogTailHealth::TornTrailingLine);

        // 3. Deleted contexts.jsonl -> disposition: corrupt + context_log_tail_health: missing.
        fs::remove_file(&ctx_path).ok()?;
        let del_out =
            Command::new(bin).args(["status", state_dir.as_str(), "--json"]).output().ok()?;
        assert_eq!(del_out.status.code(), Some(0));
        let del_json: Value = serde_json::from_slice(&del_out.stdout).ok()?;
        assert_eq!(del_json["disposition"], "corrupt");
        assert_eq!(del_json["context_status"], "unavailable");
        assert_eq!(del_json["context_log_tail_health"], "missing");

        // Confirm --resume refuses to run against the deleted contexts.jsonl (rc=1).
        let resume_out = Command::new(bin)
            .args(["run-plan", plan_file.to_str()?, "--state-dir", state_dir.as_str(), "--resume"])
            .output()
            .ok()?;
        assert_eq!(resume_out.status.code(), Some(1));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[cfg(feature = "sim")]
fn app_22_plan_options(
    plan_path: PlanPath,
    state_dir: Option<StateDirPath>,
    resume: ResumeMode,
    max_ticks: MaxTicks,
    max_blocked_polls: MaxBlockedPolls,
) -> RunPlanOptions {
    RunPlanOptions {
        plan_path,
        provider: CliProviderChoice::Agy,
        worker_mode: CliExecutionMode::ReadOnly,
        env_passthrough: symbiote::CliEnvPassthrough::empty(),
        model: None,
        capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
        filter: PlanFilterMode::Runnable,
        catalog: CatalogMode::None,
        state_dir,
        resume,
        execution_mode: ExecutionMode::Execute,
        max_ticks,
        poll_ms: PollIntervalMs::const_new::<1>(),
        max_blocked_polls,
        task_timeout: None,
        liveness_timeout_secs: None,
        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
        gate_config: None,
        format: OutputFormat::Json,
    }
}

#[cfg(feature = "sim")]
fn app_22_verify_virtual_timeout(plan_path: PlanPath, ok_a: Vec<u8>) {
    let sim_clock = Arc::new(SimClock::with_origin(
        MonotonicInstant::ZERO,
        EpochMillis::from_millis(1_700_000_000_000),
    ));
    let mut ctrl = SimProcessControlPort::new();
    ctrl.push_child(SimChildScript::completed(ProcessExit::SUCCESS, ok_a, Vec::new()));
    ctrl.push_child(SimChildScript::running());
    let runner = StdProcessRunner::with_clock_control_and_timeout(
        Arc::clone(&sim_clock),
        ctrl,
        CliTimeoutSecs::const_new::<2>(),
    );
    let opts = app_22_plan_options(
        plan_path,
        None,
        ResumeMode::Fresh,
        MaxTicks::const_new::<64>(),
        MaxBlockedPolls::const_new::<32>(),
    );
    let sleep_clk = Arc::clone(&sim_clock);
    let mut lines = Vec::new();
    let res = execute_plan_with_spawner_and_clock(
        &opts,
        runner,
        Arc::clone(&sim_clock),
        move |dur| {
            let _ = sleep_clk.advance(dur);
            let _ = sleep_clk.advance(std::time::Duration::from_millis(500));
        },
        |line| lines.push(line.to_owned()),
    );
    assert!(matches!(res, Err(AppError::SessionHalted(HaltKind::Idle))));
    assert!(sim_clock.now().as_millis() >= 2_000);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("\"event\":\"job_failed\"")
                && l.contains("\"reason\":\"timed_out\""))
    );
}

#[cfg(feature = "sim")]
fn app_22_assert_tb_durable_deadline(
    state_dir_path: &Path,
    first_job: JobId,
    hanging_job: JobId,
    first_deadline: EpochMillis,
    hanging_deadline: EpochMillis,
    expect_in_doubt: bool,
) -> Option<()> {
    use symbiote_kernel::Fact;
    use symbiote_runtime::FileEventLogStore;

    let snapshot = FileEventLogStore::load_snapshot_readonly(state_dir_path).ok()?;
    let mut first_deadlines = Vec::new();
    let mut hanging_deadlines = Vec::new();
    let mut hanging_in_doubt = false;
    for ev in &snapshot.accepted {
        match ev.payload() {
            Fact::JobSubmitted { job, deadline_epoch_ms, .. } if *job == first_job => {
                first_deadlines.push(*deadline_epoch_ms);
            }
            Fact::JobSubmitted { job, deadline_epoch_ms, .. } if *job == hanging_job => {
                hanging_deadlines.push(*deadline_epoch_ms);
            }
            Fact::JobInDoubt { job, .. } if *job == hanging_job => {
                hanging_in_doubt = true;
            }
            _ => {}
        }
    }
    assert_eq!(first_deadlines, vec![Some(first_deadline)]);
    assert_eq!(hanging_deadlines, vec![Some(hanging_deadline)]);
    assert_eq!(hanging_in_doubt, expect_in_doubt);
    Some(())
}

#[cfg(feature = "sim")]
fn app_22_verify_durable_deadline_recovery(
    state_dir_path: &Path,
    plan_path: PlanPath,
    ok_a: Vec<u8>,
) -> Option<()> {
    let state_dir = StateDirPath::try_new(state_dir_path.to_str()?.to_owned()).ok()?;
    let t0 = EpochMillis::from_millis(1_700_000_000_000);
    let clock_fresh = Arc::new(ManualClock::at_epoch(MonotonicInstant::ZERO, t0));
    let mut ctrl_fresh = SimProcessControlPort::new();
    ctrl_fresh.push_child(SimChildScript::completed(ProcessExit::SUCCESS, ok_a, Vec::new()));
    ctrl_fresh.push_child(SimChildScript::running());
    let runner_fresh = StdProcessRunner::with_clock_control_and_timeout(
        Arc::clone(&clock_fresh),
        ctrl_fresh,
        CliTimeoutSecs::const_new::<10>(),
    );
    let fresh_opts = app_22_plan_options(
        plan_path.clone(),
        Some(state_dir.clone()),
        ResumeMode::Fresh,
        MaxTicks::const_new::<8>(),
        MaxBlockedPolls::const_new::<2>(),
    );
    let progress_clk = Arc::clone(&clock_fresh);
    let mut advanced_after_first = false;
    let fresh_res = execute_plan_with_spawner_and_clock(
        &fresh_opts,
        runner_fresh,
        Arc::clone(&clock_fresh),
        |_| {},
        |line| {
            if !advanced_after_first && line.contains("\"event\":\"job_succeeded\"") {
                let _ = progress_clk.advance_millis(1_500);
                advanced_after_first = true;
            }
        },
    );
    assert!(matches!(fresh_res, Err(AppError::JobsInDoubt(_))));
    assert!(advanced_after_first);

    let first_deadline = EpochMillis::from_millis(t0.as_millis() + 10_000);
    let hanging_deadline = EpochMillis::from_millis(t0.as_millis() + 11_500);
    let status_before = inspect_session_status(&state_dir).ok()?;
    assert_eq!(status_before.disposition, StatusDisposition::InDoubt);
    assert_eq!(status_before.jobs.as_slice().len(), 2);
    let first_summary = &status_before.jobs.as_slice()[0];
    let hanging_summary = &status_before.jobs.as_slice()[1];
    assert_eq!(first_summary.phase, JobPhase::Succeeded);
    assert_eq!(hanging_summary.phase, JobPhase::Running);
    assert_ne!(first_summary.job_id, hanging_summary.job_id);

    app_22_assert_tb_durable_deadline(
        state_dir_path,
        first_summary.job_id,
        hanging_summary.job_id,
        first_deadline,
        hanging_deadline,
        false,
    )?;

    let clock_resume = Arc::new(ManualClock::at_epoch(
        MonotonicInstant::ZERO,
        EpochMillis::from_millis(t0.as_millis() + 15_000),
    ));
    let ctrl_resume = SimProcessControlPort::new();
    let runner_resume = StdProcessRunner::with_clock_control_and_timeout(
        Arc::clone(&clock_resume),
        ctrl_resume.clone(),
        CliTimeoutSecs::const_new::<10>(),
    );
    let resume_opts = app_22_plan_options(
        plan_path,
        Some(state_dir.clone()),
        ResumeMode::Resume,
        MaxTicks::const_new::<32>(),
        MaxBlockedPolls::const_new::<8>(),
    );
    let resume_res = execute_plan_with_spawner_and_clock(
        &resume_opts,
        runner_resume,
        Arc::clone(&clock_resume),
        |_| {},
        |_| {},
    );
    assert!(matches!(resume_res, Err(AppError::JobsInDoubt(_))));
    assert_eq!(ctrl_resume.spawn_count(), 0);
    app_22_assert_tb_durable_deadline(
        state_dir_path,
        first_summary.job_id,
        hanging_summary.job_id,
        first_deadline,
        hanging_deadline,
        true,
    )?;
    let status = inspect_session_status(&state_dir).ok()?;
    assert_eq!(status.disposition, StatusDisposition::InDoubt);
    assert_eq!(status.jobs.as_slice().len(), 2);
    assert_eq!(status.jobs.as_slice()[0].phase, JobPhase::Succeeded);
    assert_eq!(status.jobs.as_slice()[1].job_id, hanging_summary.job_id);
    assert_eq!(status.jobs.as_slice()[1].phase, JobPhase::InDoubt);
    Some(())
}

/// Bound to `spec/features/app.feature` (`@APP-22`).
#[cfg(feature = "sim")]
#[test]
fn app_22_plan_runner_injects_virtual_clock_for_timeouts_and_durable_deadline_recovery() {
    let checked = (|| -> Option<()> {
        let dir = ScenarioTempDir::new("app22").ok()?;
        let plan_file = dir.0.join("plan.yaml");
        fs::write(
            &plan_file,
            "tasks:\n  - id: T-A\n    title: First step\n    status: pending\n    depends_on: []\n  - id: T-B\n    title: Hanging step\n    status: pending\n    depends_on: [T-A]\n",
        )
        .ok()?;
        let plan_path = PlanPath::try_new(plan_file.to_str()?.to_owned()).ok()?;
        let ok_a = json!({
            "status": "SUCCESS",
            "structured_output": { "outcome": 1, "context_delta": ["step-a"] }
        })
        .to_string()
        .into_bytes();

        // 1. Per-job timeout expiry driven purely by SimClock (zero real sleeps).
        app_22_verify_virtual_timeout(plan_path.clone(), ok_a.clone());

        // 2. Durable deadline crash recovery for T-B with distinct virtual submission time.
        app_22_verify_durable_deadline_recovery(&dir.0.join("state"), plan_path, ok_a)
    })();
    assert_eq!(checked, Some(()));
}

#[cfg(feature = "sim")]
#[test]
fn run_command_forwards_scoped_child_env_policies_through_dyn_process_runner_to_std_process_runner()
{
    let clock = Arc::new(ManualClock::new());

    // 1. `sym run --provider agy` forwards ChildEnvPolicy::network_proxy_and_ca() through DynProcessRunner.
    let mut agy_ctrl = SimProcessControlPort::new();
    for note in ["agy-plan", "agy-verify"] {
        let payload = json!({
            "status": "SUCCESS",
            "structured_output": { "outcome": 1, "context_delta": [note] }
        })
        .to_string()
        .into_bytes();
        agy_ctrl.push_child(SimChildScript::completed(ProcessExit::SUCCESS, payload, Vec::new()));
    }
    let agy_shared = SharedProcessRunner::new(StdProcessRunner::with_clock_control_and_timeout(
        Arc::clone(&clock),
        agy_ctrl,
        CliTimeoutSecs::const_new::<30>(),
    ));
    let agy_cmd = parse_cli_args(["run", "--provider", "agy", "--goal", "check-env", "--json"]);
    assert!(agy_cmd.is_ok());
    if let Ok(cmd) = agy_cmd {
        assert!(execute_command_with(&cmd, agy_shared.clone(), |_| None).is_ok());
        let recorded = agy_shared
            .inspect(|r| r.control().recorded_env_policies().to_vec())
            .unwrap_or_default();
        assert_eq!(recorded, vec![ChildEnvPolicy::network_proxy_and_ca(); 2]);
    }

    // 2. `sym run --provider codex` forwards ChildEnvPolicy::codex_operational() through DynProcessRunner.
    let mut codex_ctrl = SimProcessControlPort::new();
    for note in ["codex-plan", "codex-verify"] {
        let payload = json!({
            "type": "item.completed",
            "item": {
                "type": "agent_message",
                "text": json!({ "outcome": 1, "context_delta": [note] }).to_string()
            }
        })
        .to_string()
        .into_bytes();
        codex_ctrl.push_child(SimChildScript::completed(ProcessExit::SUCCESS, payload, Vec::new()));
    }
    let codex_shared = SharedProcessRunner::new(StdProcessRunner::with_clock_control_and_timeout(
        Arc::clone(&clock),
        codex_ctrl,
        CliTimeoutSecs::const_new::<30>(),
    ));
    let codex_cmd = parse_cli_args(["run", "--provider", "codex", "--goal", "check-env", "--json"]);
    assert!(codex_cmd.is_ok());
    if let Ok(cmd) = codex_cmd {
        assert!(execute_command_with(&cmd, codex_shared.clone(), |_| None).is_ok());
        let recorded = codex_shared
            .inspect(|r| r.control().recorded_env_policies().to_vec())
            .unwrap_or_default();
        assert_eq!(recorded, vec![ChildEnvPolicy::codex_operational(); 2]);
    }

    // 3. `sym run --provider openresponses` forwards ChildEnvPolicy::network_proxy_and_ca() through DynProcessRunner.
    let mut llm_ctrl = SimProcessControlPort::new();
    for note in ["llm-plan", "llm-verify"] {
        let body = json!({
            "id": "resp-env-1",
            "status": "completed",
            "output": [{
                "type": "message",
                "content": [{
                    "type": "output_text",
                    "text": json!({ "outcome": 1, "context_delta": [note] }).to_string()
                }]
            }]
        });
        llm_ctrl.push_child(SimChildScript::completed(
            ProcessExit::SUCCESS,
            format!("{body}\n200").into_bytes(),
            Vec::new(),
        ));
    }
    let llm_shared = SharedProcessRunner::new(StdProcessRunner::with_clock_control_and_timeout(
        clock,
        llm_ctrl,
        CliTimeoutSecs::const_new::<30>(),
    ));
    let llm_cmd =
        parse_cli_args(["run", "--provider", "openresponses", "--goal", "check-env", "--json"]);
    assert!(llm_cmd.is_ok());
    if let Ok(cmd) = llm_cmd {
        let res = execute_command_with(&cmd, llm_shared.clone(), |key| match key {
            "OPENRESPONSES_BASE_URL" => Some("https://api.example.com/v1".to_owned()),
            "OPENRESPONSES_MODEL" => Some("gpt-5.4".to_owned()),
            "OPENRESPONSES_API_KEY" => Some("sk-secret-env".to_owned()),
            _ => None,
        });
        assert!(res.is_ok());
        let recorded = llm_shared
            .inspect(|r| r.control().recorded_env_policies().to_vec())
            .unwrap_or_default();
        assert_eq!(recorded, vec![ChildEnvPolicy::network_proxy_and_ca(); 2]);
    }
}

#[cfg(feature = "sim")]
#[test]
fn run_plan_forwards_scoped_child_env_policies_through_sync_and_pinned_spawners() {
    let checked = (|| -> Option<()> {
        let dir = ScenarioTempDir::new("env-plan").ok()?;
        let plan_file = dir.0.join("plan.yaml");
        fs::write(
            &plan_file,
            "tasks:\n  - id: T-1\n    title: Check env policy\n    status: pending\n    depends_on: []\n",
        )
        .ok()?;
        let plan_str = plan_file.to_str()?;
        let plan_path = PlanPath::try_new(plan_str.to_owned()).ok()?;
        let clock = Arc::new(ManualClock::new());

        let agy_payload = json!({
            "status": "SUCCESS",
            "structured_output": { "outcome": 1, "context_delta": ["plan-agy"] }
        })
        .to_string()
        .into_bytes();
        let codex_payload = json!({
            "type": "item.completed",
            "item": {
                "type": "agent_message",
                "text": json!({ "outcome": 1, "context_delta": ["plan-codex"] }).to_string()
            }
        })
        .to_string()
        .into_bytes();

        // 1. `sym run-plan` via `execute_command_with` (`PinnedWorktreeSpawner` -> `SyncRunnerSpawner` -> `StdProcessRunner`).
        for (provider, payload, expected_policy) in [
            ("agy", agy_payload.clone(), ChildEnvPolicy::network_proxy_and_ca()),
            ("codex", codex_payload.clone(), ChildEnvPolicy::codex_operational()),
        ] {
            let mut ctrl = SimProcessControlPort::new();
            ctrl.push_child(SimChildScript::completed(ProcessExit::SUCCESS, payload, Vec::new()));
            let shared =
                SharedProcessRunner::new(StdProcessRunner::with_clock_control_and_timeout(
                    Arc::clone(&clock),
                    ctrl,
                    CliTimeoutSecs::const_new::<30>(),
                ));
            let cmd =
                parse_cli_args(["run-plan", plan_str, "--provider", provider, "--json"]).ok()?;
            assert!(execute_command_with(&cmd, shared.clone(), |_| None).is_ok());
            let recorded = shared
                .inspect(|r| r.control().recorded_env_policies().to_vec())
                .unwrap_or_default();
            assert_eq!(recorded, vec![expected_policy]);
        }

        // 2. `sym run-plan` via `execute_plan_with_spawner` (`PinnedWorktreeSpawner` -> `ThreadedProcessSpawner` -> `StdProcessRunner`).
        for (provider, payload, expected_policy) in [
            (CliProviderChoice::Agy, agy_payload, ChildEnvPolicy::network_proxy_and_ca()),
            (CliProviderChoice::Codex, codex_payload, ChildEnvPolicy::codex_operational()),
        ] {
            let mut ctrl = SimProcessControlPort::new();
            ctrl.push_child(SimChildScript::completed(ProcessExit::SUCCESS, payload, Vec::new()));
            let shared =
                SharedProcessRunner::new(StdProcessRunner::with_clock_control_and_timeout(
                    Arc::clone(&clock),
                    ctrl,
                    CliTimeoutSecs::const_new::<30>(),
                ));
            let opts = RunPlanOptions {
                plan_path: plan_path.clone(),
                provider,
                worker_mode: CliExecutionMode::ReadOnly,
                env_passthrough: symbiote::CliEnvPassthrough::empty(),
                model: None,
                capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
                filter: PlanFilterMode::Runnable,
                catalog: CatalogMode::None,
                state_dir: None,
                resume: ResumeMode::Fresh,
                execution_mode: ExecutionMode::Execute,
                max_ticks: MaxTicks::const_new::<16>(),
                poll_ms: PollIntervalMs::const_new::<1>(),
                max_blocked_polls: MaxBlockedPolls::const_new::<200>(),
                task_timeout: None,
                liveness_timeout_secs: None,
                build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
                gate_config: None,
                format: OutputFormat::Json,
            };
            let (spawner, sleep) = worker_wait::tracked_threaded_spawner(shared.clone());
            let out = execute_plan_with_spawner(&opts, spawner, sleep, |_| {});
            assert!(
                matches!(out, Ok(PlanExecutionOutput::Executed(_))),
                "app_22 env passthrough run failed: {out:?}"
            );
            let recorded = shared
                .inspect(|r| r.control().recorded_env_policies().to_vec())
                .unwrap_or_default();
            assert_eq!(recorded, vec![expected_policy]);
        }

        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[cfg(feature = "sim")]
fn verify_plan_bindings_rejects_future_and_invalid_versions(
    resume_opts: &RunPlanOptions,
    state_dir: &StateDirPath,
    reconcile_opts: &symbiote::ReconcileOptions,
    clock: &Arc<ManualClock>,
) -> Option<()> {
    let bindings_path = PathBuf::from(state_dir.as_str()).join("plan_bindings.json");
    for (raw, expected) in [
        (include_bytes!("../fixtures/plan_bindings_v4_unsupported.json").as_slice(), 4u64),
        (include_bytes!("../fixtures/plan_bindings_v99_unsupported.json").as_slice(), 99u64),
    ] {
        fs::write(&bindings_path, raw).ok()?;
        assert!(matches!(
            execute_plan_with_spawner_and_clock(
                resume_opts,
                ThreadedProcessSpawner::new(StdProcessRunner::with_clock_control_and_timeout(
                    Arc::clone(clock),
                    SimProcessControlPort::new(),
                    CliTimeoutSecs::const_new::<30>(),
                )),
                Arc::clone(clock),
                |_| {},
                |_| {},
            ),
            Err(AppError::UnsupportedFormatVersion(err))
                if err.artifact() == symbiote_runtime::PersistedArtifactKind::PlanBindings
                    && err.found() == expected
        ));
        assert!(matches!(
            inspect_session_status(state_dir),
            Err(AppError::UnsupportedFormatVersion(err))
                if err.artifact() == symbiote_runtime::PersistedArtifactKind::PlanBindings
                    && err.found() == expected
        ));
        assert!(matches!(
            symbiote::reconcile_session_jobs(reconcile_opts),
            Err(AppError::UnsupportedFormatVersion(err))
                if err.artifact() == symbiote_runtime::PersistedArtifactKind::PlanBindings
                    && err.found() == expected
        ));
    }

    for malformed in [
        br#"{"format_version":-1,"filter":"runnable","bindings":[]}"#.as_slice(),
        br#"{"format_version":"2","filter":"runnable","bindings":[]}"#.as_slice(),
        br#"{"format_version":null,"filter":"runnable","bindings":[]}"#.as_slice(),
    ] {
        fs::write(&bindings_path, malformed).ok()?;
        assert!(matches!(
            execute_plan_with_spawner_and_clock(
                resume_opts,
                ThreadedProcessSpawner::new(StdProcessRunner::with_clock_control_and_timeout(
                    Arc::clone(clock),
                    SimProcessControlPort::new(),
                    CliTimeoutSecs::const_new::<30>(),
                )),
                Arc::clone(clock),
                |_| {},
                |_| {},
            ),
            Err(AppError::InvalidConfig { field: "format_version", .. })
        ));
        assert!(matches!(
            inspect_session_status(state_dir),
            Err(AppError::InvalidConfig { field: "format_version", .. })
        ));
        assert!(matches!(
            symbiote::reconcile_session_jobs(reconcile_opts),
            Err(AppError::InvalidConfig { field: "format_version", .. })
        ));
    }

    // Also verify sym status fails closed on unsupported future contexts.jsonl version.
    let state_path = PathBuf::from(state_dir.as_str());
    let ctx_log_path = state_path.join("contexts.jsonl");
    let saved_ctx_log = fs::read(&ctx_log_path).ok()?;
    fs::write(
        &ctx_log_path,
        b"{\"kind\":\"entry\",\"format_version\":4,\"id\":1,\"context\":[\"future\"]}\n",
    )
    .ok()?;
    assert!(matches!(
        inspect_session_status(state_dir),
        Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
            symbiote_runtime::StoreError::UnsupportedFormatVersion(err)
        ))) if err.artifact() == symbiote_runtime::PersistedArtifactKind::ContextLog
            && err.found() == 4
    ));
    fs::write(&ctx_log_path, &saved_ctx_log).ok()?;
    Some(())
}

#[cfg(feature = "sim")]
fn verify_plan_bindings_golden_fixtures_resume_and_status(
    resume_opts: &RunPlanOptions,
    state_dir: &StateDirPath,
    reconcile_opts: &symbiote::ReconcileOptions,
    task_dir_str: &str,
    clock: Arc<ManualClock>,
) -> Option<()> {
    let bindings_path = PathBuf::from(state_dir.as_str()).join("plan_bindings.json");
    let mut legacy_v0: Value =
        serde_json::from_slice(include_bytes!("../fixtures/plan_bindings_v0.json")).ok()?;
    legacy_v0["bindings"][0]["working_dir"] = json!(task_dir_str);
    fs::write(&bindings_path, serde_json::to_vec(&legacy_v0).ok()?).ok()?;
    assert_eq!(inspect_session_status(state_dir).ok()?.disposition, StatusDisposition::InDoubt);
    let rec = symbiote::reconcile_session_jobs(reconcile_opts).ok()?;
    assert_eq!(rec.reconciled_jobs.len(), 1);
    assert_eq!(inspect_session_status(state_dir).ok()?.disposition, StatusDisposition::Active);

    let agy_ok = json!({
        "status": "SUCCESS",
        "structured_output": { "outcome": 1, "context_delta": ["app23-done"] }
    })
    .to_string()
    .into_bytes();
    let mut ok_ctrl = SimProcessControlPort::new();
    ok_ctrl.push_child(SimChildScript::completed(ProcessExit::SUCCESS, agy_ok, Vec::new()));
    let resumed = execute_plan_with_spawner_and_clock(
        resume_opts,
        StdProcessRunner::with_clock_control_and_timeout(
            Arc::clone(&clock),
            ok_ctrl,
            CliTimeoutSecs::const_new::<30>(),
        ),
        clock,
        |_| {},
        |_| {},
    );
    assert!(
        matches!(resumed, Ok(PlanExecutionOutput::Executed(_))),
        "expected v0 plan_bindings resume to execute cleanly, got {resumed:?}"
    );

    let mut v1_fixture: Value =
        serde_json::from_slice(include_bytes!("../fixtures/plan_bindings_v1.json")).ok()?;
    v1_fixture["base_dir"] = json!(task_dir_str);
    v1_fixture["bindings"][0]["working_dir"] = json!(task_dir_str);
    fs::write(&bindings_path, serde_json::to_vec(&v1_fixture).ok()?).ok()?;
    assert_eq!(inspect_session_status(state_dir).ok()?.disposition, StatusDisposition::Completed);

    let mut v2_fixture: Value =
        serde_json::from_slice(include_bytes!("../fixtures/plan_bindings_v2.json")).ok()?;
    v2_fixture["base_dir"] = json!(task_dir_str);
    v2_fixture["bindings"][0]["working_dir"] = json!(task_dir_str);
    fs::write(&bindings_path, serde_json::to_vec(&v2_fixture).ok()?).ok()?;
    assert_eq!(inspect_session_status(state_dir).ok()?.disposition, StatusDisposition::Completed);

    let mut v3_fixture: Value =
        serde_json::from_slice(include_bytes!("../fixtures/plan_bindings_v3.json")).ok()?;
    v3_fixture["base_dir"] = json!(task_dir_str);
    v3_fixture["bindings"][0]["working_dir"] = json!(task_dir_str);
    fs::write(&bindings_path, serde_json::to_vec(&v3_fixture).ok()?).ok()?;
    assert_eq!(inspect_session_status(state_dir).ok()?.disposition, StatusDisposition::Completed);
    Some(())
}

/// Bound to `spec/features/app.feature` (`@APP-23`).
#[cfg(feature = "sim")]
#[test]
fn app_23_plan_bindings_writes_current_loads_golden_fixtures_and_fails_closed_on_future_versions() {
    let checked = (|| -> Option<()> {
        let dir = ScenarioTempDir::new("app23-format-version").ok()?;
        let plan_file = dir.0.join("plan.yaml");
        let task_dir = dir.0.join("task-work");
        fs::create_dir_all(&task_dir).ok()?;
        let task_dir_canonical = fs::canonicalize(&task_dir).ok()?;
        let task_dir_str = task_dir_canonical.to_str()?;
        fs::write(
            &plan_file,
            format!(
                "tasks:\n  - id: T-1\n    title: Golden task\n    status: pending\n    git_worktree_path: {task_dir_str}\n"
            ),
        )
        .ok()?;

        let state_path = dir.0.join("state");
        let state_dir = StateDirPath::try_new(state_path.to_str()?.to_owned()).ok()?;
        let plan_path = PlanPath::try_new(plan_file.to_str()?.to_owned()).ok()?;

        let fresh_opts = RunPlanOptions {
            plan_path,
            provider: CliProviderChoice::Agy,
            worker_mode: CliExecutionMode::ReadOnly,
            env_passthrough: symbiote::CliEnvPassthrough::empty(),
            model: None,
            capacity: PlanCapacity::Explicit(Capacity::const_new::<2>()),
            filter: PlanFilterMode::Runnable,
            catalog: CatalogMode::None,
            state_dir: Some(state_dir.clone()),
            resume: ResumeMode::Fresh,
            execution_mode: ExecutionMode::Execute,
            max_ticks: MaxTicks::const_new::<2>(),
            poll_ms: PollIntervalMs::const_new::<1>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<2>(),
            task_timeout: None,
            liveness_timeout_secs: None,
            build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
            gate_config: None,
            format: OutputFormat::Json,
        };
        let clock = Arc::new(ManualClock::new());
        let first_run = execute_plan_with_spawner_and_clock(
            &fresh_opts,
            CountingKillSpawner { kills: Arc::new(std::sync::atomic::AtomicUsize::new(0)) },
            Arc::clone(&clock),
            |_| {},
            |_| {},
        );
        assert!(matches!(first_run, Err(AppError::JobsInDoubt(_))));

        let bindings_path = state_path.join("plan_bindings.json");
        let persisted_current = fs::read(&bindings_path).ok()?;
        assert_eq!(
            symbiote_runtime::probe_json_format_version(
                &persisted_current,
                symbiote_runtime::PersistedArtifactKind::PlanBindings,
            ),
            Ok(symbiote_runtime::FormatVersion::CURRENT)
        );
        let parsed_current: Value = serde_json::from_slice(&persisted_current).ok()?;
        assert_eq!(
            parsed_current["format_version"],
            symbiote_runtime::FormatVersion::CURRENT.as_u8()
        );

        let resume_opts = RunPlanOptions {
            resume: ResumeMode::Resume,
            capacity: PlanCapacity::Default,
            max_ticks: MaxTicks::const_new::<32>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<200>(),
            ..fresh_opts
        };
        let reconcile_opts = symbiote::ReconcileOptions {
            state_dir: state_dir.clone(),
            target: symbiote::ReconcileTarget::All,
            evidence: symbiote::ReconcileEvidence::try_new("verified offline".to_owned()).ok()?,
            format: OutputFormat::Json,
        };

        verify_plan_bindings_rejects_future_and_invalid_versions(
            &resume_opts,
            &state_dir,
            &reconcile_opts,
            &clock,
        )?;
        fs::write(&bindings_path, &persisted_current).ok()?;

        verify_plan_bindings_golden_fixtures_resume_and_status(
            &resume_opts,
            &state_dir,
            &reconcile_opts,
            task_dir_str,
            clock,
        )?;
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/app.feature` (`@APP-24`).
#[test]
fn app_24_durable_run_plan_persists_producer_descriptor_and_status_resolves_it() {
    let checked = (|| -> Option<()> {
        let dir = ScenarioTempDir::new("app24-producer-provenance").ok()?;
        let task_dir = dir.0.join("wt-a");
        fs::create_dir_all(&task_dir).ok()?;
        let task_dir_canonical = fs::canonicalize(&task_dir).ok()?;
        let task_dir_str = task_dir_canonical.to_str()?;
        let plan_path = dir.0.join("plan.yaml");
        let yaml = format!(
            "tasks:\n  - id: T-PROV-A\n    title: Provenance task\n    status: pending\n    git_worktree_path: {task_dir_str}\n"
        );
        fs::write(&plan_path, yaml).ok()?;
        let state_path = dir.0.join("state");
        let state_dir = StateDirPath::try_new(state_path.to_str()?.to_owned()).ok()?;
        let model = symbiote_atlas::ModelName::try_new("gpt-5".to_owned()).ok()?;

        let options = RunPlanOptions {
            plan_path: PlanPath::try_new(plan_path.to_str()?.to_owned()).ok()?,
            provider: CliProviderChoice::Codex,
            model: Some(model.clone()),
            worker_mode: CliExecutionMode::ReadOnly,
            env_passthrough: symbiote::CliEnvPassthrough::empty(),
            catalog: CatalogMode::None,
            filter: PlanFilterMode::All,
            capacity: PlanCapacity::Explicit(Capacity::const_new::<2>()),
            max_ticks: MaxTicks::const_new::<32>(),
            poll_ms: PollIntervalMs::const_new::<1>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<200>(),
            execution_mode: ExecutionMode::Execute,
            state_dir: Some(state_dir.clone()),
            resume: ResumeMode::Fresh,
            task_timeout: None,
            liveness_timeout_secs: None,
            build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
            gate_config: None,
            format: OutputFormat::Json,
        };

        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(
            json!({
                "type": "item.completed",
                "item": {
                    "type": "agent_message",
                    "text": json!({ "outcome": 1, "context_delta": ["prov-done"] }).to_string()
                }
            })
            .to_string(),
        );
        let mut ndjson_events = Vec::new();
        let _out = run_tracked_plan_with_manual_clock(
            &options,
            runner,
            |line| ndjson_events.push(line.to_owned()),
            "app_24 plan run",
        )?;

        // NDJSON job_submitted carries a non-null 32-hex producer_descriptor_id.
        let submitted_ndjson: Value = ndjson_events
            .iter()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|v| v["event"] == "job_submitted")?;
        let ndjson_digest = submitted_ndjson["producer_descriptor_id"].as_str()?;
        assert_eq!(ndjson_digest.len(), 32);

        // Durable SessionPersistence artifacts directory holds the content-addressed blob.
        let artifacts_dir = state_path.join(symbiote_runtime::ARTIFACTS_DIR_NAME);
        assert!(artifacts_dir.join(ndjson_digest).is_file());

        // sym status resolves ProducerDescriptor read-only in both text and JSON output.
        let status = inspect_session_status(&state_dir).ok()?;
        assert_eq!(status.disposition, StatusDisposition::Completed);
        assert_eq!(status.jobs.len(), 1);
        let symbiote::JobProducerProvenance::Resolved { descriptor_id, descriptor } =
            &status.jobs[0].producer
        else {
            return None;
        };
        assert_eq!(descriptor_id.as_str(), ndjson_digest);
        assert_eq!(descriptor.provider().as_str(), "codex");
        assert_eq!(descriptor.model(), Some(&model));
        let instr_digest = descriptor.instruction_digest()?;
        let prompt_digest = descriptor.prompt_digest()?;
        assert_eq!(instr_digest.as_str().len(), 32);
        assert_eq!(prompt_digest.as_str().len(), 32);
        assert_ne!(instr_digest, prompt_digest);
        assert!(artifacts_dir.join(instr_digest.as_str()).is_file());
        assert!(artifacts_dir.join(prompt_digest.as_str()).is_file());
        assert_eq!(descriptor.pattern(), None);

        let json_out = symbiote::format_session_status(&status, OutputFormat::Json);
        let parsed: Value = serde_json::from_str(&json_out).ok()?;
        assert_eq!(parsed["jobs"][0]["producer_descriptor_id"], ndjson_digest);
        assert_eq!(parsed["jobs"][0]["producer"]["status"], "available");
        assert_eq!(parsed["jobs"][0]["producer"]["provider"], "codex");
        assert_eq!(parsed["jobs"][0]["producer"]["model"], "gpt-5");
        assert_eq!(parsed["jobs"][0]["producer"]["instruction_digest"], instr_digest.as_str());
        assert_eq!(parsed["jobs"][0]["producer"]["prompt_digest"], prompt_digest.as_str());

        let text_out = symbiote::format_session_status(&status, OutputFormat::Text);
        assert!(text_out.contains("producer=codex/gpt-5"));
        assert!(text_out.contains(&format!("instruction_digest={}", instr_digest.as_str())));
        assert!(text_out.contains(&format!("prompt_digest={}", prompt_digest.as_str())));
        assert!(text_out.contains(&format!("producer_digest={ndjson_digest}")));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn setup_app_25_durable_run()
-> Option<(ScenarioTempDir, std::path::PathBuf, StateDirPath, RunPlanOptions)> {
    let dir = ScenarioTempDir::new("app25-producer-integrity").ok()?;
    let task_dir = dir.0.join("wt-a");
    fs::create_dir_all(&task_dir).ok()?;
    let task_dir_canonical = fs::canonicalize(&task_dir).ok()?;
    let task_dir_str = task_dir_canonical.to_str()?;
    let plan_path = dir.0.join("plan.yaml");
    fs::write(
        &plan_path,
        format!(
            "tasks:\n  - id: T-PROV-INT\n    title: Integrity task\n    status: pending\n    git_worktree_path: {task_dir_str}\n"
        ),
    )
    .ok()?;
    let state_path = dir.0.join("state");
    let state_dir = StateDirPath::try_new(state_path.to_str()?.to_owned()).ok()?;
    let options = RunPlanOptions {
        plan_path: PlanPath::try_new(plan_path.to_str()?.to_owned()).ok()?,
        provider: CliProviderChoice::Agy,
        model: Some(symbiote_atlas::ModelName::try_new("gemini-3.1-pro".to_owned()).ok()?),
        worker_mode: CliExecutionMode::ReadOnly,
        env_passthrough: symbiote::CliEnvPassthrough::empty(),
        catalog: CatalogMode::None,
        filter: PlanFilterMode::All,
        capacity: PlanCapacity::Explicit(Capacity::const_new::<2>()),
        max_ticks: MaxTicks::const_new::<32>(),
        poll_ms: PollIntervalMs::const_new::<1>(),
        max_blocked_polls: MaxBlockedPolls::const_new::<200>(),
        execution_mode: ExecutionMode::Execute,
        state_dir: Some(state_dir.clone()),
        resume: ResumeMode::Fresh,
        task_timeout: None,
        liveness_timeout_secs: None,
        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
        gate_config: None,
        format: OutputFormat::Json,
    };
    let mut runner = FakeProcessRunner::new();
    runner.push_stdout(
        json!({
            "status": "SUCCESS",
            "structured_output": { "outcome": 1, "context_delta": ["ok"] }
        })
        .to_string(),
    );
    let _out = run_tracked_plan_with_manual_clock(&options, runner, |_| {}, "app_25 durable run")?;
    Some((dir, state_path, state_dir, options))
}

/// Bound to `spec/features/app.feature` (`@APP-25`).
#[test]
fn app_25_status_reports_missing_or_tampered_producer_descriptors_and_rejects_future_version() {
    let checked = (|| -> Option<()> {
        let (_dir, state_path, state_dir, options) = setup_app_25_durable_run()?;

        let baseline = inspect_session_status(&state_dir).ok()?;
        let symbiote::JobProducerProvenance::Resolved { descriptor_id: digest, .. } =
            &baseline.jobs[0].producer
        else {
            return None;
        };
        let digest = digest.clone();
        let artifact_file =
            state_path.join(symbiote_runtime::ARTIFACTS_DIR_NAME).join(digest.as_str());

        // 1. Deleted artifact reports DurablyMissing cleanly in both struct and JSON/text output.
        fs::remove_file(&artifact_file).ok()?;
        let missing = inspect_session_status(&state_dir).ok()?;
        assert!(matches!(
            &missing.jobs[0].producer,
            symbiote::JobProducerProvenance::Unavailable {
                descriptor_id,
                status: symbiote_runtime::ArtifactStatus::DurablyMissing,
                ..
            } if descriptor_id == &digest
        ));
        let missing_json: Value =
            serde_json::from_str(&symbiote::format_session_status(&missing, OutputFormat::Json))
                .ok()?;
        assert_eq!(missing_json["jobs"][0]["producer"]["status"], "durably_missing");
        assert_eq!(missing_json["jobs"][0]["producer_descriptor_id"], digest.as_str());
        assert!(
            symbiote::format_session_status(&missing, OutputFormat::Text)
                .contains("producer_status=durably_missing")
        );

        // 2. Tampered artifact bytes fail content-address integrity check with Invalid.
        fs::write(&artifact_file, b"tampered-descriptor-payload").ok()?;
        let tampered = inspect_session_status(&state_dir).ok()?;
        assert!(matches!(
            &tampered.jobs[0].producer,
            symbiote::JobProducerProvenance::Unavailable {
                descriptor_id,
                status: symbiote_runtime::ArtifactStatus::Invalid,
                ..
            } if descriptor_id == &digest
        ));

        // 3. Unsupported future FormatVersion artifact referenced by event_log fails closed.
        let future_bytes = br#"{"format_version":4,"provider":"agy","instruction_digest":"343e1662793c64bf6f0d3597ba446f18"}"#;
        let future_digest = symbiote_kernel::ArtifactDigest::from_bytes(future_bytes).ok()?;
        fs::write(
            state_path.join(symbiote_runtime::ARTIFACTS_DIR_NAME).join(future_digest.as_str()),
            future_bytes,
        )
        .ok()?;
        let ev_log_path = state_path.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
        let original_log = fs::read_to_string(&ev_log_path).ok()?;
        let mut rewritten_log = String::with_capacity(original_log.len());
        let mut tip = "0".repeat(64);
        for line in original_log.lines() {
            let replaced = line.replace(digest.as_str(), future_digest.as_str());
            if let Some(idx) = replaced.find(",\"line_digest\":\"") {
                let prefix = &replaced[..idx];
                let chained = format!("{tip}\n{prefix}");
                let hex = symbiote_kernel::sha256_hex(chained.as_bytes());
                rewritten_log.push_str(prefix);
                rewritten_log.push_str(",\"line_digest\":\"sha256:");
                rewritten_log.push_str(&hex);
                rewritten_log.push_str("\"}\n");
                tip = hex;
            } else {
                let chained = format!("{tip}\n{replaced}");
                tip = symbiote_kernel::sha256_hex(chained.as_bytes());
                rewritten_log.push_str(&replaced);
                rewritten_log.push('\n');
            }
        }
        fs::write(&ev_log_path, rewritten_log).ok()?;
        let future_err = inspect_session_status(&state_dir);
        assert!(matches!(
            future_err,
            Err(AppError::UnsupportedFormatVersion(err))
                if err.artifact() == symbiote_runtime::PersistedArtifactKind::ProducerDescriptor
                    && err.found() == 4
                    && err.max_supported() == symbiote_runtime::FormatVersion::CURRENT
        ));
        let resumed = execute_plan_with_spawner(
            &RunPlanOptions { resume: ResumeMode::Resume, ..options },
            ThreadedProcessSpawner::new(FakeProcessRunner::new()),
            |_| {},
            |_| {},
        );
        assert!(matches!(resumed, Err(AppError::UnsupportedFormatVersion(_))), "{resumed:?}");
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn sorted_json_keys(value: &Value) -> Vec<String> {
    let mut keys: Vec<String> =
        value.as_object().map_or_default(|map| map.keys().cloned().collect());
    keys.sort();
    keys
}

fn build_app_26_canonical_status() -> Option<symbiote::SessionStatusSummary> {
    let instr_digest =
        symbiote_kernel::ArtifactDigest::try_new("11111111111111111111111111111111".to_owned())
            .ok()?;
    let prompt_digest =
        symbiote_kernel::ArtifactDigest::try_new("22222222222222222222222222222222".to_owned())
            .ok()?;
    let resolved_digest =
        symbiote_kernel::ArtifactDigest::try_new("33333333333333333333333333333333".to_owned())
            .ok()?;
    let missing_digest =
        symbiote_kernel::ArtifactDigest::try_new("44444444444444444444444444444444".to_owned())
            .ok()?;
    let descriptor = symbiote_runtime::ProducerDescriptor::new(
        symbiote_runtime::ProviderName::try_new("codex".to_owned()).ok()?,
        Some(symbiote_atlas::ModelName::try_new("gpt-5".to_owned()).ok()?),
        Some(instr_digest),
        Some(prompt_digest),
    )
    .with_pattern(symbiote_runtime::ProducerPatternRef::new(
        symbiote_atlas::PatternId::try_new("remediation".to_owned()).ok()?,
        symbiote_atlas::PatternVersion::const_new::<1>(),
    ));
    let jobs = symbiote::JobStatusList::try_new(vec![
        symbiote::JobStatusSummary {
            job_id: JobId::const_new::<1>(),
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            capability: CapabilityId::const_new::<1001>(),
            phase: JobPhase::Succeeded,
            cancel_state: symbiote::CancelRequestState::None,
            producer: symbiote::JobProducerProvenance::Resolved {
                descriptor_id: resolved_digest,
                descriptor,
            },
            worktree_commits: symbiote::WorktreeCommitProvenance::Unrecorded,
            reconciliations: symbiote::ReconcileProvenanceList::default(),
        },
        symbiote::JobStatusSummary {
            job_id: JobId::const_new::<2>(),
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<2>(),
            capability: CapabilityId::const_new::<1002>(),
            phase: JobPhase::Succeeded,
            cancel_state: symbiote::CancelRequestState::None,
            producer: symbiote::JobProducerProvenance::Unrecorded,
            worktree_commits: symbiote::WorktreeCommitProvenance::Unrecorded,
            reconciliations: symbiote::ReconcileProvenanceList::default(),
        },
        symbiote::JobStatusSummary {
            job_id: JobId::const_new::<3>(),
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<3>(),
            capability: CapabilityId::const_new::<1003>(),
            phase: JobPhase::Failed,
            cancel_state: symbiote::CancelRequestState::Requested,
            producer: symbiote::JobProducerProvenance::Unavailable {
                descriptor_id: missing_digest,
                status: symbiote_runtime::ArtifactStatus::DurablyMissing,
                diagnostic: symbiote::StatusDiagnostic::from_str("artifact file missing").ok(),
            },
            worktree_commits: symbiote::WorktreeCommitProvenance::Unrecorded,
            reconciliations: symbiote::ReconcileProvenanceList::default(),
        },
    ])
    .ok()?;
    let scope_rollup = symbiote::ScopeRollupList::try_new(vec![symbiote_kernel::ScopeRollup {
        scope_id: ROOT_SCOPE_ID,
        parent: None,
        session_id: None,
        revision: RevisionId::const_new::<1>(),
        open_jobs: 0,
        completed_jobs: 2,
        output_state: symbiote_kernel::ScopeOutputState::Returned,
        drain_state: symbiote_kernel::ScopeDrainState::Drained,
    }])
    .ok()?;
    Some(symbiote::SessionStatusSummary {
        state_dir: StateDirPath::from_str(".symbiote/golden-session").ok()?,
        session_id: Some(symbiote_kernel::SessionId::const_new::<1>()),
        sessions: symbiote::SessionRecordList::default(),
        disposition: StatusDisposition::Completed,
        context_status: ContextRecoveryStatus::Verified,
        context_warning: None,
        event_log_tail_health: symbiote::EventLogTailHealth::Clean,
        event_log_digest_status: symbiote::LogDigestStatus::Verified,
        context_log_tail_health: symbiote::ContextLogTailHealth::Clean,
        context_log_digest_status: symbiote::LogDigestStatus::Verified,
        provenance_log_tail_health: symbiote::ProvenanceLogTailHealth::Clean,
        accepted_events: symbiote::EventCount::const_new::<6>(),
        rejected_events: symbiote::EventCount::const_new::<0>(),
        admission_count: symbiote::EventCount::const_new::<0>(),
        scope_rollup,
        jobs,
        final_context: symbiote_context::Context::try_new(vec![
            "goal:golden".to_owned(),
            "done:t1".to_owned(),
        ])
        .ok(),
    })
}

fn build_app_26_structural_facts(
    e1: symbiote_event_log::EventId,
    e2: symbiote_event_log::EventId,
    ctx1: symbiote_context::ContextId,
    g1: GuardTag,
    tok: symbiote_kernel::KernelToken,
) -> Vec<symbiote_kernel::Fact> {
    use symbiote_kernel::Fact;

    let root = ROOT_SCOPE_ID;
    let child = symbiote_kernel::ScopeInstanceId::const_new::<2>();
    let rev1 = symbiote_kernel::INITIAL_REVISION_ID;
    let t1 = TransitionId::const_new::<1>();
    vec![
        Fact::SpliceAdmitted {
            scope: root,
            source_result_event: e2,
            new_revision: RevisionId::const_new::<2>(),
            causes: vec![e1],
        },
        Fact::SpliceRejected {
            scope: root,
            source_result_event: e2,
            reason: symbiote_kernel::SpliceRejectionReason::PlaceLimitExceeded,
            causes: vec![e1],
        },
        Fact::CompositeEntered {
            parent_scope: root,
            parent_revision: rev1,
            child_scope: child,
            transition: t1,
            consumed_tokens: vec![tok],
            entry_context_id: ctx1,
            entry_outcome: g1,
            causes: vec![e1],
        },
        Fact::CompositeEntryRejected {
            parent_scope: root,
            parent_revision: rev1,
            transition: t1,
            consumed_tokens: vec![tok],
            reason: symbiote_kernel::CompositeEntryRejectionReason::ContextLimitExceeded,
            causes: vec![e1],
        },
        Fact::CompositeExited {
            parent_scope: root,
            child_scope: child,
            exit_token: tok,
            causes: vec![e1],
        },
    ]
}

fn build_app_26_fact_ndjson_lines(compiled: &symbiote_plan::CompiledPlan) -> Option<Vec<String>> {
    use symbiote_adapter_cli::{
        CliFailureClass, CliFailureDiagnostic, CliFailureSummary, ExitCode,
    };
    use symbiote_event_log::{EventId, EventLog};
    use symbiote_kernel::{Fact, KernelToken, RetrySafetyEvidence, RetryWitnessId, SessionId};

    let e1 = EventId::try_new(1, 1).ok()?;
    let e2 = EventId::try_new(1, 2).ok()?;
    let ctx1 = symbiote_context::ContextId::const_new::<1>();
    let g1 = GuardTag::const_new::<1>();
    let tok = KernelToken::new(e1, ctx1, g1);
    let t1 = TransitionId::const_new::<1>();
    let j1 = JobId::const_new::<1>();
    let j2 = JobId::const_new::<2>();
    let descriptor_digest =
        symbiote_kernel::ArtifactDigest::try_new("33333333333333333333333333333333".to_owned())
            .ok()?;

    let mut facts = vec![
        Fact::SessionStarted {
            session: SessionId::const_new::<1>(),
            workflow: compiled.workflow().clone(),
            initial_context_id: ctx1,
            entry_outcome: g1,
            run_salt: None,
            causes: vec![],
        },
        Fact::JobCreated {
            scope: ROOT_SCOPE_ID,
            revision: symbiote_kernel::INITIAL_REVISION_ID,
            job: j1,
            transition: t1,
            input_tokens: vec![(symbiote_petri::PortKind::Dependency, tok)],
            causes: vec![e1],
        },
        Fact::JobSubmitted {
            job: j1,
            deadline_epoch_ms: None,
            producer_descriptor_id: Some(descriptor_digest),
            consumed_guidance_count: None,
            causes: vec![e1],
        },
        Fact::JobRunning { job: j1, causes: vec![e1] },
        Fact::JobSucceeded {
            job: j1,
            outcome: g1,
            output_context_id: ctx1,
            proposed_expansion: None,
            causes: vec![e1],
        },
        Fact::JobFailed { job: j1, reason: FailureKind::CapabilityError, causes: vec![e1] },
        Fact::JobInDoubt { job: j1, causes: vec![e1] },
        Fact::RetryEvidenceRecorded {
            job: j1,
            evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
            causes: vec![e1],
        },
        Fact::JobRetried { superseded: j1, replacement: j2, evidence_event: e2, causes: vec![e1] },
        Fact::CancelRequested { job: j1, causes: vec![e1] },
        Fact::CancelAcknowledged { job: j1, causes: vec![e1] },
        Fact::JobCancelled { job: j1, causes: vec![e1] },
        Fact::LateNotificationRecorded { job: j1, detail: "late".to_owned(), causes: vec![e1] },
    ];
    facts.extend(build_app_26_structural_facts(e1, e2, ctx1, g1, tok));

    let fail_diag = CliFailureDiagnostic::try_new(
        CliFailureClass::ProcessExit,
        Some(ProcessExit::Exited(ExitCode::const_new::<2>())),
        Some(CliFailureSummary::try_new("exit code 2: bad flag".to_owned()).ok()?),
    )
    .ok()?;

    let mut log = EventLog::new();
    let mut lines = Vec::with_capacity(facts.len());
    for (idx, fact) in facts.into_iter().enumerate() {
        let id = EventId::try_new(1, u64::try_from(idx + 1).ok()?).ok()?;
        let accepted = log.restore_accepted(id, fact).ok()?;
        let line = if idx == 5 {
            symbiote::format_fact_progress_ndjson_with_diagnostic(
                &accepted,
                compiled,
                Some(&fail_diag),
            )
        } else {
            symbiote::format_fact_progress_ndjson(&accepted, compiled)
        };
        lines.push(line);
    }
    Some(lines)
}

fn verify_app_26_other_cli_json_subcommands(
    plan_path: &PlanPath,
    state_dir: StateDirPath,
    expected_version: u64,
) -> Option<()> {
    #[cfg(feature = "sim")]
    {
        let demo_json: Value = serde_json::from_str(&run_cli(["demo", "--json"]).ok()?).ok()?;
        assert_eq!(demo_json["format_version"].as_u64(), Some(expected_version));

        let dst_json: Value =
            serde_json::from_str(&run_cli(["dst", "--seeds", "1", "--json"]).ok()?).ok()?;
        assert_eq!(dst_json["format_version"].as_u64(), Some(expected_version));
    }

    let dry_json: Value = serde_json::from_str(
        &run_cli(["run-plan", plan_path.as_str(), "--dry-run", "--json"]).ok()?,
    )
    .ok()?;
    assert_eq!(dry_json["format_version"].as_u64(), Some(expected_version));

    let mut run_runner = FakeProcessRunner::new();
    for note in ["plan-ok", "verify-ok"] {
        run_runner.push_stdout(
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
    let run_cmd =
        parse_cli_args(["run", "--provider", "codex", "--goal", "version check", "--json"]).ok()?;
    let run_json: Value =
        serde_json::from_str(&execute_command_with(&run_cmd, run_runner, |_| None).ok()?).ok()?;
    assert_eq!(run_json["format_version"].as_u64(), Some(expected_version));

    let reconcile_summary = symbiote::ReconcileSummary {
        state_dir,
        session_id: symbiote_kernel::SessionId::const_new::<1>(),
        evidence: symbiote::ReconcileEvidence::from_str("operator verified exit").ok()?,
        reconciled_jobs: symbiote::ReconciledJobList::try_new(vec![]).ok()?,
        remaining_in_doubt: symbiote::EventCount::const_new::<0>(),
        disposition: StatusDisposition::Completed,
    };
    let reconcile_json: Value = serde_json::from_str(&symbiote::format_reconcile_summary(
        &reconcile_summary,
        OutputFormat::Json,
    ))
    .ok()?;
    assert_eq!(reconcile_json["format_version"].as_u64(), Some(expected_version));

    let schema_json: Value = serde_json::from_str(&run_cli(["schema"]).ok()?).ok()?;
    assert!(schema_json.get("format_version").is_none());
    Some(())
}

struct GoldenSpawner(FakeProcessRunner);

impl symbiote_adapter_cli::ProcessSpawner for GoldenSpawner {
    type Handle = PromptCaptureHandle;

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        self.0.run(spec).map(|output| PromptCaptureHandle(Some(output)))
    }
}

fn run_app_26_retry(
    opts: &RunPlanOptions,
    mut on_line: impl FnMut(&str),
) -> Option<PlanExecutionOutput> {
    let clock = ManualClock::new();
    let mut run = |opts: &RunPlanOptions, runner| {
        execute_plan_with_spawner_and_clock(
            opts,
            GoldenSpawner(runner),
            &clock,
            |duration| {
                let _ = clock.advance(duration);
            },
            &mut on_line,
        )
    };
    let mut exhausted = FakeProcessRunner::new();
    for _ in 0..3 {
        exhausted.push_stdout("");
    }
    let limit = run(&RunPlanOptions { state_dir: None, ..opts.clone() }, exhausted);
    assert!(matches!(limit, Err(AppError::InvalidConfig { field: "run-plan", .. })));

    let mut runner = FakeProcessRunner::new();
    runner.push_stdout("");
    runner.push_stdout(
        json!({
            "type": "item.completed",
            "item": {
                "type": "agent_message",
                "text": json!({ "outcome": 1, "context_delta": ["done:t1"] }).to_string()
            }
        })
        .to_string(),
    );
    assert_executed(run(opts, runner), "app_26 live run")
}

/// Bound to `spec/features/app.feature` (`@APP-26`).
#[test]
fn app_26_cli_json_and_run_plan_ndjson_emit_format_version_one_matching_golden_fixtures() {
    let checked = (|| -> Option<()> {
        let expected_version = u64::from(symbiote::CliOutputFormatVersion::CURRENT.as_u8());
        assert_eq!(expected_version, 1);

        // 1. Canonical status --json output matches checked-in status_output_v1.json golden fixture.
        let status_golden_raw = include_str!("../fixtures/status_output_v1.json").trim_end();
        let status_golden_val: Value = serde_json::from_str(status_golden_raw).ok()?;
        assert_eq!(status_golden_val["format_version"].as_u64(), Some(expected_version));
        let canonical_status = build_app_26_canonical_status()?;
        let rendered_status =
            symbiote::format_session_status(&canonical_status, OutputFormat::Json);
        assert_eq!(rendered_status, status_golden_raw);

        // 2. Checked-in run_plan_ndjson_v1.jsonl golden fixture matches every Fact NDJSON variant.
        let ndjson_golden_lines: Vec<&str> =
            include_str!("../fixtures/run_plan_ndjson_v1.jsonl").lines().collect();
        assert_eq!(ndjson_golden_lines.len(), 30);
        let mut golden_shapes = std::collections::BTreeSet::new();
        for line in &ndjson_golden_lines {
            let val: Value = serde_json::from_str(line).ok()?;
            assert_eq!(val["format_version"].as_u64(), Some(expected_version));
            let event_name = val["event"].as_str()?.to_owned();
            // Both job_retried and halted have two distinct shapes.
            let _ = golden_shapes.insert((event_name, sorted_json_keys(&val)));
        }

        let dir = ScenarioTempDir::new("app-26-cli-versioning").ok()?;
        let plan_file = dir.0.join("plan.yaml");
        fs::write(&plan_file, "tasks:\n- id: T-1\n  title: Golden task\n  status: pending\n")
            .ok()?;
        let plan_path = PlanPath::try_new(plan_file.to_str()?.to_owned()).ok()?;
        let compiled =
            symbiote::load_and_compile_plan(&plan_path, PlanFilterMode::Runnable).ok()?;
        let actual_fact_lines = build_app_26_fact_ndjson_lines(&compiled)?;
        assert_eq!(actual_fact_lines.len(), 18);
        for (actual, expected) in actual_fact_lines.iter().zip(&ndjson_golden_lines[..18]) {
            assert_eq!(actual, expected);
        }

        // 3. Live durable run-plan execution + sym status --json match v1 golden fixture schemas.
        let state_path = dir.0.join("state");
        let state_dir = StateDirPath::try_new(state_path.to_str()?.to_owned()).ok()?;
        let opts = RunPlanOptions {
            plan_path: plan_path.clone(),
            provider: CliProviderChoice::Codex,
            model: Some(symbiote_atlas::ModelName::try_new("gpt-5".to_owned()).ok()?),
            worker_mode: CliExecutionMode::ReadOnly,
            env_passthrough: symbiote::CliEnvPassthrough::empty(),
            catalog: CatalogMode::None,
            filter: PlanFilterMode::Runnable,
            capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
            max_ticks: MaxTicks::const_new::<32>(),
            poll_ms: PollIntervalMs::const_new::<1>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<100>(),
            execution_mode: ExecutionMode::Execute,
            state_dir: Some(state_dir.clone()),
            resume: ResumeMode::Fresh,
            task_timeout: None,
            liveness_timeout_secs: None,
            build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
            gate_config: None,
            format: OutputFormat::Json,
        };
        let mut live_ndjson = Vec::new();
        let output = run_app_26_retry(&opts, |line| live_ndjson.push(line.to_owned()))?;
        let mut retries = Vec::new();
        for line in &live_ndjson {
            let val: Value = serde_json::from_str(line).ok()?;
            assert_eq!(val["format_version"].as_u64(), Some(expected_version));
            let event_name = val["event"].as_str()?;
            if matches!(event_name, "retry_wait" | "job_retried" | "retry_limit_reached") {
                assert_eq!(val["task_id"], "T-1");
                retries.push(event_name.to_owned());
            }
            let shape = (event_name.to_owned(), sorted_json_keys(&val));
            assert!(golden_shapes.contains(&shape), "{line}");
        }
        assert_eq!(
            retries,
            [
                "retry_wait",
                "job_retried",
                "retry_wait",
                "job_retried",
                "retry_limit_reached",
                "retry_wait",
                "job_retried"
            ]
        );

        let live_plan_json: Value = serde_json::from_str(&symbiote::format_plan_execution_output(
            &output,
            OutputFormat::Json,
        ))
        .ok()?;
        assert_eq!(live_plan_json["format_version"].as_u64(), Some(expected_version));
        let live_status = inspect_session_status(&state_dir).ok()?;
        let live_status_json: Value = serde_json::from_str(&symbiote::format_session_status(
            &live_status,
            OutputFormat::Json,
        ))
        .ok()?;
        assert_eq!(live_status_json["format_version"].as_u64(), Some(expected_version));
        assert_eq!(sorted_json_keys(&live_status_json), sorted_json_keys(&status_golden_val));

        // 4. Other CLI JSON subcommands emit format_version 1; schema remains unversioned JSON Schema.
        verify_app_26_other_cli_json_subcommands(&plan_path, state_dir, expected_version)?;
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn assert_app_27_admitted_variants(tmp_dir: &Path, base_opts: &RunPlanOptions) -> Option<()> {
    let mut ro_fake = FakeProcessRunner::new();
    ro_fake.push_stdout(agy_success_stdout("ro-1"));
    ro_fake.push_stdout(agy_success_stdout("ro-2"));
    let ro_opts = RunPlanOptions { worker_mode: CliExecutionMode::ReadOnly, ..base_opts.clone() };
    let (ro_spawner, ro_sleep) = worker_wait::tracked_threaded_spawner(ro_fake);
    let ro_res = execute_plan_with_spawner(&ro_opts, ro_spawner, ro_sleep, |_| {});
    assert!(
        matches!(ro_res, Ok(PlanExecutionOutput::Executed(_))),
        "app_27 read-only run failed: {ro_res:?}"
    );

    let mut cap1_fake = FakeProcessRunner::new();
    cap1_fake.push_stdout(agy_success_stdout("cap1-1"));
    cap1_fake.push_stdout(agy_success_stdout("cap1-2"));
    let cap1_opts = RunPlanOptions {
        capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
        ..base_opts.clone()
    };
    let (cap1_spawner, cap1_sleep) = worker_wait::tracked_threaded_spawner(cap1_fake);
    let cap1_res = execute_plan_with_spawner(&cap1_opts, cap1_spawner, cap1_sleep, |_| {});
    assert!(
        matches!(cap1_res, Ok(PlanExecutionOutput::Executed(_))),
        "app_27 capacity-1 run failed: {cap1_res:?}"
    );

    let ordered_file = tmp_dir.join("ordered.yaml");
    fs::write(
        &ordered_file,
        "tasks:\n\
- id: T-FIRST\n\
\x20 title: First\n\
\x20 status: pending\n\
- id: T-MID\n\
\x20 title: Middle\n\
\x20 status: pending\n\
\x20 git_worktree_path: wt-a\n\
\x20 depends_on:\n\
\x20 - T-FIRST\n\
- id: T-LAST\n\
\x20 title: Last\n\
\x20 status: pending\n\
\x20 depends_on:\n\
\x20 - T-MID\n",
    )
    .ok()?;
    let mut ord_fake = FakeProcessRunner::new();
    for note in ["ord-1", "ord-2", "ord-3"] {
        ord_fake.push_stdout(agy_success_stdout(note));
    }
    let ordered_opts = RunPlanOptions {
        plan_path: PlanPath::from_str(ordered_file.to_str()?).ok()?,
        ..base_opts.clone()
    };
    let (ord_spawner, ord_sleep) = worker_wait::tracked_threaded_spawner(ord_fake);
    let ord_res = execute_plan_with_spawner(&ordered_opts, ord_spawner, ord_sleep, |_| {});
    assert!(
        matches!(ord_res, Ok(PlanExecutionOutput::Executed(_))),
        "app_27 ordered run failed: {ord_res:?}"
    );

    let isolated_file = tmp_dir.join("isolated.yaml");
    fs::write(
        &isolated_file,
        "tasks:\n\
- id: T-ISO-A\n\
\x20 title: Isolated A\n\
\x20 status: pending\n\
\x20 git_worktree_path: wt-a\n\
- id: T-ISO-B\n\
\x20 title: Isolated B\n\
\x20 status: pending\n\
\x20 git_worktree_path: wt-b\n",
    )
    .ok()?;
    let mut iso_fake = FakeProcessRunner::new();
    iso_fake.push_stdout(agy_success_stdout("iso-1"));
    iso_fake.push_stdout(agy_success_stdout("iso-2"));
    let isolated_opts = RunPlanOptions {
        plan_path: PlanPath::from_str(isolated_file.to_str()?).ok()?,
        ..base_opts.clone()
    };
    let (iso_spawner, iso_sleep) = worker_wait::tracked_threaded_spawner(iso_fake);
    let iso_res = execute_plan_with_spawner(&isolated_opts, iso_spawner, iso_sleep, |_| {});
    assert!(
        matches!(iso_res, Ok(PlanExecutionOutput::Executed(_))),
        "app_27 isolated run failed: {iso_res:?}"
    );
    Some(())
}

/// Bound to `spec/features/app.feature` (`@APP-27`).
#[test]
fn app_27_concurrent_writable_tasks_require_exclusive_working_directories() {
    let checked = (|| -> Option<()> {
        let tmp = ScenarioTempDir::new("app27-workdir-exclusivity").ok()?;
        let wt_a = tmp.0.join("wt-a");
        let wt_b = tmp.0.join("wt-b");
        fs::create_dir(&wt_a).ok()?;
        fs::create_dir(&wt_b).ok()?;
        let canonical_parent = fs::canonicalize(&tmp.0).ok()?;
        let canonical_parent_str = canonical_parent.to_str()?;

        let colliding_file = tmp.0.join("colliding.yaml");
        fs::write(
            &colliding_file,
            "tasks:\n\
- id: T-LEFT\n\
\x20 title: Parallel left\n\
\x20 status: pending\n\
- id: T-RIGHT\n\
\x20 title: Parallel right\n\
\x20 status: pending\n",
        )
        .ok()?;
        let colliding_path = PlanPath::from_str(colliding_file.to_str()?).ok()?;
        let base_opts = RunPlanOptions {
            plan_path: colliding_path,
            provider: CliProviderChoice::Agy,
            worker_mode: CliExecutionMode::WorkspaceWrite,
            env_passthrough: symbiote::CliEnvPassthrough::empty(),
            model: None,
            capacity: PlanCapacity::Explicit(Capacity::const_new::<2>()),
            filter: PlanFilterMode::Runnable,
            catalog: CatalogMode::None,
            state_dir: None,
            resume: ResumeMode::Fresh,
            execution_mode: ExecutionMode::Execute,
            max_ticks: MaxTicks::const_new::<64>(),
            poll_ms: PollIntervalMs::const_new::<1>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<100>(),
            task_timeout: None,
            liveness_timeout_secs: None,
            build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
            gate_config: None,
            format: OutputFormat::Json,
        };
        let err = execute_plan_with_spawner(
            &base_opts,
            ThreadedProcessSpawner::new(FakeProcessRunner::new()),
            |_| {},
            |_| {},
        );
        assert!(matches!(
            err,
            Err(AppError::InvalidConfig { field: "working_dir", ref detail })
                if detail.contains("T-LEFT")
                    && detail.contains("T-RIGHT")
                    && detail.contains(canonical_parent_str)
        ));

        assert_app_27_admitted_variants(&tmp.0, &base_opts)?;
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn assert_app_28_synthetic_plan_fork_status_and_resume(tmp_dir: &Path) -> Option<()> {
    let plan_file = tmp_dir.join("fork-two.yaml");
    fs::write(
        &plan_file,
        "tasks:\n- id: T-A\n  title: Left\n  status: pending\n- id: T-B\n  title: Right\n  status: pending\n",
    )
    .ok()?;
    let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;
    let state_dir = StateDirPath::from_str(tmp_dir.join("state-fork").to_str()?).ok()?;
    let fresh_opts = RunPlanOptions {
        plan_path,
        provider: CliProviderChoice::Agy,
        worker_mode: CliExecutionMode::ReadOnly,
        env_passthrough: symbiote::CliEnvPassthrough::empty(),
        model: None,
        capacity: PlanCapacity::Explicit(Capacity::const_new::<2>()),
        filter: PlanFilterMode::Runnable,
        catalog: CatalogMode::None,
        state_dir: Some(state_dir.clone()),
        resume: ResumeMode::Fresh,
        execution_mode: ExecutionMode::Execute,
        max_ticks: MaxTicks::const_new::<1>(),
        poll_ms: PollIntervalMs::const_new::<1>(),
        max_blocked_polls: MaxBlockedPolls::const_new::<100>(),
        task_timeout: None,
        liveness_timeout_secs: None,
        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
        gate_config: None,
        format: OutputFormat::Json,
    };
    let (fresh_spawner, fresh_sleep) =
        worker_wait::tracked_threaded_spawner(FakeProcessRunner::new());
    assert_eq!(
        execute_plan_with_spawner(&fresh_opts, fresh_spawner, fresh_sleep, |_| {}),
        Err(AppError::TickBudgetExceeded {
            limit: MaxTicks::const_new::<1>(),
            resumability: symbiote::BudgetStopResumability::Resumable,
        })
    );
    // Simulate a crash while synthetic PlanFork (Job 1) is InDoubt.
    let persistence = symbiote_runtime::SessionPersistence::open(state_dir.as_str()).ok()?;
    let (store, ctx_log, ctxs) = persistence.open_session_logs::<String>().ok()?;
    let mut coord = symbiote_runtime::Coordinator::recover_with_context_sink(
        store,
        symbiote_atlas::InMemoryPatternCatalog::new(),
        ScriptedCrashWorker {
            emit_started_on_dispatch: false,
            reports: std::collections::VecDeque::new(),
        },
        symbiote_runtime::DeterministicEnv::new(),
        symbiote_scheduler::SchedulerPolicy::new(
            Capacity::const_new::<2>(),
            symbiote_scheduler::CausalFifoRanker,
        ),
        ctxs,
        ctx_log,
    )
    .ok()?;
    drop(coord.tick().ok()?);
    drop(coord.mark_in_doubt(JobId::const_new::<1>()).ok()?);
    drop(coord);

    // sym status must report Active (matching plan_runner auto-retry of synthetic PlanFork).
    assert_eq!(inspect_session_status(&state_dir).ok()?.disposition, StatusDisposition::Active);

    // Plain run-plan --resume auto-retries synthetic PlanFork and completes without reconcile!
    let mut resume_fake = FakeProcessRunner::new();
    resume_fake.push_stdout(agy_success_stdout("left-ok"));
    resume_fake.push_stdout(agy_success_stdout("right-ok"));
    let resume_opts = RunPlanOptions {
        resume: ResumeMode::Resume,
        capacity: PlanCapacity::Default,
        max_ticks: MaxTicks::const_new::<64>(),
        ..fresh_opts
    };
    let (resume_spawner, resume_sleep) = worker_wait::tracked_threaded_spawner(resume_fake);
    let resume_res = execute_plan_with_spawner(&resume_opts, resume_spawner, resume_sleep, |_| {});
    assert!(
        matches!(
            resume_res,
            Ok(PlanExecutionOutput::Executed(ref summary))
                if summary.capacity == Capacity::const_new::<2>()
        ),
        "app_28 synthetic fork resume failed: {resume_res:?}"
    );
    Some(())
}

fn assert_app_28_damaged_bindings_fail_closed(
    state_dir: &StateDirPath,
    plain_resume: &RunPlanOptions,
) -> Option<()> {
    let bindings_path = PathBuf::from(state_dir.as_str()).join("plan_bindings.json");
    let reconcile_opts = symbiote::ReconcileOptions {
        state_dir: state_dir.clone(),
        target: symbiote::ReconcileTarget::All,
        evidence: symbiote::ReconcileEvidence::try_new("verified offline".to_owned()).ok()?,
        format: OutputFormat::Json,
    };
    for (payload, expected_field) in [
        (Some(r#"{"format_version":2,"filter":"runnable","bindings":[]}"#), "capacity"),
        (Some(r#"{"format_version":2,"filter":"runnable","capacity":3"#), "state_dir"),
        (None, "state_dir"),
    ] {
        if let Some(payload) = payload {
            fs::write(&bindings_path, payload).ok()?;
        } else {
            fs::remove_file(&bindings_path).ok()?;
        }
        let event_log_path = PathBuf::from(state_dir.as_str()).join("event_log.jsonl");
        let events_before = fs::read(&event_log_path).ok()?;
        assert!(matches!(
            inspect_session_status(state_dir),
            Err(AppError::InvalidConfig { field, .. }) if field == expected_field
        ));
        assert!(matches!(
            symbiote::reconcile_session_jobs(&reconcile_opts),
            Err(AppError::InvalidConfig { field, .. }) if field == expected_field
        ));
        assert!(matches!(
            execute_plan_with_spawner(
                plain_resume,
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                |_| {},
                |_| {},
            ),
            Err(AppError::InvalidConfig { field, .. }) if field == expected_field
        ));
        assert_eq!(fs::read(&event_log_path).ok()?, events_before);
    }
    Some(())
}

fn mark_two_external_jobs_in_doubt(state_dir: &StateDirPath) -> Option<()> {
    simulate_mid_flight_crash(state_dir, Capacity::const_new::<3>(), false, 2)?;
    let persistence = symbiote_runtime::SessionPersistence::open(state_dir.as_str()).ok()?;
    let (store, ctx_log, ctxs) = persistence.open_session_logs::<String>().ok()?;
    let mut coord = symbiote_runtime::Coordinator::recover_with_context_sink(
        store,
        symbiote_atlas::InMemoryPatternCatalog::new(),
        ScriptedCrashWorker {
            emit_started_on_dispatch: false,
            reports: std::collections::VecDeque::new(),
        },
        symbiote_runtime::DeterministicEnv::new(),
        symbiote_scheduler::SchedulerPolicy::new(
            Capacity::const_new::<3>(),
            symbiote_scheduler::CausalFifoRanker,
        ),
        ctxs,
        ctx_log,
    )
    .ok()?;
    drop(coord.mark_in_doubt(JobId::const_new::<2>()).ok()?);
    drop(coord.mark_in_doubt(JobId::const_new::<3>()).ok()?);
    drop(coord);
    Some(())
}

/// Bound to `spec/features/app.feature` (`@APP-28`).
#[test]
fn app_28_plain_resume_persisted_capacity_quiescence_and_synthetic_status_parity() {
    let checked = (|| -> Option<()> {
        let tmp = ScenarioTempDir::new("app28-pass69").ok()?;
        let plan_file = tmp.0.join("three.yaml");
        fs::write(
            &plan_file,
            "tasks:\n- id: T-1\n  title: One\n  status: pending\n- id: T-2\n  title: Two\n  status: pending\n- id: T-3\n  title: Three\n  status: pending\n",
        )
        .ok()?;
        let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;
        let state_dir = StateDirPath::from_str(tmp.0.join("state").to_str()?).ok()?;

        let fresh_opts = RunPlanOptions {
            plan_path,
            provider: CliProviderChoice::Agy,
            worker_mode: CliExecutionMode::ReadOnly,
            env_passthrough: symbiote::CliEnvPassthrough::empty(),
            model: None,
            capacity: PlanCapacity::Explicit(Capacity::const_new::<3>()),
            filter: PlanFilterMode::Runnable,
            catalog: CatalogMode::None,
            state_dir: Some(state_dir.clone()),
            resume: ResumeMode::Fresh,
            execution_mode: ExecutionMode::Execute,
            max_ticks: MaxTicks::const_new::<7>(),
            poll_ms: PollIntervalMs::const_new::<1>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<100>(),
            task_timeout: None,
            liveness_timeout_secs: None,
            build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
            gate_config: None,
            format: OutputFormat::Json,
        };
        let (fresh_spawner, fresh_sleep) =
            worker_wait::tracked_threaded_spawner(FakeProcessRunner::new());
        assert_eq!(
            execute_plan_with_spawner(&fresh_opts, fresh_spawner, fresh_sleep, |_| {}),
            Err(AppError::TickBudgetExceeded {
                limit: MaxTicks::const_new::<7>(),
                resumability: symbiote::BudgetStopResumability::Resumable,
            })
        );

        mark_two_external_jobs_in_doubt(&state_dir)?;
        assert_eq!(inspect_session_status(&state_dir).ok()?.disposition, StatusDisposition::Active);

        let mismatched = RunPlanOptions {
            resume: ResumeMode::Resume,
            capacity: PlanCapacity::Explicit(Capacity::const_new::<2>()),
            max_ticks: MaxTicks::const_new::<16>(),
            ..fresh_opts.clone()
        };
        assert!(matches!(
            execute_plan_with_spawner(
                &mismatched,
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                |_| {},
                |_| {},
            ),
            Err(AppError::InvalidConfig { field: "capacity", .. })
        ));

        let mut resume_fake = FakeProcessRunner::new();
        resume_fake.push_stdout(agy_success_stdout("t3-ok"));
        let resume_shared = SharedProcessRunner::new(resume_fake);
        let plain_resume = RunPlanOptions {
            resume: ResumeMode::Resume,
            capacity: PlanCapacity::Default,
            max_ticks: MaxTicks::const_new::<1>(),
            ..fresh_opts
        };
        let (resume_spawner, resume_sleep) =
            worker_wait::tracked_threaded_spawner(resume_shared.clone());
        let res = execute_plan_with_spawner(&plain_resume, resume_spawner, resume_sleep, |_| {});
        assert!(matches!(
            res,
            Err(AppError::JobsInDoubt(ref jobs))
                if jobs.iter().any(|j| j.job_id == JobId::const_new::<2>())
                    && jobs.iter().any(|j| j.job_id == JobId::const_new::<3>())
        ));
        assert_eq!(resume_shared.inspect(|r| r.recorded().len()).ok(), Some(1));

        assert_app_28_damaged_bindings_fail_closed(&state_dir, &plain_resume)?;
        assert_app_28_synthetic_plan_fork_status_and_resume(&tmp.0)?;
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn assert_app_29_unhealthy_artifacts_dir_fails_closed(
    tmp_root: &std::path::Path,
    state_dir: &StateDirPath,
    artifacts_dir: &std::path::Path,
    fresh_opts: &RunPlanOptions,
) -> Option<()> {
    let backup_artifacts = tmp_root.join("artifacts_backup");
    fs::rename(artifacts_dir, &backup_artifacts).ok()?;
    fs::write(artifacts_dir, b"file-blocking-artifacts").ok()?;
    let resume_opts = RunPlanOptions {
        resume: ResumeMode::Resume,
        max_ticks: MaxTicks::const_new::<16>(),
        ..fresh_opts.clone()
    };
    assert!(matches!(
        inspect_session_status(state_dir),
        Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(_)))
    ));
    assert!(matches!(
        execute_plan_with_spawner(
            &resume_opts,
            ThreadedProcessSpawner::new(FakeProcessRunner::new()),
            |_| {},
            |_| {},
        ),
        Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(_)))
    ));

    fs::remove_file(artifacts_dir).ok()?;
    fs::rename(&backup_artifacts, artifacts_dir).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        fs::set_permissions(artifacts_dir, fs::Permissions::from_mode(0o000)).ok()?;
        let status_unreadable = inspect_session_status(state_dir);
        let resume_unreadable = execute_plan_with_spawner(
            &resume_opts,
            ThreadedProcessSpawner::new(FakeProcessRunner::new()),
            |_| {},
            |_| {},
        );
        fs::set_permissions(artifacts_dir, fs::Permissions::from_mode(0o700)).ok()?;
        assert!(matches!(
            status_unreadable,
            Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(_)))
        ));
        assert!(matches!(
            resume_unreadable,
            Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(_)))
        ));
    }
    Some(())
}

fn setup_app_29_two_step_session()
-> Option<(ScenarioTempDir, PathBuf, StateDirPath, RunPlanOptions)> {
    let tmp = ScenarioTempDir::new("app29-artifact-integrity").ok()?;
    let plan_file = tmp.0.join("two_step.yaml");
    fs::write(
        &plan_file,
        "tasks:\n- id: T-1\n  title: First\n  status: pending\n- id: T-2\n  title: Second\n  status: pending\n  depends_on:\n  - T-1\n",
    )
    .ok()?;
    let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;
    let state_path = tmp.0.join("state");
    let state_dir = StateDirPath::from_str(state_path.to_str()?).ok()?;
    let fresh_opts = RunPlanOptions {
        plan_path,
        provider: CliProviderChoice::Agy,
        worker_mode: CliExecutionMode::ReadOnly,
        env_passthrough: symbiote::CliEnvPassthrough::empty(),
        model: Some(symbiote_atlas::ModelName::try_new("gemini-3.1-pro".to_owned()).ok()?),
        capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
        filter: PlanFilterMode::Runnable,
        catalog: CatalogMode::None,
        state_dir: Some(state_dir.clone()),
        resume: ResumeMode::Fresh,
        execution_mode: ExecutionMode::Execute,
        max_ticks: MaxTicks::const_new::<4>(),
        poll_ms: PollIntervalMs::const_new::<1>(),
        max_blocked_polls: MaxBlockedPolls::const_new::<100>(),
        task_timeout: None,
        liveness_timeout_secs: None,
        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
        gate_config: None,
        format: OutputFormat::Json,
    };
    let mut first_runner = FakeProcessRunner::new();
    first_runner.push_stdout(agy_success_stdout("step-1-done"));
    let (spawner, sleep) = worker_wait::tracked_threaded_spawner(first_runner);
    assert_eq!(
        execute_plan_with_spawner(&fresh_opts, spawner, sleep, |_| {}),
        Err(AppError::TickBudgetExceeded {
            limit: MaxTicks::const_new::<4>(),
            resumability: symbiote::BudgetStopResumability::Resumable,
        })
    );
    Some((tmp, state_path, state_dir, fresh_opts))
}

fn read_state_tree(dir: &Path) -> Option<std::collections::BTreeMap<PathBuf, Vec<u8>>> {
    let mut files = std::collections::BTreeMap::new();
    for entry in fs::read_dir(dir).ok()? {
        let path = entry.ok()?.path();
        if path.is_dir() {
            files.extend(read_state_tree(&path)?);
        } else {
            let bytes = fs::read(&path).ok()?;
            drop(files.insert(path, bytes));
        }
    }
    Some(files)
}

/// `sym status` reports `corrupt`, and `--resume` refuses without writing anything.
fn assert_status_corrupt_and_resume_refuses(
    state_dir: &StateDirPath,
    resume_opts: &RunPlanOptions,
    kind: &str,
) -> Option<()> {
    let before = read_state_tree(Path::new(state_dir.as_str()))?;
    assert_eq!(inspect_session_status(state_dir).ok()?.disposition, StatusDisposition::Corrupt);
    let refused = execute_plan_with_spawner(
        resume_opts,
        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
        |_| {},
        |_| {},
    );
    assert!(
        matches!(
            &refused,
            Err(AppError::InvalidConfig { field: "state_dir", detail })
                if detail.contains(&format!("unavailable {kind} artifact"))
        ),
        "{refused:?}"
    );
    assert_eq!(read_state_tree(Path::new(state_dir.as_str()))?, before);
    Some(())
}

fn assert_resume_completes_second_step(resume_opts: &RunPlanOptions) {
    let mut runner = FakeProcessRunner::new();
    runner.push_stdout(agy_success_stdout("step-2-done"));
    let (spawner, sleep) = worker_wait::tracked_threaded_spawner(runner);
    let resumed = execute_plan_with_spawner(resume_opts, spawner, sleep, |_| {});
    assert!(matches!(resumed, Ok(PlanExecutionOutput::Executed(_))), "{resumed:?}");
}

/// Bound to `spec/features/app.feature` (`@APP-29`).
#[test]
fn app_29_resume_refuses_damaged_producer_artifacts_without_writing() {
    let checked = (|| -> Option<()> {
        let (_tmp, state_path, state_dir, fresh_opts) = setup_app_29_two_step_session()?;
        let resume_opts = RunPlanOptions {
            resume: ResumeMode::Resume,
            max_ticks: MaxTicks::const_new::<64>(),
            ..fresh_opts
        };
        let healthy = inspect_session_status(&state_dir).ok()?;
        let symbiote::JobProducerProvenance::Resolved { descriptor_id, descriptor } =
            &healthy.jobs[0].producer
        else {
            return None;
        };
        for digest in [descriptor_id, descriptor.instruction_digest()?, descriptor.prompt_digest()?]
        {
            let path = state_path
                .join(symbiote_runtime::ARTIFACTS_DIR_NAME)
                .join(digest.storage_file_name());
            let original = fs::read(&path).ok()?;
            fs::remove_file(&path).ok()?;
            assert_status_corrupt_and_resume_refuses(&state_dir, &resume_opts, "producer")?;
            fs::write(&path, b"tampered").ok()?;
            assert_status_corrupt_and_resume_refuses(&state_dir, &resume_opts, "producer")?;
            fs::write(&path, &original).ok()?;
        }
        assert_resume_completes_second_step(&resume_opts);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/app.feature` (`@APP-29`).
#[test]
fn app_29_resume_accepts_a_crash_partway_through_storing_artifacts() {
    use symbiote_runtime::ArtifactStore as _;

    let checked = (|| -> Option<()> {
        // Artifacts are stored before the fact that references them. A crash in between
        // leaves an unreferenced artifact and possibly a torn temporary file.
        let (_tmp, state_path, state_dir, fresh_opts) = setup_app_29_two_step_session()?;
        let resume_opts = RunPlanOptions {
            resume: ResumeMode::Resume,
            max_ticks: MaxTicks::const_new::<64>(),
            ..fresh_opts
        };
        let mut store = symbiote_runtime::SessionPersistence::open(&state_path)
            .ok()?
            .open_artifact_store()
            .ok()?;
        let orphan = store.put(b"prompt of a job that was never submitted").ok()?;
        fs::write(
            store.dir().join(format!(".tmp-{}-999999-0", orphan.storage_file_name())),
            b"prom",
        )
        .ok()?;
        assert_eq!(inspect_session_status(&state_dir).ok()?.disposition, StatusDisposition::Active);
        assert_resume_completes_second_step(&resume_opts);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/app.feature` (`@APP-29`).
#[test]
fn app_29_status_verifies_artifacts_dir_and_leaf_provenance_consistently_with_resume() {
    use symbiote_runtime::ArtifactStore as _;

    let checked = (|| -> Option<()> {
        let (tmp, state_path, state_dir, fresh_opts) = setup_app_29_two_step_session()?;

        let healthy = inspect_session_status(&state_dir).ok()?;
        assert_eq!(healthy.disposition, StatusDisposition::Active);
        let symbiote::JobProducerProvenance::Resolved { descriptor_id, descriptor } =
            &healthy.jobs[0].producer
        else {
            return None;
        };
        let descriptor_id = descriptor_id.clone();
        let instr_digest = descriptor.instruction_digest()?.clone();
        let prompt_digest = descriptor.prompt_digest()?.clone();
        let artifacts_dir = state_path.join(symbiote_runtime::ARTIFACTS_DIR_NAME);
        let instr_path = artifacts_dir.join(instr_digest.as_str());
        let prompt_path = artifacts_dir.join(prompt_digest.as_str());
        let orig_instr = fs::read(&instr_path).ok()?;
        let orig_prompt = fs::read(&prompt_path).ok()?;

        // Deleted or corrupted instruction leaf -> Unavailable + Corrupt, and put fails closed.
        fs::remove_file(&instr_path).ok()?;
        let missing_instr = inspect_session_status(&state_dir).ok()?;
        assert_eq!(missing_instr.disposition, StatusDisposition::Corrupt);
        assert!(matches!(
            &missing_instr.jobs[0].producer,
            symbiote::JobProducerProvenance::Unavailable {
                descriptor_id: d,
                status: symbiote_runtime::ArtifactStatus::DurablyMissing,
                ..
            } if d == &descriptor_id
        ));
        fs::write(&instr_path, b"corrupted-instruction-bytes").ok()?;
        let corrupt_instr = inspect_session_status(&state_dir).ok()?;
        assert_eq!(corrupt_instr.disposition, StatusDisposition::Corrupt);
        assert!(matches!(
            &corrupt_instr.jobs[0].producer,
            symbiote::JobProducerProvenance::Unavailable {
                descriptor_id: d,
                status: symbiote_runtime::ArtifactStatus::Invalid,
                ..
            } if d == &descriptor_id
        ));
        let mut rw_store = symbiote_runtime::SessionPersistence::open(&state_path)
            .ok()?
            .open_artifact_store()
            .ok()?;
        assert!(matches!(
            rw_store.put(&orig_instr),
            Err(symbiote_runtime::ArtifactStoreError::Backend(_))
        ));
        fs::write(&instr_path, &orig_instr).ok()?;

        // Deleted or corrupted prompt leaf -> Unavailable + Corrupt.
        fs::remove_file(&prompt_path).ok()?;
        let missing_prompt = inspect_session_status(&state_dir).ok()?;
        assert_eq!(missing_prompt.disposition, StatusDisposition::Corrupt);
        fs::write(&prompt_path, b"corrupted-prompt-bytes").ok()?;
        let corrupt_prompt = inspect_session_status(&state_dir).ok()?;
        assert_eq!(corrupt_prompt.disposition, StatusDisposition::Corrupt);
        assert!(matches!(
            &corrupt_prompt.jobs[0].producer,
            symbiote::JobProducerProvenance::Unavailable {
                status: symbiote_runtime::ArtifactStatus::Invalid,
                ..
            }
        ));
        fs::write(&prompt_path, &orig_prompt).ok()?;
        assert_eq!(inspect_session_status(&state_dir).ok()?.disposition, StatusDisposition::Active);

        assert_app_29_unhealthy_artifacts_dir_fails_closed(
            &tmp.0,
            &state_dir,
            &artifacts_dir,
            &fresh_opts,
        )?;
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[cfg(unix)]
fn replace_with_fifo(path: &std::path::Path) -> Option<Vec<u8>> {
    let original = fs::read(path).ok()?;
    fs::remove_file(path).ok()?;
    let status = std::process::Command::new("mkfifo").arg(path).status().ok()?;
    assert!(status.success());
    Some(original)
}

#[cfg(unix)]
fn restore_regular_file(path: &std::path::Path, bytes: &[u8]) -> Option<()> {
    fs::remove_file(path).ok()?;
    fs::write(path, bytes).ok()?;
    Some(())
}

/// Bound to `spec/features/app.feature` (`@APP-30`).
#[test]
fn app_30_sym_status_rejects_fifos_at_all_four_state_paths_without_blocking() {
    let checked = (|| -> Option<()> {
        let (_tmp, state_path, state_dir, _fresh_opts) = setup_app_29_two_step_session()?;
        let baseline = inspect_session_status(&state_dir).ok()?;
        assert_eq!(baseline.disposition, StatusDisposition::Active);
        let symbiote::JobProducerProvenance::Resolved { descriptor_id, .. } =
            &baseline.jobs[0].producer
        else {
            return None;
        };
        let artifact_path =
            state_path.join(symbiote_runtime::ARTIFACTS_DIR_NAME).join(descriptor_id.as_str());
        let bindings_path = state_path.join("plan_bindings.json");
        let event_log_path = state_path.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
        let context_log_path = state_path.join(symbiote_runtime::CONTEXT_LOG_FILE_NAME);

        #[cfg(unix)]
        {
            use std::time::{Duration, Instant};

            let bound = Duration::from_secs(2);

            // 1. FIFO at artifacts/<digest> -> Corrupt + Unavailable(Invalid) immediately.
            let orig_artifact = replace_with_fifo(&artifact_path)?;
            let t1 = Instant::now();
            let art_status = inspect_session_status(&state_dir).ok()?;
            assert!(t1.elapsed() < bound);
            assert_eq!(art_status.disposition, StatusDisposition::Corrupt);
            assert!(matches!(
                &art_status.jobs[0].producer,
                symbiote::JobProducerProvenance::Unavailable {
                    status: symbiote_runtime::ArtifactStatus::Invalid,
                    ..
                }
            ));
            restore_regular_file(&artifact_path, &orig_artifact)?;

            // 2. FIFO at plan_bindings.json -> AppError::Io immediately.
            let orig_bindings = replace_with_fifo(&bindings_path)?;
            let t2 = Instant::now();
            let bind_res = inspect_session_status(&state_dir);
            assert!(t2.elapsed() < bound);
            assert!(matches!(
                bind_res,
                Err(AppError::Io { operation: "open plan bindings file", ref detail })
                    if detail.contains("not a regular file")
            ));
            restore_regular_file(&bindings_path, &orig_bindings)?;

            // 3. FIFO at event_log.jsonl -> AppError::Runtime(Store(_)) immediately.
            let orig_events = replace_with_fifo(&event_log_path)?;
            let t3 = Instant::now();
            let ev_res = inspect_session_status(&state_dir);
            assert!(t3.elapsed() < bound);
            assert!(matches!(
                ev_res,
                Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
                    symbiote_runtime::StoreError::InvalidPath(
                        symbiote_runtime::StorePathError::NotARegularFile
                    )
                )))
            ));
            restore_regular_file(&event_log_path, &orig_events)?;

            // 4. FIFO at contexts.jsonl -> Corrupt + ContextRecoveryStatus::Unavailable immediately.
            let orig_contexts = replace_with_fifo(&context_log_path)?;
            let t4 = Instant::now();
            let ctx_status = inspect_session_status(&state_dir).ok()?;
            assert!(t4.elapsed() < bound);
            assert_eq!(ctx_status.disposition, StatusDisposition::Corrupt);
            assert_eq!(ctx_status.context_status, symbiote::ContextRecoveryStatus::Unavailable);
            assert_eq!(ctx_status.context_log_tail_health, symbiote::ContextLogTailHealth::Unknown);
            restore_regular_file(&context_log_path, &orig_contexts)?;

            assert_eq!(
                inspect_session_status(&state_dir).ok()?.disposition,
                StatusDisposition::Active
            );
        }

        #[cfg(not(unix))]
        {
            let _ = (&artifact_path, &bindings_path, &event_log_path, &context_log_path);
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn app_31_assert_mismatched_resume_refusals(
    state_path: &std::path::Path,
    base_resume: &RunPlanOptions,
) -> Option<()> {
    let before_events = fs::read(state_path.join(symbiote_runtime::EVENT_LOG_FILE_NAME)).ok()?;
    let before_bindings = fs::read(state_path.join("plan_bindings.json")).ok()?;
    let cases: [(&str, RunPlanOptions); 6] = [
        ("provider", RunPlanOptions { provider: CliProviderChoice::Codex, ..base_resume.clone() }),
        (
            "model",
            RunPlanOptions {
                model: Some(symbiote_atlas::ModelName::try_new("other-model".to_owned()).ok()?),
                ..base_resume.clone()
            },
        ),
        (
            "worker_mode",
            RunPlanOptions { worker_mode: CliExecutionMode::WorkspaceWrite, ..base_resume.clone() },
        ),
        ("catalog", RunPlanOptions { catalog: CatalogMode::Starter, ..base_resume.clone() }),
        (
            "capacity",
            RunPlanOptions {
                capacity: PlanCapacity::Explicit(Capacity::const_new::<2>()),
                ..base_resume.clone()
            },
        ),
        ("plan_path", RunPlanOptions { filter: PlanFilterMode::All, ..base_resume.clone() }),
    ];
    for (expected_field, opts) in cases {
        let res = execute_plan_with_spawner(
            &opts,
            ThreadedProcessSpawner::new(FakeProcessRunner::new()),
            |_| {},
            |_| {},
        );
        assert!(
            matches!(res, Err(AppError::InvalidConfig { field, .. }) if field == expected_field),
            "expected InvalidConfig({expected_field}), got {res:?}"
        );
        assert_eq!(
            fs::read(state_path.join(symbiote_runtime::EVENT_LOG_FILE_NAME)).ok().as_deref(),
            Some(before_events.as_slice())
        );
        assert_eq!(
            fs::read(state_path.join("plan_bindings.json")).ok().as_deref(),
            Some(before_bindings.as_slice())
        );
    }
    Some(())
}

fn app_31_assert_tampered_bindings_rejected(
    state_path: &std::path::Path,
    state_dir: &StateDirPath,
    plain_resume: &RunPlanOptions,
) -> Option<()> {
    let bindings_path = state_path.join("plan_bindings.json");
    let orig_bindings = fs::read(&bindings_path).ok()?;
    let reconcile_opts = symbiote::ReconcileOptions {
        state_dir: state_dir.clone(),
        target: symbiote::ReconcileTarget::All,
        evidence: symbiote::ReconcileEvidence::from_str("operator check").ok()?,
        format: OutputFormat::Json,
    };
    for (tampered, expected_field) in [
        (
            r#"{"format_version":2,"filter":"runnable","provider":"openresponses","base_dir":"/tmp","capacity":3,"bindings":[]}"#,
            "state_dir",
        ),
        (
            r#"{"format_version":2,"filter":"runnable","provider":"agy","model":"bad model","base_dir":"/tmp","capacity":3,"bindings":[]}"#,
            "state_dir",
        ),
        (
            r#"{"format_version":2,"filter":"runnable","provider":"agy","base_dir":"","capacity":3,"bindings":[]}"#,
            "state_dir",
        ),
        (
            r#"{"format_version":2,"filter":"runnable","provider":"agy","base_dir":"/tmp","capacity":65,"bindings":[]}"#,
            "capacity",
        ),
    ] {
        fs::write(&bindings_path, tampered).ok()?;
        assert!(matches!(
            inspect_session_status(state_dir),
            Err(AppError::InvalidConfig { field, .. }) if field == expected_field
        ));
        assert!(matches!(
            symbiote::reconcile_session_jobs(&reconcile_opts),
            Err(AppError::InvalidConfig { field, .. }) if field == expected_field
        ));
        assert!(matches!(
            execute_plan_with_spawner(
                plain_resume,
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                |_| {},
                |_| {},
            ),
            Err(AppError::InvalidConfig { field, .. }) if field == expected_field
        ));
    }
    fs::write(&bindings_path, orig_bindings).ok()?;
    Some(())
}

/// Bound to `spec/features/app.feature` (`@APP-31`).
#[test]
fn app_31_typed_session_run_config_enforces_structural_resume_and_shared_validation() {
    let checked = (|| -> Option<()> {
        let tmp = ScenarioTempDir::new("app31-session-run-config").ok()?;
        let plan_file = tmp.0.join("two_step.yaml");
        fs::write(
            &plan_file,
            "tasks:\n- id: T-1\n  title: First\n  status: pending\n- id: T-2\n  title: Second\n  status: pending\n  depends_on:\n  - T-1\n",
        )
        .ok()?;
        let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;
        let state_path = tmp.0.join("state");
        let state_dir = StateDirPath::from_str(state_path.to_str()?).ok()?;
        let fresh_opts = RunPlanOptions {
            plan_path,
            provider: CliProviderChoice::Agy,
            worker_mode: CliExecutionMode::ReadOnly,
            env_passthrough: symbiote::CliEnvPassthrough::empty(),
            model: Some(symbiote_atlas::ModelName::try_new("gemini-3.1-pro".to_owned()).ok()?),
            capacity: PlanCapacity::Explicit(Capacity::const_new::<3>()),
            filter: PlanFilterMode::Runnable,
            catalog: CatalogMode::None,
            state_dir: Some(state_dir.clone()),
            resume: ResumeMode::Fresh,
            execution_mode: ExecutionMode::Execute,
            max_ticks: MaxTicks::const_new::<4>(),
            poll_ms: PollIntervalMs::const_new::<1>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<100>(),
            task_timeout: None,
            liveness_timeout_secs: None,
            build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
            gate_config: None,
            format: OutputFormat::Json,
        };
        let mut first_runner = FakeProcessRunner::new();
        first_runner.push_stdout(agy_success_stdout("step-1-done"));
        let (first_spawner, first_sleep) = worker_wait::tracked_threaded_spawner(first_runner);
        assert_eq!(
            execute_plan_with_spawner(&fresh_opts, first_spawner, first_sleep, |_| {}),
            Err(AppError::TickBudgetExceeded {
                limit: MaxTicks::const_new::<4>(),
                resumability: symbiote::BudgetStopResumability::Resumable,
            })
        );

        let plain_resume = RunPlanOptions {
            resume: ResumeMode::Resume,
            capacity: PlanCapacity::Default,
            max_ticks: MaxTicks::const_new::<64>(),
            ..fresh_opts
        };
        app_31_assert_mismatched_resume_refusals(&state_path, &plain_resume)?;
        app_31_assert_tampered_bindings_rejected(&state_path, &state_dir, &plain_resume)?;

        let mut second_runner = FakeProcessRunner::new();
        second_runner.push_stdout(agy_success_stdout("step-2-done"));
        let (second_spawner, second_sleep) = worker_wait::tracked_threaded_spawner(second_runner);
        let resumed =
            execute_plan_with_spawner(&plain_resume, second_spawner, second_sleep, |_| {});
        assert!(
            matches!(resumed, Ok(PlanExecutionOutput::Executed(_))),
            "app_31 resumed run failed: {resumed:?}"
        );
        let Ok(PlanExecutionOutput::Executed(summary)) = resumed else {
            return None;
        };
        assert_eq!(summary.capacity, Capacity::const_new::<3>());
        assert_eq!(
            inspect_session_status(&state_dir).ok()?.disposition,
            StatusDisposition::Completed
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn app_32_make_non_monotonic_contexts(orig_ctx: &str) -> Option<Vec<u8>> {
    let mut lines: Vec<String> = orig_ctx.lines().map(ToOwned::to_owned).collect();
    let last_line = lines.last_mut()?;
    let mut entry: Value = serde_json::from_str(last_line).ok()?;
    entry["context"] = json!(["non-monotonic-tampered"]);
    *last_line = serde_json::to_string(&entry).ok()?;
    Some(format!("{}\n", lines.join("\n")).into_bytes())
}

/// Bound to `spec/features/app.feature` (`@APP-32`).
#[test]
fn app_32_shared_read_only_validation_aligns_status_corrupt_and_resume_refusal_without_mutation() {
    let checked = (|| -> Option<()> {
        let (_tmp, state_path, state_dir, fresh_opts) = setup_app_29_two_step_session()?;
        let resume_opts = RunPlanOptions {
            resume: ResumeMode::Resume,
            capacity: PlanCapacity::Default,
            max_ticks: MaxTicks::const_new::<64>(),
            ..fresh_opts
        };

        let ctx_path = state_path.join(symbiote_runtime::CONTEXT_LOG_FILE_NAME);
        let ev_path = state_path.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
        let orig_ctx_bytes = fs::read(&ctx_path).ok()?;
        let orig_ctx_str = String::from_utf8(orig_ctx_bytes.clone()).ok()?;
        let first_line_end = orig_ctx_bytes.iter().position(|&b| b == b'\n')? + 1;
        let truncated_bytes = orig_ctx_bytes[..first_line_end].to_vec();
        let torn_bytes = orig_ctx_bytes[..orig_ctx_bytes.len().saturating_sub(4)].to_vec();
        let non_monotonic_bytes = app_32_make_non_monotonic_contexts(&orig_ctx_str)?;

        let cases: [(&str, Option<&[u8]>); 5] = [
            ("deleted", None),
            ("truncated", Some(truncated_bytes.as_slice())),
            ("torn", Some(torn_bytes.as_slice())),
            ("corrupt-json", Some(b"not-valid-json\n".as_slice())),
            ("non-monotonic", Some(non_monotonic_bytes.as_slice())),
        ];
        for (label, replacement) in cases {
            match replacement {
                None => fs::remove_file(&ctx_path).ok()?,
                Some(bytes) => fs::write(&ctx_path, bytes).ok()?,
            }
            let ev_before = fs::read(&ev_path).ok()?;
            let ctx_before = fs::read(&ctx_path).ok();

            let status = inspect_session_status(&state_dir).ok()?;
            assert_eq!(
                status.disposition,
                StatusDisposition::Corrupt,
                "expected Corrupt for {label}"
            );
            assert_eq!(
                status.context_status,
                symbiote::ContextRecoveryStatus::Unavailable,
                "expected Unavailable for {label}"
            );
            assert!(status.context_warning.is_some(), "expected warning for {label}");

            let resumed = execute_plan_with_spawner(
                &resume_opts,
                ThreadedProcessSpawner::new(FakeProcessRunner::new()),
                |_| {},
                |_| {},
            );
            assert!(resumed.is_err(), "expected fail-closed resume for {label}, got {resumed:?}");
            assert_eq!(fs::read(&ev_path).ok().as_deref(), Some(ev_before.as_slice()));
            assert_eq!(fs::read(&ctx_path).ok(), ctx_before);
        }

        fs::write(&ctx_path, orig_ctx_bytes).ok()?;
        assert_eq!(inspect_session_status(&state_dir).ok()?.disposition, StatusDisposition::Active);

        let mut second_runner = FakeProcessRunner::new();
        second_runner.push_stdout(agy_success_stdout("step-2-done"));
        let (spawner, sleep) = worker_wait::tracked_threaded_spawner(second_runner);
        let completed = execute_plan_with_spawner(&resume_opts, spawner, sleep, |_| {});
        assert!(
            matches!(completed, Ok(PlanExecutionOutput::Executed(_))),
            "app_32 resumed run failed: {completed:?}"
        );
        assert_eq!(
            inspect_session_status(&state_dir).ok()?.disposition,
            StatusDisposition::Completed
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn assert_app_33_run_and_binary_secret_redaction(canary: &str) -> Option<()> {
    let bin = env!("CARGO_BIN_EXE_sym");
    let bad_output = Command::new(bin)
        .args([
            "run",
            "--provider",
            "codex",
            "--goal",
            "check",
            "--pass-secret-env",
            &format!("OPENAI_API_KEY={canary}"),
        ])
        .output()
        .ok()?;
    assert_eq!(bad_output.status.code(), Some(2));
    assert!(!String::from_utf8_lossy(&bad_output.stdout).contains(canary));
    assert!(!String::from_utf8_lossy(&bad_output.stderr).contains(canary));

    let cmd = parse_cli_args([
        "run",
        "--provider",
        "codex",
        "--goal",
        "env-test",
        "--pass-env",
        "APP_REGION",
        "--pass-secret-env",
        "OPENAI_API_KEY",
        "--json",
    ])
    .ok()?;
    let mut runner = FakeProcessRunner::new();
    for note in ["plan-done", "verify-done"] {
        runner.push_stdout(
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
    let shared = symbiote_adapter_cli::SharedProcessRunner::new(runner);
    let rendered = execute_command_with(&cmd, shared.clone(), |_| None).ok()?;
    assert!(!rendered.contains(canary));
    let policies = shared.inspect(|r| r.recorded_env_policies().to_vec()).ok()?;
    assert_eq!(policies.len(), 2);
    let allowed_op = symbiote_adapter_cli::EnvVarName::try_new("APP_REGION").ok()?;
    let allowed_sec = symbiote_adapter_cli::EnvVarName::try_new("OPENAI_API_KEY").ok()?;
    let other_sec = symbiote_adapter_cli::EnvVarName::try_new("ANTHROPIC_API_KEY").ok()?;
    for policy in &policies {
        assert!(policy.allows_env_var(&allowed_op));
        assert!(policy.allows_env_var(&allowed_sec));
        assert!(!policy.allows_env_var(&other_sec));
    }
    Some(())
}

/// Bound to `spec/features/app.feature` (`@APP-33`).
#[test]
fn app_33_provider_scoped_env_and_secret_passthrough_opt_in_with_zero_secret_leakage() {
    let checked =
        (|| -> Option<()> {
            let canary = "CANARY_SECRET_TOKEN_774411";
            assert_app_33_run_and_binary_secret_redaction(canary)?;

            let dir = ScenarioTempDir::new("app-33-env-passthrough").ok()?;
            let plan_file = dir.0.join("plan.yaml");
            fs::write(
                &plan_file,
                "tasks:\n\
             - id: T-ONE\n\
             \x20 title: First step\n\
             \x20 status: pending\n\
             - id: T-TWO\n\
             \x20 title: Second step\n\
             \x20 status: pending\n\
             \x20 depends_on: [T-ONE]\n",
            )
            .ok()?;
            let state_path = dir.0.join("state");
            let parsed = parse_cli_args([
                "run-plan",
                plan_file.to_str()?,
                "--provider",
                "agy",
                "--state-dir",
                state_path.to_str()?,
                "--pass-env",
                "RUST_LOG",
                "--pass-secret-env",
                "GEMINI_API_KEY",
                "--max-ticks",
                "5",
                "--poll-ms",
                "1",
                "--json",
            ])
            .ok()?;
            let symbiote::CliCommand::RunPlan(fresh_opts) = parsed else {
                return None;
            };

            let mut runner1 = FakeProcessRunner::new();
            runner1.push_stdout(agy_success_stdout("step-1-done"));
            let shared1 = symbiote_adapter_cli::SharedProcessRunner::new(runner1);
            let mut ndjson_lines = Vec::new();
            let pause = execute_plan_with_spawner_and_clock(
                &fresh_opts,
                ThreadedProcessSpawner::new(shared1.clone()),
                Arc::new(ManualClock::new()),
                std::thread::sleep,
                |line| ndjson_lines.push(line.to_owned()),
            );
            assert!(matches!(pause, Err(AppError::TickBudgetExceeded { .. })));
            let policies1 = shared1.inspect(|r| r.recorded_env_policies().to_vec()).ok()?;
            assert_eq!(policies1.len(), 1);
            assert!(
                policies1[0]
                    .allows_env_var(&symbiote_adapter_cli::EnvVarName::try_new("RUST_LOG").ok()?)
            );
            assert!(policies1[0].allows_env_var(
                &symbiote_adapter_cli::EnvVarName::try_new("GEMINI_API_KEY").ok()?
            ));
            assert!(!policies1[0].allows_env_var(
                &symbiote_adapter_cli::EnvVarName::try_new("OPENAI_API_KEY").ok()?
            ));
            assert!(
                !policies1[0]
                    .allows_env_var(&symbiote_adapter_cli::EnvVarName::try_new("CODEX_HOME").ok()?)
            );

            let bindings_raw = fs::read_to_string(state_path.join("plan_bindings.json")).ok()?;
            let bindings_json: Value = serde_json::from_str(&bindings_raw).ok()?;
            assert_eq!(bindings_json["pass_env"], json!(["RUST_LOG"]));
            assert_eq!(bindings_json["pass_secret_env"], json!(["GEMINI_API_KEY"]));
            assert!(!bindings_raw.contains(canary));
            assert!(ndjson_lines.iter().all(|line| !line.contains(canary)));

            assert_app_33_resume_parity(fresh_opts, canary)?;
            Some(())
        })();
    assert_eq!(checked, Some(()));
}

fn assert_app_33_resume_parity(fresh_opts: RunPlanOptions, canary: &str) -> Option<()> {
    let mismatched_resume = RunPlanOptions {
        resume: ResumeMode::Resume,
        env_passthrough: symbiote::CliEnvPassthrough::empty(),
        max_ticks: MaxTicks::const_new::<64>(),
        ..fresh_opts.clone()
    };
    let mismatch_err = execute_plan_with_spawner_and_clock(
        &mismatched_resume,
        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
        Arc::new(ManualClock::new()),
        std::thread::sleep,
        |_| {},
    )
    .err()?;
    assert!(matches!(mismatch_err, AppError::InvalidConfig { field: "pass_env", .. }));

    let matched_resume = RunPlanOptions {
        resume: ResumeMode::Resume,
        max_ticks: MaxTicks::const_new::<64>(),
        ..fresh_opts
    };
    let mut runner2 = FakeProcessRunner::new();
    runner2.push_stdout(agy_success_stdout("step-2-done"));
    let shared2 = symbiote_adapter_cli::SharedProcessRunner::new(runner2);
    let done = execute_plan_with_spawner_and_clock(
        &matched_resume,
        ThreadedProcessSpawner::new(shared2.clone()),
        Arc::new(ManualClock::new()),
        std::thread::sleep,
        |_| {},
    )
    .ok()?;
    let done_json = symbiote::format_plan_execution_output(&done, OutputFormat::Json);
    assert!(!done_json.contains(canary));
    assert_eq!(shared2.inspect(|r| r.recorded_env_policies().len()).ok(), Some(1));
    Some(())
}

/// Bound to `spec/features/app.feature` (`@APP-34`).
#[test]
fn app_34_cli_help_output_omits_internal_rust_symbol_names() {
    let checked = (|| -> Option<()> {
        let bin = env!("CARGO_BIN_EXE_sym");
        let forbidden_tokens = [
            "::",
            "Coordinator",
            "TickKind",
            "PatternCatalog",
            "PatternRef",
            "WorkerPort",
            "FaultProfile",
            "symbiote_sim",
            "WorkflowNet",
            "JobId",
            "InDoubt",
            "u64",
        ];
        let invocations: &[&[&str]] = &[
            &["--help"],
            #[cfg(feature = "sim")]
            &["demo", "--help"],
            #[cfg(feature = "sim")]
            &["dst", "--help"],
            &["schema", "--help"],
            &["run", "--help"],
            &["run-plan", "--help"],
            &["status", "--help"],
            &["reconcile", "--help"],
        ];
        for args in invocations {
            let output = Command::new(bin).args(*args).output().ok()?;
            assert_eq!(output.status.code(), Some(0), "help failed for {args:?}");
            let stdout = String::from_utf8(output.stdout).ok()?;
            assert!(!stdout.trim().is_empty(), "empty help output for {args:?}");
            for token in forbidden_tokens {
                assert!(
                    !stdout.contains(token),
                    "help output for {args:?} leaked internal symbol `{token}`:\n{stdout}"
                );
            }
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/app.feature` (`@APP-35`).
#[test]
fn app_35_json_flag_emits_structured_json_errors_preserving_closed_exit_codes() {
    let checked = (|| -> Option<()> {
        let bin = env!("CARGO_BIN_EXE_sym");
        let canary = "SECRET_JSON_ERROR_CANARY_9911";

        let parse_out =
            Command::new(bin).args(["run", "--unknown-flag", "--json"]).output().ok()?;
        assert_eq!(parse_out.status.code(), Some(2));
        assert_eq!(parse_out.stdout, [] as [u8; 0]);
        let parse_val: Value = serde_json::from_slice(&parse_out.stderr).ok()?;
        assert_eq!(parse_val["format_version"], json!(1));
        assert_eq!(parse_val["error"]["kind"], json!("parse"));
        assert_ne!(parse_val["error"]["message"].as_str()?, "");

        let secret_out = Command::new(bin)
            .args([
                "run",
                "--provider",
                "codex",
                "--goal",
                "test",
                &format!("--api-key={canary}"),
                "--json",
            ])
            .output()
            .ok()?;
        assert_eq!(secret_out.status.code(), Some(2));
        assert_eq!(secret_out.stdout, [] as [u8; 0]);
        let secret_stderr = String::from_utf8(secret_out.stderr).ok()?;
        assert!(!secret_stderr.contains(canary));
        let secret_val: Value = serde_json::from_str(&secret_stderr).ok()?;
        assert_eq!(secret_val["format_version"], json!(1));
        assert_eq!(secret_val["error"]["kind"], json!("parse"));

        let missing_dir = std::env::temp_dir().join("symbiote-app-35-nonexistent-dir");
        drop(fs::remove_dir_all(&missing_dir));
        let status_out =
            Command::new(bin).args(["status", missing_dir.to_str()?, "--json"]).output().ok()?;
        assert_eq!(status_out.status.code(), Some(1));
        assert_eq!(status_out.stdout, [] as [u8; 0]);
        let status_val: Value = serde_json::from_slice(&status_out.stderr).ok()?;
        assert_eq!(status_val["format_version"], json!(1));
        assert_eq!(status_val["error"]["kind"], json!("runtime"));

        let resumable_err = AppError::TickBudgetExceeded {
            limit: MaxTicks::const_new::<4>(),
            resumability: symbiote::BudgetStopResumability::Resumable,
        };
        assert_eq!(resumable_err.exit_code(), 3);
        let resumable_val: Value =
            serde_json::from_str(&symbiote::format_cli_error(&resumable_err, OutputFormat::Json))
                .ok()?;
        assert_eq!(resumable_val["format_version"], json!(1));
        assert_eq!(resumable_val["error"]["kind"], json!("tick_budget_exceeded"));

        let in_doubt_err = AppError::JobsInDoubt(symbiote::InDoubtJobList::default());
        assert_eq!(in_doubt_err.exit_code(), 4);
        let in_doubt_val: Value =
            serde_json::from_str(&symbiote::format_cli_error(&in_doubt_err, OutputFormat::Json))
                .ok()?;
        assert_eq!(in_doubt_val["format_version"], json!(1));
        assert_eq!(in_doubt_val["error"]["kind"], json!("jobs_in_doubt"));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn run_git_checked(dir: &std::path::Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Symbiote Test")
        .env("GIT_AUTHOR_EMAIL", "test@symbiote.local")
        .env("GIT_COMMITTER_NAME", "Symbiote Test")
        .env("GIT_COMMITTER_EMAIL", "test@symbiote.local")
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8(output.stdout).ok()?.trim().to_owned())
}

#[derive(Clone)]
struct GitCommittingWorkerRunner {
    commit_repo: PathBuf,
    /// How long each run takes, in addition to its `git` commands.
    delay: std::time::Duration,
}

impl ProcessRunner for GitCommittingWorkerRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        std::thread::sleep(self.delay);
        let prompt = format!("{}\n{}", spec.args.as_slice().join(" "), spec.stdin.as_str());
        let note = if prompt.contains("`T-COMMIT`") {
            fs::write(self.commit_repo.join("worker.txt"), "worker change\n")
                .map_err(|err| ProcessError::IoFailed(format!("write worker file: {err}")))?;
            drop(
                run_git_checked(&self.commit_repo, &["add", "worker.txt"])
                    .ok_or_else(|| ProcessError::IoFailed("git add failed".to_owned()))?,
            );
            drop(
                run_git_checked(&self.commit_repo, &["commit", "-m", "worker commit"])
                    .ok_or_else(|| ProcessError::IoFailed("git commit failed".to_owned()))?,
            );
            "committed"
        } else {
            "clean"
        };
        let stdout = json!({
            "type": "item.completed",
            "item": {
                "type": "agent_message",
                "text": json!({ "outcome": 1, "context_delta": [note] }).to_string()
            }
        })
        .to_string();
        Ok(ProcessOutput::new(ProcessExit::SUCCESS, stdout, String::new()))
    }
}

struct App36Fixture {
    dir: PathBuf,
    repo: PathBuf,
    linked_wt: PathBuf,
    state_path: PathBuf,
    plan_file: PathBuf,
    start_oid: String,
    linked_start_oid: String,
}

fn setup_app_36_fixture(name: &str) -> Option<App36Fixture> {
    let dir = std::env::temp_dir().join(format!("symbiote-app-36-{name}-{}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    let repo = dir.join("repo");
    let linked_wt = dir.join("linked-wt");
    let state_path = dir.join("state");
    fs::create_dir_all(&repo).ok()?;

    drop(run_git_checked(&repo, &["init", "-b", "main"])?);
    fs::write(repo.join("README.md"), "initial\n").ok()?;
    drop(run_git_checked(&repo, &["add", "README.md"])?);
    drop(run_git_checked(&repo, &["commit", "-m", "initial commit"])?);
    let start_oid = run_git_checked(&repo, &["rev-parse", "HEAD"])?;
    drop(run_git_checked(&repo, &["worktree", "add", "-b", "linked-branch", linked_wt.to_str()?])?);
    let linked_start_oid = run_git_checked(&linked_wt, &["rev-parse", "HEAD"])?;
    assert_eq!(start_oid, linked_start_oid);

    let plan_file = dir.join("plan.yaml");
    fs::write(
        &plan_file,
        format!(
            "tasks:\n\
             \x20 - id: T-COMMIT\n\
             \x20   title: Advance main repo HEAD\n\
             \x20   status: pending\n\
             \x20   git_worktree_path: {}\n\
             \x20 - id: T-CLEAN\n\
             \x20   title: Inspect linked worktree without commit\n\
             \x20   status: pending\n\
             \x20   depends_on:\n\
             \x20     - T-COMMIT\n\
             \x20   git_worktree_path: {}\n",
            repo.display(),
            linked_wt.display(),
        ),
    )
    .ok()?;
    Some(App36Fixture { dir, repo, linked_wt, state_path, plan_file, start_oid, linked_start_oid })
}

fn app_36_options(fx: &App36Fixture) -> Option<RunPlanOptions> {
    let state_dir = StateDirPath::try_new(fx.state_path.to_str()?.to_owned()).ok()?;
    Some(RunPlanOptions {
        plan_path: PlanPath::try_new(fx.plan_file.to_str()?.to_owned()).ok()?,
        provider: CliProviderChoice::Codex,
        model: None,
        worker_mode: CliExecutionMode::WorkspaceWrite,
        env_passthrough: symbiote::CliEnvPassthrough::empty(),
        catalog: CatalogMode::None,
        filter: PlanFilterMode::Runnable,
        capacity: PlanCapacity::Explicit(Capacity::const_new::<1>()),
        max_ticks: MaxTicks::const_new::<64>(),
        poll_ms: PollIntervalMs::const_new::<1>(),
        max_blocked_polls: MaxBlockedPolls::const_new::<500>(),
        execution_mode: ExecutionMode::Execute,
        state_dir: Some(state_dir),
        resume: ResumeMode::Fresh,
        task_timeout: None,
        liveness_timeout_secs: None,
        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
        gate_config: None,
        format: OutputFormat::Json,
    })
}

/// Run the plan with a worker whose runs take `delay` in addition to their `git` commands.
fn run_app_36_plan(
    fx: &App36Fixture,
    opts: &RunPlanOptions,
    delay: std::time::Duration,
) -> Result<PlanExecutionOutput, AppError> {
    let (spawner, sleep) = worker_wait::tracked_threaded_spawner(GitCommittingWorkerRunner {
        commit_repo: fx.repo.clone(),
        delay,
    });
    execute_plan_with_spawner_and_clock(opts, spawner, Arc::new(ManualClock::new()), sleep, |_| {})
}

/// On a busy machine the `git` commands of the worker of `app_36` are this slow.
#[test]
fn app_36_run_waits_for_a_slow_worker() {
    let result = setup_app_36_fixture("slow-worker").and_then(|fx| {
        let opts = app_36_options(&fx)?;
        let result = run_app_36_plan(&fx, &opts, std::time::Duration::from_secs(2));
        // The worker thread can still use the directory, so ignore a failed removal.
        drop(fs::remove_dir_all(&fx.dir));
        Some(result)
    });
    assert!(result.is_some(), "the fixture was not set up");
    assert!(
        !matches!(result, Some(Err(AppError::JobsInDoubt(_)))),
        "the run stopped while its worker was running: {result:?}"
    );
    assert!(
        matches!(result, Some(Ok(PlanExecutionOutput::Executed(_)))),
        "the run failed: {result:?}"
    );
}

/// Bound to `spec/features/app.feature` (`@APP-36`).
#[test]
fn app_36_run_plan_records_git_worktree_start_and_end_commits_and_status_detects_tampering() {
    let checked = (|| -> Option<()> {
        let fx = setup_app_36_fixture("worktree-commits")?;
        let state_dir = StateDirPath::try_new(fx.state_path.to_str()?.to_owned()).ok()?;
        let opts = app_36_options(&fx)?;
        let out = run_app_36_plan(&fx, &opts, std::time::Duration::ZERO);
        assert!(
            matches!(out, Ok(PlanExecutionOutput::Executed(_))),
            "app_36 plan run failed: {out:?}"
        );

        let end_oid = run_git_checked(&fx.repo, &["rev-parse", "HEAD"])?;
        assert_ne!(fx.start_oid, end_oid);
        assert_eq!(symbiote::probe_git_head_oid(&fx.repo)?.as_str(), end_oid);
        assert_eq!(symbiote::probe_git_head_oid(&fx.linked_wt)?.as_str(), fx.linked_start_oid);

        let status = inspect_session_status(&state_dir).ok()?;
        assert_eq!(status.disposition, StatusDisposition::Completed);
        let json_val: Value =
            serde_json::from_str(&symbiote::format_session_status(&status, OutputFormat::Json))
                .ok()?;
        let text = symbiote::format_session_status(&status, OutputFormat::Text);

        let commit_job = &json_val["jobs"][0]["worktree_commits"];
        assert_eq!(commit_job["status"], json!("available"));
        assert_eq!(commit_job["start_commit"], json!(fx.start_oid));
        assert_eq!(commit_job["end_commit"], json!(end_oid));
        assert_eq!(commit_job["change"], json!("changed"));
        let commit_digest = commit_job["artifact_digest"].as_str()?.to_owned();

        let clean_job = &json_val["jobs"][1]["worktree_commits"];
        assert_eq!(clean_job["status"], json!("available"));
        assert_eq!(clean_job["start_commit"], json!(fx.linked_start_oid));
        assert_eq!(clean_job["end_commit"], json!(fx.linked_start_oid));
        assert_eq!(clean_job["change"], json!("unchanged"));

        assert!(text.contains(&format!("worktree_start_commit={}", fx.start_oid)));
        assert!(text.contains(&format!("worktree_end_commit={end_oid}")));
        assert!(text.contains("worktree_change=changed"));
        assert!(text.contains("worktree_change=unchanged"));

        let artifact_path = fx.state_path.join("artifacts").join(&commit_digest);
        fs::remove_file(&artifact_path).ok()?;
        let missing_status = inspect_session_status(&state_dir).ok()?;
        assert_eq!(missing_status.disposition, StatusDisposition::Corrupt);
        let missing_json: Value = serde_json::from_str(&symbiote::format_session_status(
            &missing_status,
            OutputFormat::Json,
        ))
        .ok()?;
        assert_eq!(missing_json["jobs"][0]["worktree_commits"]["status"], json!("durably_missing"));

        fs::write(&artifact_path, b"tampered-worktree-span").ok()?;
        let tampered_status = inspect_session_status(&state_dir).ok()?;
        assert_eq!(tampered_status.disposition, StatusDisposition::Corrupt);
        let tampered_json: Value = serde_json::from_str(&symbiote::format_session_status(
            &tampered_status,
            OutputFormat::Json,
        ))
        .ok()?;
        assert_eq!(tampered_json["jobs"][0]["worktree_commits"]["status"], json!("invalid"));
        let resume_opts = RunPlanOptions { resume: ResumeMode::Resume, ..opts };
        assert_status_corrupt_and_resume_refuses(&state_dir, &resume_opts, "worktree commit")?;

        drop(fs::remove_dir_all(&fx.dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct App37SeedWorker {
    reports: VecDeque<WorkerReport<String>>,
}

impl WorkerPort<String> for App37SeedWorker {
    fn producer_provenance(
        &self,
        _job: &DispatchedJob<String>,
    ) -> symbiote_runtime::ProducerProvenance {
        symbiote_runtime::ProducerProvenance::Synthetic
    }

    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.reports.push_back(WorkerReport::Started { job: job.job_id });
        if job.job_id == JobId::const_new::<1>() {
            self.reports.push_back(WorkerReport::Succeeded {
                job: job.job_id,
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec!["forked".to_owned()],
                expansion: None,
            });
        }
        Ok(())
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.reports.pop_front()
    }

    stateless_app_scenario_worker_port_boilerplate!();
}

fn seed_app_37_in_doubt_session(state_dir: &Path) -> Option<()> {
    let wf = symbiote_atlas::fan_out_join(
        CapabilityId::const_new::<1000>(),
        vec![CapabilityId::const_new::<1001>(), CapabilityId::const_new::<1002>()],
        CapabilityId::const_new::<1003>(),
    )
    .ok()?;
    fs::write(
        state_dir.join("plan_bindings.json"),
        r#"{"format_version":2,"filter":"runnable","capacity":2,"bindings":[]}"#,
    )
    .ok()?;
    let persistence = symbiote_runtime::SessionPersistence::open(state_dir).ok()?;
    let (store, ctx_log, ctxs) = persistence.open_session_logs::<String>().ok()?;
    let mut coord = symbiote_runtime::Coordinator::with_context_sink(
        store,
        symbiote_atlas::InMemoryPatternCatalog::new(),
        App37SeedWorker { reports: VecDeque::new() },
        symbiote_runtime::DeterministicEnv::new(),
        symbiote_scheduler::SchedulerPolicy::new(
            Capacity::const_new::<2>(),
            symbiote_scheduler::CausalFifoRanker,
        ),
        ctxs,
        ctx_log,
    );
    drop(
        coord
            .start_session(
                symbiote_kernel::SessionId::const_new::<1>(),
                wf,
                symbiote_context::Context::try_new(vec!["goal:app-37".to_owned()]).ok()?,
                GuardTag::const_new::<1>(),
            )
            .ok()?,
    );
    for _ in 0..10 {
        drop(coord.tick().ok()?);
    }
    let j2 = JobId::const_new::<2>();
    let j3 = JobId::const_new::<3>();
    assert_eq!(coord.view().job(j2)?.phase(), JobPhase::Running);
    assert_eq!(coord.view().job(j3)?.phase(), JobPhase::Running);
    drop(coord.request_cancel(j3).ok()?);
    drop(coord.mark_in_doubt(j2).ok()?);
    drop(coord.mark_in_doubt(j3).ok()?);
    Some(())
}

/// Bound to `spec/features/app.feature` (`@APP-37`).
#[test]
fn app_37_reconcile_persists_operator_rationale_across_cli_exit_and_status_detects_tampering() {
    let checked = (|| -> Option<()> {
        let dir = std::env::temp_dir()
            .join(format!("symbiote-app-37-reconcile-rationale-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).ok()?;
        seed_app_37_in_doubt_session(&dir)?;

        let bin = env!("CARGO_BIN_EXE_sym");
        let dir_str = dir.to_str()?;
        let retry_rationale = "operator verified external worker process exited cleanly";
        let cancel_rationale = "operator confirmed cancelled subprocess terminated";

        let rec_retry = Command::new(bin)
            .args([
                "reconcile",
                "--state-dir",
                dir_str,
                "--job",
                "2",
                "--evidence",
                retry_rationale,
                "--json",
            ])
            .output()
            .ok()?;
        assert_eq!(rec_retry.status.code(), Some(0));

        let rec_cancel = Command::new(bin)
            .args([
                "reconcile",
                "--state-dir",
                dir_str,
                "--job",
                "3",
                "--evidence",
                cancel_rationale,
                "--json",
            ])
            .output()
            .ok()?;
        assert_eq!(rec_cancel.status.code(), Some(0));

        let status_json_out =
            Command::new(bin).args(["status", dir_str, "--json"]).output().ok()?;
        assert_eq!(status_json_out.status.code(), Some(0));
        let status_val: Value = serde_json::from_slice(&status_json_out.stdout).ok()?;
        assert_eq!(status_val["disposition"], json!("active"));

        let jobs = status_val["jobs"].as_array()?;
        let retried_job = jobs.iter().find(|j| j["job_id"] == json!(2))?;
        let cancelled_job = jobs.iter().find(|j| j["job_id"] == json!(3))?;
        assert_eq!(retried_job["reconciliations"][0]["status"], json!("available"));
        assert!(retried_job["reconciliations"][0]["witness_id"].as_u64().is_some_and(|w| w > 0));
        assert_eq!(retried_job["reconciliations"][0]["rationale"], json!(retry_rationale));
        let retry_digest =
            retried_job["reconciliations"][0]["artifact_digest"].as_str()?.to_owned();

        assert_eq!(cancelled_job["reconciliations"][0]["status"], json!("available"));
        assert!(cancelled_job["reconciliations"][0]["witness_id"].is_null());
        assert_eq!(cancelled_job["reconciliations"][0]["rationale"], json!(cancel_rationale));

        let status_text_out = Command::new(bin).args(["status", dir_str]).output().ok()?;
        assert_eq!(status_text_out.status.code(), Some(0));
        let status_text = String::from_utf8(status_text_out.stdout).ok()?;
        assert!(status_text.contains(retry_rationale));
        assert!(status_text.contains(cancel_rationale));

        let artifact_path = dir.join("artifacts").join(&retry_digest);
        fs::write(&artifact_path, b"tampered-rationale").ok()?;
        let tampered_out = Command::new(bin).args(["status", dir_str, "--json"]).output().ok()?;
        assert_eq!(tampered_out.status.code(), Some(0));
        let tampered_val: Value = serde_json::from_slice(&tampered_out.stdout).ok()?;
        assert_eq!(tampered_val["disposition"], json!("corrupt"));
        let tampered_job2 =
            tampered_val["jobs"].as_array()?.iter().find(|j| j["job_id"] == json!(2))?;
        assert_eq!(tampered_job2["reconciliations"][0]["status"], json!("invalid"));

        fs::remove_file(&artifact_path).ok()?;
        let missing_out = Command::new(bin).args(["status", dir_str, "--json"]).output().ok()?;
        assert_eq!(missing_out.status.code(), Some(0));
        let missing_val: Value = serde_json::from_slice(&missing_out.stdout).ok()?;
        assert_eq!(missing_val["disposition"], json!("corrupt"));
        let missing_job2 =
            missing_val["jobs"].as_array()?.iter().find(|j| j["job_id"] == json!(2))?;
        assert_eq!(missing_job2["reconciliations"][0]["status"], json!("durably_missing"));

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/app.feature` (`@APP-37`).
#[test]
fn app_37_resume_refuses_damaged_reconciliation_rationale_without_writing() {
    let checked = (|| -> Option<()> {
        let (_tmp, state_path, state_dir, fresh_opts) = setup_app_29_two_step_session()?;
        simulate_mid_flight_crash(&state_dir, Capacity::const_new::<1>(), true, 3)?;
        drop(
            symbiote::reconcile_session_jobs(&symbiote::ReconcileOptions {
                state_dir: state_dir.clone(),
                target: symbiote::ReconcileTarget::All,
                evidence: symbiote::ReconcileEvidence::try_new("worker exited".to_owned()).ok()?,
                format: OutputFormat::Json,
            })
            .ok()?,
        );
        let status = inspect_session_status(&state_dir).ok()?;
        assert_eq!(status.disposition, StatusDisposition::Active);
        let digest = status.jobs.iter().find_map(|job| match job.reconciliations.first()? {
            symbiote::ReconcileRationaleProvenance::Resolved { artifact_digest, .. } => {
                Some(artifact_digest.clone())
            }
            symbiote::ReconcileRationaleProvenance::Unavailable { .. } => None,
        })?;
        let path =
            state_path.join(symbiote_runtime::ARTIFACTS_DIR_NAME).join(digest.storage_file_name());
        let original = fs::read(&path).ok()?;
        let resume_opts = RunPlanOptions {
            resume: ResumeMode::Resume,
            max_ticks: MaxTicks::const_new::<64>(),
            ..fresh_opts
        };

        fs::write(&path, b"tampered").ok()?;
        assert_status_corrupt_and_resume_refuses(
            &state_dir,
            &resume_opts,
            "reconciliation rationale",
        )?;
        fs::write(&path, &original).ok()?;
        assert_resume_completes_second_step(&resume_opts);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/app.feature` (`@APP-38`).
///
/// Single `sym run` reports its process containment tier before returning
/// configuration errors.
#[test]
fn app_38_single_run_reports_containment_before_a_configuration_error() {
    let out = Command::new(env!("CARGO_BIN_EXE_sym"))
        .env_remove("OPENRESPONSES_BASE_URL")
        .env_remove("OPENAI_BASE_URL")
        .args(["run", "--provider", "openresponses", "--goal", "probe"])
        .output();
    let checked = out.ok().and_then(|out| {
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(stderr.contains("OPENRESPONSES_BASE_URL"), "{stderr}");
        let first: Value = serde_json::from_str(stderr.lines().next()?).ok()?;
        assert_eq!(first["event"], json!("process_containment"));
        Some(())
    });
    assert_eq!(checked, Some(()));
}

/// After cancellation, a worker descendant that started its own session is
/// either dead or the run disclosed upfront that such a descendant can survive.
#[cfg(unix)]
fn assert_setsid_descendant_stopped_or_disclosed(
    ndjson_values: &[Value],
    session_pid_file: &std::path::Path,
) -> Option<()> {
    let pid = fs::read_to_string(session_pid_file).ok()?;
    // A probe that cannot run counts as alive, so it can never hide a survivor.
    let is_alive = || {
        Command::new("/bin/kill")
            .args(["-0", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .map_or(true, |status| status.success())
    };
    // A killed orphan stays visible to `kill -0` until init reaps it.
    for _ in 0..50 {
        if !is_alive() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let survived = is_alive();
    let disclosed = ndjson_values.first().is_some_and(|val| {
        val["format_version"] == json!(1)
            && val["event"] == json!("process_containment")
            && val["containment_tier"] == json!("process_group_only")
            && val["diagnostic"].as_str().is_some_and(|text| text.contains("can keep running"))
    });
    assert!(
        !survived || disclosed,
        "a setsid descendant survived cancel and sym did not disclose the containment limit"
    );
    Some(())
}

#[cfg(unix)]
fn assert_app_38_sigterm_drains_live_sym_process(dir: &std::path::Path) -> Option<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let bin_dir = dir.join("fake-bin");
    let cache_dir = dir.join("shared-target");
    let state_dir = dir.join("state");
    fs::create_dir_all(&bin_dir).ok()?;
    fs::create_dir_all(&cache_dir).ok()?;

    let pid_file = dir.join("worker.pid");
    let env_file = dir.join("worker.env");
    let session_pid_file = dir.join("session.pid");
    // The descendant exits by itself once the scenario directory is gone.
    let fake_agy = bin_dir.join("agy");
    let script = format!(
        "#!/bin/sh\nf='{}'\nperl -MPOSIX -e 'POSIX::setsid() > 0 or die; open(F, \">\", \"$ARGV[0].tmp\") or die; print F $$; close F; rename(\"$ARGV[0].tmp\", $ARGV[0]); for (1..3000) {{ last unless -e $ARGV[0]; select undef, undef, undef, 0.01 }}' \"$f\" </dev/null >/dev/null 2>&1 &\nn=0; while [ ! -f \"$f\" ] && [ $n -lt 400 ]; do sleep 0.01; n=$((n+1)); done\nprintf '%s' \"${{CARGO_TARGET_DIR:-}}\" > \"{}\"\nprintf 'working\\n' >&2\nprintf '%s' \"$$\" > \"{}\"\nsleep 30\n",
        session_pid_file.display(),
        env_file.display(),
        pid_file.display()
    );
    fs::write(&fake_agy, script).ok()?;
    fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o755)).ok()?;

    let plan_file = dir.join("plan.yaml");
    fs::write(
        &plan_file,
        "tasks:\n  - id: T-1\n    title: Interruptible task\n    status: pending\n  - id: T-2\n    title: Second queued task\n    status: pending\n    depends_on:\n      - T-1\n",
    )
    .ok()?;

    let orig_path = std::env::var_os("PATH").unwrap_or_default();
    let mut joined_path = std::ffi::OsString::from(bin_dir.as_os_str());
    joined_path.push(":");
    joined_path.push(orig_path);

    let sym_bin = env!("CARGO_BIN_EXE_sym");
    let child = Command::new(sym_bin)
        .env("PATH", joined_path)
        .args([
            "run-plan",
            plan_file.to_str()?,
            "--provider",
            "agy",
            "--state-dir",
            state_dir.to_str()?,
            "--liveness-timeout-secs",
            "60",
            "--build-cache",
            &format!("target-dir:{}", cache_dir.display()),
            "--poll-ms",
            "20",
            "--json",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;

    // Wait up to 5 seconds for the fake agy worker to start and write its PID.
    let mut worker_pid = String::new();
    for _ in 0..200 {
        if let Ok(raw) = fs::read_to_string(&pid_file)
            && !raw.trim().is_empty()
        {
            raw.trim().clone_into(&mut worker_pid);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(!worker_pid.is_empty(), "worker script did not start in time");
    // Give one brief poll tick so active telemetry observes stderr bytes before SIGTERM.
    std::thread::sleep(std::time::Duration::from_millis(60));
    let observed_target_dir = fs::read_to_string(&env_file).ok()?;
    assert_eq!(observed_target_dir, cache_dir.to_str()?);

    let sym_pid = child.id().to_string();
    let kill_status = Command::new("/bin/kill").args(["-TERM", &sym_pid]).status().ok()?;
    assert!(kill_status.success());

    let output = child.wait_with_output().ok()?;
    assert_eq!(output.status.code(), Some(i32::from(symbiote::EXIT_CODE_INTERRUPTED)));

    let stderr_text = String::from_utf8(output.stderr).ok()?;
    let ndjson_values: Vec<Value> =
        stderr_text.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).collect();
    assert!(ndjson_values.iter().any(|val| {
        val["format_version"] == json!(1) && val["event"] == json!("worker_telemetry")
    }));
    assert_setsid_descendant_stopped_or_disclosed(&ndjson_values, &session_pid_file)?;
    assert!(ndjson_values.iter().any(|val| {
        val["format_version"] == json!(1)
            && val["event"] == json!("steering_applied")
            && val["steering_state"] == json!("running")
    }));
    assert!(ndjson_values.iter().any(|val| {
        val["format_version"] == json!(1)
            && val["event"] == json!("interrupted")
            && val["resumability"] == json!("resumable")
    }));

    // Verify child worker process is terminated and not left orphaned.
    let alive_check = Command::new("/bin/kill")
        .args(["-0", &worker_pid])
        .stderr(std::process::Stdio::null())
        .status()
        .ok()?;
    assert!(!alive_check.success(), "child worker process remained alive after SIGTERM");
    Some(())
}

/// Bound to `spec/features/app.feature` (`@APP-38`).
#[test]
fn app_38_streaming_telemetry_and_interrupt_clean_drain() {
    let checked = (|| -> Option<()> {
        let dir = ScenarioTempDir::new("app-38-telemetry-interrupt").ok()?;

        // 1. Validate telemetry and steering NDJSON formatting with token_usage & cost_micros.
        let usage = symbiote_adapter_llm::TokenUsage::try_new(
            symbiote_adapter_llm::TokenCount::const_new::<800>(),
            symbiote_adapter_llm::TokenCount::const_new::<100>(),
            symbiote_adapter_llm::TokenCount::const_new::<250>(),
            symbiote_adapter_llm::TokenCount::const_new::<40>(),
        )
        .ok()?;
        let telemetry = symbiote::WorkerTelemetryEvent::from_worker_progress(
            symbiote_adapter_cli::WorkerProgressTelemetry {
                job_id: JobId::const_new::<3>(),
                elapsed_ms: 1_250,
                bytes_observed: 4_096,
                idle_ms: 50,
            },
        )
        .with_accounting(Some(usage), Some(symbiote_adapter_llm::CostMicros::const_new::<1_420>()));
        let telemetry_val: Value =
            serde_json::from_str(&symbiote::format_worker_telemetry_ndjson(&telemetry)).ok()?;
        assert_eq!(telemetry_val["format_version"], json!(1));
        assert_eq!(telemetry_val["event"], json!("worker_telemetry"));
        assert_eq!(telemetry_val["job_id"], json!(3));
        assert_eq!(telemetry_val["elapsed_ms"], json!(1_250));
        assert_eq!(telemetry_val["bytes_observed"], json!(4_096));
        assert_eq!(telemetry_val["token_usage"]["total_tokens"], json!(1_050));
        assert_eq!(telemetry_val["cost_micros"], json!(1_420));

        let guidance =
            symbiote_runtime::SteeringGuidance::try_new("run targeted unit tests first".to_owned())
                .ok()?;
        let steering_val: Value = serde_json::from_str(&symbiote::format_steering_applied_ndjson(
            symbiote_runtime::CoordinatorSteeringState::Running,
            1,
            Some(&guidance),
        ))
        .ok()?;
        assert_eq!(steering_val["format_version"], json!(1));
        assert_eq!(steering_val["event"], json!("steering_applied"));
        assert_eq!(steering_val["steering_state"], json!("running"));
        assert_eq!(steering_val["guidance"], json!("run targeted unit tests first"));

        // 2. Verify live sym run-plan process handles SIGTERM cleanly with exit 130.
        #[cfg(unix)]
        assert_app_38_sigterm_drains_live_sym_process(&dir.0)?;

        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct PromptCaptureHandle(Option<symbiote_adapter_cli::ProcessOutput>);

impl symbiote_adapter_cli::SpawnedProcess for PromptCaptureHandle {
    fn try_wait(
        &mut self,
    ) -> Result<Option<symbiote_adapter_cli::ProcessOutput>, symbiote_adapter_cli::ProcessError>
    {
        Ok(self.0.take())
    }

    fn kill(&mut self) -> Result<(), symbiote_adapter_cli::ProcessError> {
        Ok(())
    }
}

#[derive(Clone)]
struct PromptCaptureSpawner {
    prompts: Arc<Mutex<Vec<String>>>,
}

impl symbiote_adapter_cli::ProcessSpawner for PromptCaptureSpawner {
    type Handle = PromptCaptureHandle;

    fn spawn(
        &mut self,
        spec: &symbiote_adapter_cli::CommandSpec,
    ) -> Result<Self::Handle, symbiote_adapter_cli::ProcessError> {
        let prompt = format!("{}\n{}", spec.args.as_slice().join(" "), spec.stdin.as_str());
        if let Ok(mut guard) = self.prompts.lock() {
            guard.push(prompt);
        }
        let body = json!({
            "outcome": 1,
            "context_delta": ["completed-step"],
            "expansion": null
        });
        let stdout = json!({
            "status": "SUCCESS",
            "conversation_id": "conv-steering",
            "structured_output": body
        })
        .to_string();
        Ok(PromptCaptureHandle(Some(symbiote_adapter_cli::ProcessOutput::new(
            symbiote_adapter_cli::ProcessExit::SUCCESS,
            stdout,
            String::new(),
        ))))
    }
}

fn mutate_durable_steering(
    state_dir: &StateDirPath,
    capacity: Capacity,
    mutate: impl FnOnce(
        &mut symbiote_runtime::Coordinator<
            String,
            symbiote_runtime::FileEventLogStore,
            symbiote_atlas::InMemoryPatternCatalog<CapabilityId, GuardTag>,
            ScriptedCrashWorker,
            symbiote_runtime::DeterministicEnv,
            symbiote_scheduler::CausalFifoRanker,
            symbiote_runtime::FileContextLog<String>,
        >,
    ) -> Option<()>,
) -> Option<()> {
    let persistence = symbiote_runtime::SessionPersistence::open(state_dir.as_str()).ok()?;
    let store = persistence.open_event_log().ok()?;
    let (context_log, contexts) = persistence.open_context_log::<String>().ok()?;
    let mut coord = symbiote_runtime::Coordinator::recover_with_context_sink(
        store,
        symbiote_atlas::InMemoryPatternCatalog::new(),
        ScriptedCrashWorker {
            emit_started_on_dispatch: false,
            reports: std::collections::VecDeque::new(),
        },
        symbiote_runtime::DeterministicEnv::new(),
        symbiote_scheduler::SchedulerPolicy::new(capacity, symbiote_scheduler::CausalFifoRanker),
        contexts,
        context_log,
    )
    .ok()?;
    mutate(&mut coord)?;
    Some(())
}

fn build_app_39_base_options(
    plan_path: PlanPath,
    state_dir: StateDirPath,
    cap: Capacity,
) -> RunPlanOptions {
    RunPlanOptions {
        plan_path,
        provider: CliProviderChoice::Agy,
        worker_mode: CliExecutionMode::ReadOnly,
        env_passthrough: symbiote::CliEnvPassthrough::empty(),
        model: None,
        capacity: PlanCapacity::Explicit(cap),
        filter: PlanFilterMode::Runnable,
        catalog: CatalogMode::None,
        state_dir: Some(state_dir),
        resume: ResumeMode::Fresh,
        execution_mode: ExecutionMode::Execute,
        max_ticks: MaxTicks::const_new::<5>(),
        poll_ms: PollIntervalMs::const_new::<1>(),
        max_blocked_polls: MaxBlockedPolls::const_new::<32>(),
        task_timeout: None,
        liveness_timeout_secs: None,
        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
        gate_config: None,
        format: OutputFormat::Json,
    }
}

/// Bound to `spec/features/app.feature` (`@APP-39`).
#[test]
fn app_39_run_plan_resume_preserves_durable_paused_state_and_queued_steering_guidance() {
    let checked = (|| -> Option<()> {
        let tmp = ScenarioTempDir::new("app-39-durable-steering-resume").ok()?;
        let plan_file = tmp.0.join("two_step.yaml");
        fs::write(
            &plan_file,
            "tasks:\n  - id: T-1\n    title: First step\n    status: pending\n  - id: T-2\n    title: Second step\n    status: pending\n    depends_on:\n      - T-1\n",
        )
        .ok()?;
        let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;
        let state_dir = StateDirPath::from_str(tmp.0.join("state").to_str()?).ok()?;
        let cap = Capacity::const_new::<1>();

        // 1. Run until T-1 completes and hits tick budget before T-2 submits.
        let part1_prompts = Arc::new(Mutex::new(Vec::new()));
        let base_opts = build_app_39_base_options(plan_path, state_dir.clone(), cap);
        let part1 = execute_plan_with_spawner(
            &base_opts,
            PromptCaptureSpawner { prompts: Arc::clone(&part1_prompts) },
            |_| {},
            |_| {},
        );
        assert_eq!(
            part1,
            Err(AppError::TickBudgetExceeded {
                limit: MaxTicks::const_new::<5>(),
                resumability: symbiote::BudgetStopResumability::Resumable,
            })
        );
        assert_eq!(part1_prompts.lock().ok()?.len(), 1);

        // 2. Durably pause admissions and queue two FIFO steering guidance entries on disk.
        let g1 =
            symbiote_runtime::SteeringGuidance::try_new("keep diff surgical".to_owned()).ok()?;
        let g2 = symbiote_runtime::SteeringGuidance::try_new("verify replay".to_owned()).ok()?;
        mutate_durable_steering(&state_dir, cap, |coord| {
            drop(coord.pause_admissions().ok()?);
            drop(coord.inject_guidance(g1.clone()).ok()?);
            drop(coord.inject_guidance(g2.clone()).ok()?);
            Some(())
        })?;

        // 3. run-plan --resume MUST stay paused (no fail-open dispatch of T-2) and keep guidance.
        let paused_prompts = Arc::new(Mutex::new(Vec::new()));
        let paused_resume_opts = RunPlanOptions {
            resume: ResumeMode::Resume,
            max_ticks: MaxTicks::const_new::<32>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<3>(),
            ..base_opts.clone()
        };
        let paused_res = execute_plan_with_spawner(
            &paused_resume_opts,
            PromptCaptureSpawner { prompts: Arc::clone(&paused_prompts) },
            |_| {},
            |_| {},
        );
        assert_eq!(
            paused_res,
            Err(AppError::BlockedPollBudgetExceeded {
                limit: MaxBlockedPolls::const_new::<3>(),
                resumability: symbiote::BudgetStopResumability::Resumable,
            })
        );
        assert_eq!(paused_prompts.lock().ok()?.len(), 0);

        // 4. Explicitly resume admissions; run-plan --resume delivers both FIFO guidance entries to T-2 and completes.
        mutate_durable_steering(&state_dir, cap, |coord| {
            assert_eq!(coord.steering_state(), symbiote_runtime::CoordinatorSteeringState::Paused);
            assert_eq!(coord.pending_guidance(), &[g1.clone(), g2.clone()]);
            drop(coord.resume_admissions().ok()?);
            Some(())
        })?;
        let resumed_prompts = Arc::new(Mutex::new(Vec::new()));
        let resumed_opts = RunPlanOptions {
            resume: ResumeMode::Resume,
            max_ticks: MaxTicks::const_new::<32>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<64>(),
            ..base_opts
        };
        let done = execute_plan_with_spawner(
            &resumed_opts,
            PromptCaptureSpawner { prompts: Arc::clone(&resumed_prompts) },
            |_| {},
            |_| {},
        )
        .ok()?;
        assert!(matches!(done, PlanExecutionOutput::Executed(_)));
        let prompts = resumed_prompts.lock().ok()?;
        assert_eq!(prompts.len(), 1);
        let p_first = prompts[0].find("keep diff surgical")?;
        let p_second = prompts[0].find("verify replay")?;
        assert!(p_first < p_second);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

// @APP-41
#[test]
fn app_41_multi_session_status_and_reconcile_report_and_isolate_concurrent_sessions() {
    use symbiote_atlas::{InMemoryPatternCatalog, sequence};
    use symbiote_context::Context;
    use symbiote_kernel::{CapabilityId, JobId, SessionId, SessionStatus};
    use symbiote_petri::GuardTag;
    use symbiote_runtime::{
        Coordinator, DeterministicEnv, FileContextLog, FileEventLogStore, TickKind,
    };
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

    let checked = (|| -> Option<()> {
        let dir_path = std::env::temp_dir()
            .join(format!("symbiote-app-41-multi-session-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir_path));
        fs::create_dir_all(&dir_path).ok()?;
        fs::write(
            dir_path.join("plan_bindings.json"),
            r#"{"format_version":2,"filter":"runnable","capacity":2,"bindings":[]}"#,
        )
        .ok()?;
        let state_dir = StateDirPath::from_str(&dir_path.to_string_lossy()).ok()?;
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let s1 = SessionId::const_new::<1>();
        let s2 = SessionId::const_new::<2>();

        {
            let store = FileEventLogStore::open(&dir_path).ok()?;
            let (ctx_log, ctxs) = FileContextLog::<String>::open(&dir_path).ok()?;
            let mut coord = Coordinator::with_context_sink(
                store,
                InMemoryPatternCatalog::new(),
                App37SeedWorker { reports: VecDeque::new() },
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ctxs,
                ctx_log,
            );
            drop(
                coord
                    .start_session(
                        s1,
                        wf.clone(),
                        Context::try_new(vec!["s1".to_owned()]).ok()?,
                        tag,
                    )
                    .ok()?,
            );
            drop(
                coord
                    .start_session(s2, wf, Context::try_new(vec!["s2".to_owned()]).ok()?, tag)
                    .ok()?,
            );
            // Create both jobs, submit j1 (App37SeedWorker queues Started+Succeeded for j1),
            // process j1 Started+Succeeded, submit j2 (queues Started for j2), process j2 Started.
            for _ in 0..7 {
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            let j2 = JobId::const_new::<2>();
            let s1_head = coord
                .contexts()
                .get(coord.view().session_head(s1)?)?
                .extend(&["s1-final".to_owned()])
                .ok()?;
            drop(coord.update_session_context(s1, s1_head).ok()?);
            drop(coord.complete_session(s1).ok()?);
            drop(coord.mark_in_doubt(j2).ok()?);
        }

        // Inspect multi-session status in both Text and JSON.
        let status = inspect_session_status(&state_dir).ok()?;
        assert_eq!(status.sessions.len(), 2);
        assert_eq!(status.sessions[0].session_id, s1);
        assert_eq!(status.sessions[0].status, SessionStatus::Completed);
        assert_eq!(status.sessions[1].session_id, s2);
        assert_eq!(status.sessions[1].status, SessionStatus::Active);

        let text = symbiote::format_session_status(&status, OutputFormat::Text);
        assert!(text.contains("sessions:"));
        assert!(text.contains("session=1 status=completed"));
        assert!(text.contains("session=2 status=active"));

        let json_str = symbiote::format_session_status(&status, OutputFormat::Json);
        let parsed: serde_json::Value = serde_json::from_str(&json_str).ok()?;
        assert_eq!(parsed["sessions"].as_array().map(Vec::len), Some(2));
        assert_eq!(parsed["sessions"][0]["session_id"], 1);
        assert_eq!(parsed["sessions"][0]["status"], "completed");
        assert_eq!(parsed["sessions"][1]["session_id"], 2);
        assert_eq!(parsed["sessions"][1]["status"], "active");

        // Reconcile s2's InDoubt job cleanly without disturbing s1.
        let evidence =
            symbiote::ReconcileEvidence::try_new("operator confirmed s2 retry safe".to_owned())
                .ok()?;
        let reconciled = symbiote::reconcile_session_jobs(&symbiote::ReconcileOptions {
            state_dir: state_dir.clone(),
            target: symbiote::ReconcileTarget::All,
            evidence,
            format: OutputFormat::Json,
        })
        .ok()?;
        assert_eq!(reconciled.reconciled_jobs.len(), 1);
        assert_eq!(reconciled.reconciled_jobs[0].original_job, JobId::const_new::<2>());
        assert_eq!(reconciled.remaining_in_doubt.as_usize(), 0);
        drop(fs::remove_dir_all(&dir_path));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/babl.feature` (`@BABL-10`).
#[test]
fn babl_10_run_plan_telemetry_emitter_records_excursions_parse_rejections_and_retry_episodes() {
    let checked = (|| -> Option<()> {
        let dir = std::env::temp_dir().join(format!("symbiote-app-babl-10-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        let log_path = dir.join(symbiote_runtime::BABL_SIGNAL_LOG_FILE_NAME);
        let oid =
            symbiote_runtime::resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567"))?;
        let budget = symbiote::TelemetryBudget {
            max_latency_ms: symbiote::LatencyBudgetMs::const_new::<100>(),
            max_total_tokens: symbiote::TokenBudgetLimit::const_new::<1_000>(),
            max_cost_micros: symbiote::CostBudgetMicros::const_new::<5_000>(),
        };
        let clock = ManualClock::new();
        let mut emitter = symbiote::open_durable_telemetry_emitter(&log_path, oid, budget).ok()?;

        // 1. Latency excursion measured deterministically via injected ManualClock.
        let j1 = JobId::const_new::<1>();
        emitter.observe_fact_with_clock(
            &clock,
            &symbiote_kernel::Fact::JobSubmitted {
                job: j1,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
                consumed_guidance_count: None,
                causes: vec![],
            },
            None,
            None,
        );
        let _ = clock.advance(core::time::Duration::from_millis(250));
        emitter.observe_fact_with_clock(
            &clock,
            &symbiote_kernel::Fact::JobSucceeded {
                job: j1,
                outcome: GuardTag::const_new::<1>(),
                output_context_id: symbiote_context::ContextId::const_new::<1>(),
                proposed_expansion: None,
                causes: vec![],
            },
            None,
            None,
        );

        // 2. Token / cost excursion.
        let usage = symbiote_adapter_llm::TokenUsage::try_new(
            symbiote_adapter_llm::TokenCount::const_new::<800>(),
            symbiote_adapter_llm::TokenCount::const_new::<0>(),
            symbiote_adapter_llm::TokenCount::const_new::<400>(),
            symbiote_adapter_llm::TokenCount::const_new::<0>(),
        )
        .ok()?;
        emitter.observe_job_telemetry(symbiote::worker_telemetry_to_sample(
            &symbiote::WorkerTelemetryEvent {
                job_id: j1,
                elapsed_ms: 20,
                bytes_observed: 0,
                token_usage: Some(usage),
                cost_micros: Some(symbiote_adapter_llm::CostMicros::const_new::<9_000>()),
            },
        ));

        // 3. Provider parse rejection.
        let diag = symbiote_adapter_cli::CliFailureDiagnostic::try_new(
            symbiote_adapter_cli::CliFailureClass::MalformedOutput,
            None,
            None,
        )
        .ok()?;
        emitter.observe_fact_with_clock(
            &clock,
            &symbiote_kernel::Fact::JobFailed {
                job: JobId::const_new::<2>(),
                reason: FailureKind::ValidationRejected,
                causes: vec![],
            },
            Some(&diag),
            None,
        );

        // 4. Retry / InDoubt episode.
        emitter.observe_fact_with_clock(
            &clock,
            &symbiote_kernel::Fact::JobInDoubt { job: JobId::const_new::<3>(), causes: vec![] },
            None,
            None,
        );
        drop(emitter);

        let replayed = symbiote_runtime::FileSignalLogStore::load_readonly(&log_path).ok()?;
        assert_eq!(replayed.len(), 4);
        for (idx, accepted) in replayed.accepted().iter().enumerate() {
            assert_eq!(usize::from(accepted.depth().as_u16()), idx);
            assert_eq!(accepted.payload().format_version(), symbiote_babl::FormatVersion::V1);
            assert_eq!(accepted.payload().source(), symbiote_babl::SignalSource::RunPlanTelemetry);
            assert_eq!(accepted.payload().status(), symbiote_babl::ClaimStatus::Observed);
            assert!(!accepted.payload().affected_crates().is_empty());
            assert!(!accepted.payload().linked_tags().is_empty());
        }
        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// Bound to `spec/features/babl.feature` (`@BABL-12`).
#[test]
fn babl_12_raw_telemetry_cannot_auto_accept_or_mutate_policy_without_human_ruling() {
    let checked = (|| -> Option<()> {
        let oid =
            symbiote_runtime::resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567"))?;
        let summary = symbiote_babl::SignalSummary::try_new(
            "automated telemetry cannot self-ratify policy".to_owned(),
        )
        .ok()?;
        let body = symbiote_babl::SignalBody::Observation(symbiote_babl::ObservationPayload {
            summary,
            target_layer: Some(symbiote_babl::PreventionLayer::BoundaryProof),
            witness: None,
        });

        for source in
            [symbiote_babl::SignalSource::SoftLimit, symbiote_babl::SignalSource::RunPlanTelemetry]
        {
            let attempt = symbiote_babl::SignalEvent::try_new(symbiote_babl::SignalEventParams {
                format_version: symbiote_babl::FormatVersion::V1,
                source,
                stratum: symbiote_babl::WorkStratum::L2,
                status: symbiote_babl::ClaimStatus::Accepted,
                commit_oid: oid.clone(),
                affected_crates: symbiote_babl::AffectedCrates::empty(),
                linked_tags: symbiote_babl::LinkedTags::empty(),
                causal_parents: symbiote_babl::CausalParents::empty(),
                body: body.clone(),
            });
            assert_eq!(
                attempt,
                Err(symbiote_babl::SignalEventError::UnauthorizedSourceStatus {
                    signal_source: source,
                    status: symbiote_babl::ClaimStatus::Accepted,
                })
            );
        }

        // Direct Observed -> Accepted transition is refused even when issued as HumanRuling.
        let mut emitter = symbiote::RunPlanTelemetryEmitter::in_memory(
            oid.clone(),
            symbiote::TelemetryBudget::default(),
        );
        emitter.observe_fact_at(
            symbiote_runtime::MonotonicInstant::from_millis(0),
            &symbiote_kernel::Fact::JobInDoubt { job: JobId::const_new::<1>(), causes: vec![] },
            None,
            None,
        );
        let mut log = emitter.signal_log().clone();
        let obs_id = log.accepted()[0].id();
        let ruling_id = symbiote_event_log::EventId::try_new(99, 1).ok()?;
        let rationale = symbiote_babl::RationaleText::try_new("skip proposal".to_owned()).ok()?;
        let direct_accept = symbiote_babl::SignalEvent::try_new(symbiote_babl::SignalEventParams {
            format_version: symbiote_babl::FormatVersion::V1,
            source: symbiote_babl::SignalSource::HumanRuling,
            stratum: symbiote_babl::WorkStratum::L4,
            status: symbiote_babl::ClaimStatus::Accepted,
            commit_oid: oid,
            affected_crates: symbiote_babl::AffectedCrates::empty(),
            linked_tags: symbiote_babl::LinkedTags::empty(),
            causal_parents: symbiote_babl::CausalParents::try_new(vec![obs_id]).ok()?,
            body: symbiote_babl::SignalBody::HumanRuling(symbiote_babl::HumanRulingPayload {
                target_event: obs_id,
                verdict: symbiote_babl::HumanVerdict::Accepted,
                rationale,
                trade_off: None,
                rule_transitions: None,
            }),
        })
        .ok()?;
        assert_eq!(
            log.admit(ruling_id, direct_accept),
            Err(symbiote_event_log::Refusal::DomainRejected(
                symbiote_babl::SignalAdmissionError::InvalidLifecycleTransition {
                    target: obs_id,
                    from: symbiote_babl::ClaimStatus::Observed,
                    to: symbiote_babl::ClaimStatus::Accepted,
                }
            ))
        );
        assert_eq!(log.len(), 1);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

mod proptests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2))]

        #[test]
        fn sym_and_symbiote_binaries_emit_identical_schema_and_progress_errors(
            goal in "[a-z0-9]{2,10}",
        ) {
            let sym_bin = env!("CARGO_BIN_EXE_sym");
            let alias_bin = env!("CARGO_BIN_EXE_symbiote");

            let schema_a = Command::new(sym_bin).arg("schema").output();
            let schema_b = Command::new(alias_bin).arg("schema").output();
            prop_assert!(schema_a.is_ok());
            prop_assert!(schema_b.is_ok());
            if let (Ok(out_a), Ok(out_b)) = (schema_a, schema_b) {
                prop_assert_eq!(out_a.status.code(), Some(0));
                prop_assert_eq!(out_b.status.code(), Some(0));
                prop_assert_eq!(&out_a.stdout, &out_b.stdout);
                let parsed = serde_json::from_slice::<Value>(&out_b.stdout);
                prop_assert!(parsed.is_ok());
            }

            let mut cmd_a = Command::new(sym_bin);
            cmd_a.env_clear();
            if let Ok(profile) = std::env::var("LLVM_PROFILE_FILE") {
                cmd_a.env("LLVM_PROFILE_FILE", profile);
            }
            let err_a = cmd_a
                .args(["run", "--provider", "openresponses", "--goal", &goal, "--json"])
                .output();
            let mut cmd_b = Command::new(alias_bin);
            cmd_b.env_clear();
            if let Ok(profile) = std::env::var("LLVM_PROFILE_FILE") {
                cmd_b.env("LLVM_PROFILE_FILE", profile);
            }
            let err_b = cmd_b
                .args(["run", "--provider", "openresponses", "--goal", &goal, "--json"])
                .output();
            prop_assert!(err_a.is_ok());
            prop_assert!(err_b.is_ok());
            if let (Ok(out_a), Ok(out_b)) = (err_a, err_b) {
                prop_assert_eq!(out_a.status.code(), Some(i32::from(symbiote::EXIT_CODE_FAILURE)));
                prop_assert_eq!(out_b.status.code(), Some(i32::from(symbiote::EXIT_CODE_FAILURE)));
                let stderr_a = String::from_utf8_lossy(&out_a.stderr);
                let stderr_b = String::from_utf8_lossy(&out_b.stderr);
                prop_assert!(stderr_a.contains("\"event\":\"process_containment\""));
                prop_assert!(stderr_b.contains("\"event\":\"process_containment\""));
                prop_assert!(stderr_a.contains("\"kind\": \"missing_config\""));
                prop_assert!(stderr_b.contains("\"kind\": \"missing_config\""));
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1))]

        #[test]
        fn sym_binary_handles_sigterm_interrupt_cleanly_with_progress_lines(
            slug in "[a-z0-9]{2,6}",
        ) {
            use std::os::unix::fs::PermissionsExt;

            let dir = ScenarioTempDir::new(&format!("prop-sigterm-{slug}"));
            prop_assert!(dir.is_ok());
            if let Ok(dir) = dir {
                let bin_dir = dir.0.join("bin");
                let work_dir = dir.0.join("work");
                let state_dir = dir.0.join("state");
                let pid_file = dir.0.join("worker.pid");
                let plan_file = dir.0.join("plan.yaml");
                prop_assert!(fs::create_dir_all(&bin_dir).is_ok());
                prop_assert!(fs::create_dir_all(&work_dir).is_ok());

                let fake_agy = bin_dir.join("agy");
                let script = format!(
                    "#!/bin/sh\necho $$ > \"{}\"\necho \"working\" 1>&2\nsleep 30\n",
                    pid_file.display()
                );
                prop_assert!(fs::write(&fake_agy, script).is_ok());
                let mut perms = fs::Permissions::from_mode(0o755);
                perms.set_mode(0o755);
                prop_assert!(fs::set_permissions(&fake_agy, perms).is_ok());

                let plan_yaml = format!(
                    "tasks:\n  - id: T-PROP-SIG\n    title: Interruptible task\n    status: pending\n    git_worktree_path: {}\n",
                    work_dir.display()
                );
                prop_assert!(fs::write(&plan_file, plan_yaml).is_ok());

                let orig_path = std::env::var_os("PATH").unwrap_or_default();
                let mut joined_path = std::ffi::OsString::from(bin_dir.as_os_str());
                joined_path.push(":");
                joined_path.push(orig_path);

                let child = Command::new(env!("CARGO_BIN_EXE_sym"))
                    .env("PATH", joined_path)
                    .args([
                        "run-plan",
                        &plan_file.to_string_lossy(),
                        "--provider",
                        "agy",
                        "--state-dir",
                        &state_dir.to_string_lossy(),
                        "--poll-ms",
                        "20",
                        "--json",
                    ])
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn();
                prop_assert!(child.is_ok());
                if let Ok(child) = child {
                    let mut worker_pid = String::new();
                    for _ in 0..200 {
                        if let Ok(raw) = fs::read_to_string(&pid_file)
                            && !raw.trim().is_empty()
                        {
                            raw.trim().clone_into(&mut worker_pid);
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    prop_assert!(!worker_pid.is_empty());
                    std::thread::sleep(std::time::Duration::from_millis(50));

                    let sym_pid = child.id().to_string();
                    let kill_res = Command::new("/bin/kill").args(["-TERM", &sym_pid]).status();
                    prop_assert!(kill_res.is_ok_and(|s| s.success()));

                    let output = child.wait_with_output();
                    prop_assert!(output.is_ok());
                    if let Ok(output) = output {
                        prop_assert_eq!(
                            output.status.code(),
                            Some(i32::from(symbiote::EXIT_CODE_INTERRUPTED))
                        );
                        let stderr_text = String::from_utf8_lossy(&output.stderr);
                        prop_assert!(stderr_text.contains("\"event\":\"process_containment\""));
                        prop_assert!(stderr_text.contains("\"event\":\"interrupted\""));
                    }
                    let alive = Command::new("/bin/kill")
                        .args(["-0", &worker_pid])
                        .stderr(std::process::Stdio::null())
                        .status();
                    prop_assert!(alive.is_ok_and(|s| !s.success()));
                }
            }
        }
    }
}

/// Regression test for `T-BUG-STATUS-OF-UNSTARTED-SESSION`.
///
/// A power loss before the first event leaves a state directory that is empty, or that has
/// only an empty context log.
#[test]
fn status_explains_a_session_that_never_started() {
    let dir =
        std::env::temp_dir().join(format!("symbiote-app-unstarted-session-{}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    let status = fs::create_dir_all(&dir)
        .and_then(|()| fs::write(dir.join("contexts.jsonl"), ""))
        .ok()
        .and_then(|()| StateDirPath::try_new(dir.to_str()?.to_owned()).ok())
        .map(|state_dir| inspect_session_status(&state_dir));
    drop(fs::remove_dir_all(&dir));
    assert!(status.is_some(), "the state directory was not set up");
    assert!(
        !matches!(&status, Some(Err(err)) if err.to_string().contains("open_file failed")),
        "status gives a raw file error for a session that never started"
    );
    assert!(matches!(
        &status,
        Some(Ok(summary))
            if summary.disposition == StatusDisposition::NotStarted
                && summary.event_log_tail_health == symbiote::EventLogTailHealth::Missing
                && summary.context_log_tail_health == symbiote::ContextLogTailHealth::Clean
                && summary.accepted_events.as_usize() == 0
                && summary.session_id.is_none()
    ));
}

fn app_43_plan_options(
    plan_path: &PlanPath,
    state_dir: &StateDirPath,
    resume: ResumeMode,
) -> RunPlanOptions {
    RunPlanOptions {
        plan_path: plan_path.clone(),
        provider: CliProviderChoice::Agy,
        worker_mode: CliExecutionMode::ReadOnly,
        env_passthrough: symbiote::CliEnvPassthrough::empty(),
        model: None,
        capacity: PlanCapacity::Default,
        filter: PlanFilterMode::Runnable,
        catalog: CatalogMode::None,
        state_dir: Some(state_dir.clone()),
        resume,
        execution_mode: ExecutionMode::Execute,
        max_ticks: MaxTicks::const_new::<8>(),
        poll_ms: PollIntervalMs::const_new::<1>(),
        max_blocked_polls: MaxBlockedPolls::const_new::<5_000>(),
        task_timeout: None,
        liveness_timeout_secs: None,
        build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
        gate_config: None,
        format: OutputFormat::Json,
    }
}

fn app_43_resume_and_reconcile(
    plan_path: &PlanPath,
    state_dir: &StateDirPath,
    evidence: &symbiote::ReconcileEvidence,
) -> (Result<symbiote::PlanExecutionOutput, AppError>, Result<symbiote::ReconcileSummary, AppError>)
{
    let opts = app_43_plan_options(plan_path, state_dir, ResumeMode::Resume);
    let resume_res = execute_plan_with_spawner(
        &opts,
        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
        |_| {},
        |_| {},
    );
    let reconcile_res = symbiote::reconcile_session_jobs(&symbiote::ReconcileOptions {
        state_dir: state_dir.clone(),
        target: symbiote::ReconcileTarget::All,
        evidence: evidence.clone(),
        format: OutputFormat::Json,
    });
    (resume_res, reconcile_res)
}

fn is_missing_event_log_store_damage<T>(res: &Result<T, AppError>) -> bool {
    matches!(
        res,
        Err(AppError::Runtime(symbiote_runtime::RuntimeError::Store(
            symbiote_runtime::StoreError::Io {
                op: symbiote_runtime::StoreIoOp::OpenFile,
                kind: symbiote_runtime::StoreIoErrorKind::NotFound,
            }
        )))
    )
}

fn app_43_assert_fresh_starts_cleanly(plan_path: &PlanPath, state_dir: &StateDirPath, label: &str) {
    let fresh_opts = app_43_plan_options(plan_path, state_dir, ResumeMode::Fresh);
    let mut fresh_runner = FakeProcessRunner::new();
    fresh_runner.push_stdout(
        r#"{"outcome":1,"context_delta":["started-from-unstarted"],"expansion":null}"#,
    );
    let fresh_res = execute_plan_with_spawner(
        &fresh_opts,
        ThreadedProcessSpawner::new(fresh_runner),
        |_| {},
        |_| {},
    );
    assert!(
        matches!(fresh_res, Ok(PlanExecutionOutput::Executed(_))),
        "{label}: fresh run-plan should start cleanly: {fresh_res:?}"
    );
}

fn app_43_assert_fresh_refuses_damage(plan_path: &PlanPath, state_dir: &StateDirPath, label: &str) {
    let fresh_damage_opts = app_43_plan_options(plan_path, state_dir, ResumeMode::Fresh);
    let fresh_damage_res = execute_plan_with_spawner(
        &fresh_damage_opts,
        ThreadedProcessSpawner::new(FakeProcessRunner::new()),
        |_| {},
        |_| {},
    );
    assert!(
        matches!(
            fresh_damage_res,
            Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                if detail.contains("missing `event_log.jsonl`")
        ),
        "{label}: fresh run-plan should refuse missing event_log.jsonl damage: {fresh_damage_res:?}"
    );
}

/// Bound to `spec/features/app.feature` (`@APP-43`).
#[test]
fn app_43_unstarted_state_dir_without_event_log_reports_not_started_and_fails_closed_on_damage() {
    type DamageSetup = fn(&std::path::Path) -> std::io::Result<()>;

    let checked = (|| -> Option<()> {
        let tmp = ScenarioTempDir::new("app43-unstarted-status").ok()?;
        let plan_file = tmp.0.join("single.yaml");
        fs::write(&plan_file, "tasks:\n- id: T-1\n  title: Solo\n  status: pending\n").ok()?;
        let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;
        let evidence = symbiote::ReconcileEvidence::from_str("operator verified no worker").ok()?;

        // 1. Clean unstarted directories: empty dir and dir with only empty contexts.jsonl.
        for (label, create_empty_ctx, expected_ctx_health) in [
            ("empty-dir", false, symbiote::ContextLogTailHealth::Missing),
            ("empty-ctx-only", true, symbiote::ContextLogTailHealth::Clean),
        ] {
            let dir_path = tmp.0.join(label);
            fs::create_dir(&dir_path).ok()?;
            if create_empty_ctx {
                fs::write(dir_path.join(symbiote_runtime::CONTEXT_LOG_FILE_NAME), b"").ok()?;
            }
            let state_dir = StateDirPath::from_str(dir_path.to_str()?).ok()?;
            let status = inspect_session_status(&state_dir).ok()?;
            assert_eq!(status.disposition, StatusDisposition::NotStarted);
            assert_eq!(status.session_id, None);
            assert_eq!(status.accepted_events.as_usize(), 0);
            assert_eq!(status.rejected_events.as_usize(), 0);
            assert_eq!(status.event_log_tail_health, symbiote::EventLogTailHealth::Missing);
            assert_eq!(status.context_log_tail_health, expected_ctx_health);
            assert_eq!(
                status.provenance_log_tail_health,
                symbiote::ProvenanceLogTailHealth::Missing
            );

            let rendered = symbiote::format_session_status(&status, OutputFormat::Json);
            let parsed: Value = serde_json::from_str(&rendered).ok()?;
            assert_eq!(parsed["disposition"], "not_started");
            assert_eq!(parsed["event_log_tail_health"], "missing");

            let (resume_res, reconcile_res) =
                app_43_resume_and_reconcile(&plan_path, &state_dir, &evidence);
            assert!(matches!(
                resume_res,
                Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                    if detail.contains("cannot resume empty state directory")
                        && detail.contains("zero persisted events")
            ));
            assert!(matches!(
                reconcile_res,
                Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                    if detail.contains("cannot reconcile empty state directory")
                        && detail.contains("zero persisted events")
            ));
            assert!(!dir_path.join(symbiote_runtime::EVENT_LOG_FILE_NAME).exists());

            // Fresh run-plan (without --resume) starts cleanly in the unstarted state directory.
            app_43_assert_fresh_starts_cleanly(&plan_path, &state_dir, label);
        }

        // 2. Missing event_log.jsonl beside any persisted session state fails closed as damage
        //    across sym status, run-plan --resume, sym reconcile, and fresh run-plan.
        let damage_cases: [(&str, DamageSetup); 4] = [
            ("missing-beside-bindings", |d| {
                fs::write(
                    d.join("plan_bindings.json"),
                    r#"{"format_version":2,"filter":"runnable","capacity":1,"bindings":[]}"#,
                )
            }),
            ("missing-beside-artifacts", |d| {
                fs::create_dir(d.join(symbiote_runtime::ARTIFACTS_DIR_NAME))
            }),
            ("missing-beside-provenance", |d| {
                fs::write(d.join(symbiote::PROVENANCE_LOG_FILE_NAME), b"")
            }),
            ("missing-beside-nonempty-contexts", |d| {
                fs::write(
                    d.join(symbiote_runtime::CONTEXT_LOG_FILE_NAME),
                    b"{\"format_version\":1,\"id\":1,\"items\":[\"goal\"]}\n",
                )
            }),
        ];
        for (label, setup) in damage_cases {
            let dir_path = tmp.0.join(label);
            fs::create_dir(&dir_path).ok()?;
            setup(&dir_path).ok()?;
            let state_dir = StateDirPath::from_str(dir_path.to_str()?).ok()?;
            let (resume_res, reconcile_res) =
                app_43_resume_and_reconcile(&plan_path, &state_dir, &evidence);
            assert!(
                is_missing_event_log_store_damage(&inspect_session_status(&state_dir)),
                "{label}: status"
            );
            assert!(is_missing_event_log_store_damage(&resume_res), "{label}: resume");
            assert!(is_missing_event_log_store_damage(&reconcile_res), "{label}: reconcile");
            app_43_assert_fresh_refuses_damage(&plan_path, &state_dir, label);
            assert!(!dir_path.join(symbiote_runtime::EVENT_LOG_FILE_NAME).exists());
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn downgrade_v3_jsonl_to_v2(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    for line in raw.lines() {
        let idx = line.find(",\"line_digest\":\"")?;
        let prefix = line[..idx].replace("\"format_version\":3", "\"format_version\":2");
        out.push_str(&prefix);
        out.push_str("}\n");
    }
    Some(out)
}

/// Bound to `spec/features/app.feature` (`@APP-46`).
#[test]
fn app_46_status_reports_legacy_pre_v3_unchecked_digests_and_rejects_v3_tampering() {
    let checked = (|| -> Option<()> {
        let tmp = ScenarioTempDir::new("app46-legacy-digest-status").ok()?;
        let plan_file = tmp.0.join("single.yaml");
        let state_path = tmp.0.join("state");
        fs::write(&plan_file, "tasks:\n- id: T-1\n  title: Check\n  status: pending\n").ok()?;
        let plan_path = PlanPath::from_str(plan_file.to_str()?).ok()?;
        let state_dir = StateDirPath::from_str(state_path.to_str()?).ok()?;

        let mut runner = FakeProcessRunner::new();
        runner.push_stdout(
            json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 1, "context_delta": ["check-ok"] }
            })
            .to_string(),
        );
        let opts = RunPlanOptions {
            plan_path,
            provider: CliProviderChoice::Agy,
            worker_mode: CliExecutionMode::ReadOnly,
            env_passthrough: symbiote::CliEnvPassthrough::empty(),
            model: None,
            capacity: PlanCapacity::Default,
            filter: PlanFilterMode::Runnable,
            catalog: CatalogMode::None,
            state_dir: Some(state_dir.clone()),
            resume: ResumeMode::Fresh,
            execution_mode: ExecutionMode::Execute,
            max_ticks: MaxTicks::const_new::<16>(),
            poll_ms: PollIntervalMs::const_new::<1>(),
            max_blocked_polls: MaxBlockedPolls::const_new::<10>(),
            task_timeout: None,
            liveness_timeout_secs: None,
            build_cache: symbiote_adapter_cli::SharedBuildCacheMode::Disabled,
            gate_config: None,
            format: OutputFormat::Json,
        };
        drop(run_tracked_plan_with_manual_clock(&opts, runner, |_| {}, "app-46 run")?);

        // 1. Fresh V3 session: verified digests, omitted from V1 status output.
        let v3_status = inspect_session_status(&state_dir).ok()?;
        assert_eq!(v3_status.disposition, StatusDisposition::Completed);
        assert_eq!(v3_status.event_log_digest_status, symbiote::LogDigestStatus::Verified);
        assert_eq!(v3_status.context_log_digest_status, symbiote::LogDigestStatus::Verified);
        let v3_text = symbiote::format_session_status(&v3_status, OutputFormat::Text);
        assert!(!v3_text.contains("legacy_unchecked"));
        let v3_json: Value =
            serde_json::from_str(&symbiote::format_session_status(&v3_status, OutputFormat::Json))
                .ok()?;
        assert!(v3_json.get("event_log_digest_status").is_none());
        assert!(v3_json.get("context_log_digest_status").is_none());

        // 2. Downgrade logs to legacy V2: still readable, honestly surfaced as legacy_unchecked.
        let ev_path = state_path.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
        let ctx_path = state_path.join(symbiote_runtime::CONTEXT_LOG_FILE_NAME);
        let v3_ev = fs::read_to_string(&ev_path).ok()?;
        let v3_ctx = fs::read_to_string(&ctx_path).ok()?;
        fs::write(&ev_path, downgrade_v3_jsonl_to_v2(&v3_ev)?).ok()?;
        fs::write(&ctx_path, downgrade_v3_jsonl_to_v2(&v3_ctx)?).ok()?;

        let v2_status = inspect_session_status(&state_dir).ok()?;
        assert_eq!(v2_status.disposition, StatusDisposition::Completed);
        assert_eq!(v2_status.event_log_digest_status, symbiote::LogDigestStatus::LegacyUnchecked);
        assert_eq!(v2_status.context_log_digest_status, symbiote::LogDigestStatus::LegacyUnchecked);
        let v2_text = symbiote::format_session_status(&v2_status, OutputFormat::Text);
        assert!(v2_text.contains("event_log_digest_status: legacy_unchecked"));
        assert!(v2_text.contains("context_log_digest_status: legacy_unchecked"));
        let v2_json: Value =
            serde_json::from_str(&symbiote::format_session_status(&v2_status, OutputFormat::Json))
                .ok()?;
        assert_eq!(v2_json["event_log_digest_status"], "legacy_unchecked");
        assert_eq!(v2_json["context_log_digest_status"], "legacy_unchecked");

        // 3. Restore V3 and flip one byte in contexts.jsonl -> status reports Corrupt.
        fs::write(&ev_path, &v3_ev).ok()?;
        fs::write(&ctx_path, v3_ctx.replace("check-ok", "check-no")).ok()?;
        let corrupt_ctx = inspect_session_status(&state_dir).ok()?;
        assert_eq!(corrupt_ctx.disposition, StatusDisposition::Corrupt);
        assert_eq!(corrupt_ctx.context_status, ContextRecoveryStatus::Unavailable);

        // 4. Restore contexts.jsonl and flip one byte in event_log.jsonl -> status fails closed.
        fs::write(&ctx_path, &v3_ctx).ok()?;
        let mut bad_ev = v3_ev.into_bytes();
        bad_ev[10] ^= 1;
        fs::write(&ev_path, bad_ev).ok()?;
        assert!(inspect_session_status(&state_dir).is_err());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// The arguments of each `sym` command in a shell text with continued lines and double quotes.
fn sym_examples(text: &str) -> Vec<Vec<String>> {
    let joined = text.replace("\\\n", " ");
    joined
        .lines()
        .filter_map(|line| line.strip_prefix("cargo run -p symbiote --bin sym -- "))
        .map(|line| {
            line.split('"')
                .enumerate()
                .flat_map(|(part, piece)| {
                    if part % 2 == 1 {
                        vec![piece.to_owned()]
                    } else {
                        piece.split_whitespace().map(str::to_owned).collect()
                    }
                })
                .collect()
        })
        .collect()
}

/// Verifies that `sym` parses every CLI example in `README.md`.
#[test]
fn sym_accepts_each_example_of_the_readme() {
    // The shell sets this variable in the line before the example.
    let readme = include_str!("../../../../README.md")
        .replace("$FIX_COMMIT_OID", "0123456789abcdef0123456789abcdef01234567");
    let examples = sym_examples(&readme);
    assert!(examples.len() >= 5, "the README has too few examples: {examples:?}");
    let refused: Vec<_> = examples
        .iter()
        .filter_map(|args| parse_cli_args(args).err().map(|error| (args.join(" "), error)))
        .collect();
    assert!(refused.is_empty(), "sym refuses an example of the README: {refused:?}");
}
