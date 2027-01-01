//! Integration tests verifying bounded Petri-net work-gates-feedback loops,
//! immutable external gate authority, failure-context feedback, `not_done` and
//! retry-exhaustion halts, `--resume` parity, and `sym status` inspection.

#![forbid(unsafe_code)]

#[path = "../support/gate_stop.rs"]
mod gate_stop;

use std::collections::VecDeque;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use serde_json::json;
use symbiote::{
    AppError, CliCommand, CliParseError, HaltKind, OutputFormat, PlanExecutionOutput,
    ReconcileEvidence, ReconcileOptions, ReconcileTarget, StateDirPath, StatusDisposition,
    execute_plan_with_spawner, execute_plan_with_spawner_clock_and_interrupt,
    format_plan_execution_output, inspect_session_status, parse_cli_args, reconcile_session_jobs,
};
use symbiote_adapter_cli::{
    CommandSpec, ExitCode, ProcessError, ProcessExit, ProcessOutput, ProcessSpawner,
    ProcessStopStatus, SpawnedProcess,
};
use symbiote_runtime::SystemClock;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

const CHAIN_PLAN: &str = "tasks:\n- id: T-A\n  title: Build feature\n  status: pending\n- id: T-B\n  title: Integrate feature\n  status: pending\n  depends_on:\n  - T-A\n";

struct OwnedTempDir(PathBuf);

impl OwnedTempDir {
    fn new(tag: &str) -> Result<Self, Box<dyn Error>> {
        let seq = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("symbiote-gate-loop-{tag}-{}-{seq}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for OwnedTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

struct ReadyHandle(Option<Result<ProcessOutput, ProcessError>>);

impl SpawnedProcess for ReadyHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        match self.0.take() {
            Some(Ok(out)) => Ok(Some(out)),
            Some(Err(err)) => Err(err),
            None => Ok(None),
        }
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Ok(())
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        gate_stop::confirmed()
    }
}

struct HangingHandle {
    killed: std::sync::Arc<AtomicBool>,
}

impl SpawnedProcess for HangingHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(None)
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        self.killed.store(true, Ordering::Release);
        Ok(())
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        if self.killed.load(Ordering::Acquire) {
            gate_stop::confirmed()
        } else {
            ProcessStopStatus::StillRunning
        }
    }
}

struct ScriptedGateAndProvider<'a> {
    work_outcomes: VecDeque<(u16, String)>,
    gate_results: VecDeque<Result<ProcessOutput, ProcessError>>,
    work_prompts: &'a mut Vec<String>,
    gate_invocations: &'a mut Vec<(String, Vec<String>)>,
}

impl ProcessSpawner for ScriptedGateAndProvider<'_> {
    type Handle = ReadyHandle;

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        let prog = spec.program.as_str();
        if prog == "agy" || prog == "codex" {
            let prompt = format!("{}\n{}", spec.args.as_slice().join(" "), spec.stdin.as_str());
            self.work_prompts.push(prompt);
            let (outcome, delta) =
                self.work_outcomes.pop_front().ok_or(ProcessError::NoScriptedResponse)?;
            let answer = json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": outcome, "context_delta": [delta] }
            });
            let output =
                ProcessOutput::new(ProcessExit::SUCCESS, answer.to_string(), String::new());
            Ok(ReadyHandle(Some(Ok(output))))
        } else {
            self.gate_invocations.push((
                prog.to_owned(),
                spec.args.as_slice().iter().map(|a| a.as_str().to_owned()).collect(),
            ));
            let res = self.gate_results.pop_front().ok_or(ProcessError::NoScriptedResponse)?;
            Ok(ReadyHandle(Some(res)))
        }
    }
}

fn parse_run_plan(args: &[&str]) -> Result<symbiote::RunPlanOptions, Box<dyn Error>> {
    match parse_cli_args(args)? {
        CliCommand::RunPlan(opts) => Ok(opts),
        _ => Err("expected RunPlan".into()),
    }
}

/// Bound to `spec/features/app.feature` (`@APP-42`).
#[test]
fn gate_loop_routes_done_claim_to_external_gate_feeds_failure_and_unblocks_dependent()
-> Result<(), Box<dyn Error>> {
    let root = OwnedTempDir::new("retry-pass")?;
    let workdir = root.path().join("workspace");
    fs::create_dir_all(&workdir)?;
    let plan = workdir.join("plan.yaml");
    let state = root.path().join("state");
    fs::write(&plan, CHAIN_PLAN)?;

    let opts = parse_run_plan(&[
        "run-plan",
        plan.to_str().ok_or("utf8")?,
        "--state-dir",
        state.to_str().ok_or("utf8")?,
        "--gate-cmd",
        "cargo test --quiet",
        "--gate-cmd",
        "cargo clippy --quiet",
        "--max-task-tries",
        "3",
    ])?;

    let mut work_prompts = Vec::new();
    let mut gate_invocations = Vec::new();
    let mut ndjson = Vec::new();
    let spawner = ScriptedGateAndProvider {
        // T-A try 1 -> done, T-A try 2 -> done, T-B try 1 -> done
        work_outcomes: VecDeque::from([
            (1, "alpha-work-1".to_owned()),
            (1, "alpha-work-2".to_owned()),
            (1, "bravo-work-1".to_owned()),
        ]),
        // T-A try 1 gate cmd 1 fails (cmd 2 must NOT run -> fail-fast!),
        // T-A try 2 gate cmd 1 + cmd 2 both pass,
        // T-B try 1 gate cmd 1 + cmd 2 both pass.
        gate_results: VecDeque::from([
            Ok(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::const_new::<1>()),
                "FAIL test_alpha".to_owned(),
                "assertion left != right".to_owned(),
            )),
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new())),
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "clean".to_owned(), String::new())),
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new())),
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "clean".to_owned(), String::new())),
        ]),
        work_prompts: &mut work_prompts,
        gate_invocations: &mut gate_invocations,
    };

    let output = execute_plan_with_spawner(
        &opts,
        spawner,
        |_| {},
        |line| {
            ndjson.push(line.to_owned());
        },
    )?;
    let PlanExecutionOutput::Executed(summary) = output else {
        return Err("expected Executed".into());
    };
    assert_eq!(work_prompts.len(), 3);
    assert!(work_prompts[0].contains("Attempt: 1 of 3"));
    assert!(work_prompts[1].contains("Attempt: 2 of 3"));
    assert!(work_prompts[1].contains("gate_failed task=T-A try=1/3"));
    assert!(work_prompts[1].contains("assertion left != right"));
    assert!(work_prompts[1].contains("FAIL test_alpha"));
    assert!(work_prompts[2].contains("plan task `T-B`"));
    assert!(work_prompts[2].contains("gate_passed task=T-A try=2/3 commands=2"));

    // 1 failing gate cmd on T-A try 1 + 2 passing on T-A try 2 + 2 passing on T-B try 1 = 5
    assert_eq!(gate_invocations.len(), 5);
    assert_eq!(gate_invocations[0].0, "cargo");
    assert_eq!(gate_invocations[0].1, ["test", "--quiet"]);
    assert_eq!(gate_invocations[1].1, ["test", "--quiet"]);
    assert_eq!(gate_invocations[2].1, ["clippy", "--quiet"]);

    // Verify NDJSON surfaces task, gate, and gate_pass step kinds with attempt numbers.
    assert!(
        ndjson
            .iter()
            .any(|l| l.contains("\"step_kind\":\"gate\"") && l.contains("\"try_number\":1"))
    );
    assert!(
        ndjson
            .iter()
            .any(|l| l.contains("\"step_kind\":\"gate_pass\"") && l.contains("\"try_number\":2"))
    );

    let final_items = summary.final_context.items();
    assert!(final_items.iter().any(|i| i.contains("gate_passed task=T-A try=2/3")));
    assert!(final_items.iter().any(|i| i.contains("gate_passed task=T-B try=1/3")));

    let status = inspect_session_status(opts.state_dir.as_ref().ok_or("state dir")?)?;
    assert_eq!(status.disposition, StatusDisposition::Completed);
    // T-A: W1, G1, W2, G2, Pass2 (5) + T-B: W1, G1, Pass1 (3) = 8 jobs
    assert_eq!(status.jobs.len(), 8);
    Ok(())
}

#[test]
fn gate_loop_not_done_stops_immediately_without_running_gates_or_dependents()
-> Result<(), Box<dyn Error>> {
    let root = OwnedTempDir::new("not-done")?;
    let workdir = root.path().join("workspace");
    fs::create_dir_all(&workdir)?;
    let plan = workdir.join("plan.yaml");
    let state = root.path().join("state");
    fs::write(&plan, CHAIN_PLAN)?;

    let opts = parse_run_plan(&[
        "run-plan",
        plan.to_str().ok_or("utf8")?,
        "--state-dir",
        state.to_str().ok_or("utf8")?,
        "--gate-cmd",
        "cargo test",
        "--max-task-tries",
        "3",
    ])?;

    let mut work_prompts = Vec::new();
    let mut gate_invocations = Vec::new();
    let spawner = ScriptedGateAndProvider {
        work_outcomes: VecDeque::from([(2, "blocked".to_owned())]),
        gate_results: VecDeque::new(),
        work_prompts: &mut work_prompts,
        gate_invocations: &mut gate_invocations,
    };

    let err = execute_plan_with_spawner(&opts, spawner, |_| {}, |_| {});
    assert_eq!(err, Err(AppError::SessionHalted(HaltKind::Idle)));
    assert_eq!(work_prompts.len(), 1);
    assert_eq!(gate_invocations.len(), 0);
    let status = inspect_session_status(opts.state_dir.as_ref().ok_or("state dir")?)?;
    assert_eq!(status.disposition, StatusDisposition::Idle);
    assert_eq!(status.jobs.len(), 1);
    Ok(())
}

#[test]
fn gate_loop_exhausting_retries_halts_cleanly_without_unblocking_dependents()
-> Result<(), Box<dyn Error>> {
    let root = OwnedTempDir::new("exhausted")?;
    let workdir = root.path().join("workspace");
    fs::create_dir_all(&workdir)?;
    let plan = workdir.join("plan.yaml");
    let state = root.path().join("state");
    fs::write(&plan, CHAIN_PLAN)?;

    let opts = parse_run_plan(&[
        "run-plan",
        plan.to_str().ok_or("utf8")?,
        "--state-dir",
        state.to_str().ok_or("utf8")?,
        "--gate-cmd",
        "cargo test",
        "--max-task-tries",
        "2",
    ])?;

    let mut work_prompts = Vec::new();
    let mut gate_invocations = Vec::new();
    let spawner = ScriptedGateAndProvider {
        work_outcomes: VecDeque::from([(1, "try-1".to_owned()), (1, "try-2".to_owned())]),
        gate_results: VecDeque::from([
            Ok(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::const_new::<1>()),
                String::new(),
                "fail-1".to_owned(),
            )),
            Err(ProcessError::TimedOut {
                timeout: symbiote_adapter_cli::CliTimeoutSecs::const_new::<30>(),
            }),
        ]),
        work_prompts: &mut work_prompts,
        gate_invocations: &mut gate_invocations,
    };

    let err = execute_plan_with_spawner(&opts, spawner, |_| {}, |_| {});
    assert_eq!(err, Err(AppError::SessionHalted(HaltKind::Stuck)));
    // Only T-A tries 1 and 2 ran; T-B never ran.
    assert_eq!(work_prompts.len(), 2);
    assert!(work_prompts.iter().all(|p| p.contains("plan task `T-A`")));
    assert_eq!(gate_invocations.len(), 2);

    let status = inspect_session_status(opts.state_dir.as_ref().ok_or("state dir")?)?;
    assert_eq!(status.disposition, StatusDisposition::Stuck);
    // W1, G1, W2, G2 recorded in durable EventLog
    assert_eq!(status.jobs.len(), 4);
    Ok(())
}

fn run_dummy_gate_plan(opts: &symbiote::RunPlanOptions) -> Result<PlanExecutionOutput, AppError> {
    let (mut wp, mut gi) = (Vec::new(), Vec::new());
    let spawner = ScriptedGateAndProvider {
        work_outcomes: VecDeque::new(),
        gate_results: VecDeque::new(),
        work_prompts: &mut wp,
        gate_invocations: &mut gi,
    };
    execute_plan_with_spawner(opts, spawner, |_| {}, |_| {})
}

#[test]
fn gate_loop_enforces_immutable_external_authority_and_manifest_resumability()
-> Result<(), Box<dyn Error>> {
    let root = OwnedTempDir::new("authority-resume")?;
    let workdir = root.path().join("workspace");
    let task_wt = root.path().join("task-wt");
    let ext_dir = root.path().join("external-gates");
    fs::create_dir_all(&workdir)?;
    fs::create_dir_all(&task_wt)?;
    fs::create_dir_all(&ext_dir)?;
    let plan = workdir.join("plan.yaml");
    fs::write(
        &plan,
        format!(
            "tasks:\n- id: T-A\n  title: Build\n  status: pending\n  git_worktree_path: {}\n- id: T-B\n  title: Integrate\n  status: pending\n  depends_on:\n  - T-A\n",
            task_wt.display()
        ),
    )?;

    // 1. Reject --gate-spec located inside provider working directory.
    let inside_spec = workdir.join("gates.json");
    fs::write(
        &inside_spec,
        r#"{"format_version":1,"gates":[{"program":"cargo","args":["test"]}]}"#,
    )?;
    let inside_opts = parse_run_plan(&[
        "run-plan",
        plan.to_str().ok_or("utf8")?,
        "--gate-spec",
        inside_spec.to_str().ok_or("utf8")?,
        "--dry-run",
    ])?;
    assert!(matches!(
        run_dummy_gate_plan(&inside_opts),
        Err(AppError::InvalidConfig { field: "gate_spec", .. })
    ));

    // 2. Reject relative executable, executable inside workdir, and relative/inside path args.
    let inside_bin = workdir.join("fake_gate.sh");
    fs::write(&inside_bin, "#!/bin/sh\nexit 0\n")?;
    for bad_cmd in [
        "./fake_gate.sh".to_owned(),
        inside_bin.to_str().ok_or("utf8")?.to_owned(),
        "sh ./fake_gate.sh".to_owned(),
        format!("sh {}", inside_bin.display()),
    ] {
        let bad_opts = parse_run_plan(&[
            "run-plan",
            plan.to_str().ok_or("utf8")?,
            "--gate-cmd",
            &bad_cmd,
            "--dry-run",
        ])?;
        assert!(
            matches!(
                run_dummy_gate_plan(&bad_opts),
                Err(AppError::InvalidConfig { field: "gate_cmd", .. })
            ),
            "expected rejection for `{bad_cmd}`"
        );
    }

    // 3. Dry-run with valid external manifest emits Gate and GatePass steps cleanly in JSON and text.
    let ext_spec = ext_dir.join("gates.json");
    let orig_manifest = json!({
        "format_version": 1,
        "gates": [{ "program": "cargo", "args": ["test"] }],
        "task_gates": { "T-A": [{ "program": "cargo", "args": ["check"] }] }
    })
    .to_string();
    fs::write(&ext_spec, &orig_manifest)?;
    let dry_opts = parse_run_plan(&[
        "run-plan",
        plan.to_str().ok_or("utf8")?,
        "--gate-spec",
        ext_spec.to_str().ok_or("utf8")?,
        "--max-task-tries",
        "2",
        "--dry-run",
        "--json",
    ])?;
    let dry_out = run_dummy_gate_plan(&dry_opts)?;
    let dry_json = format_plan_execution_output(&dry_out, OutputFormat::Json);
    assert!(dry_json.contains("\"kind\": \"gate\""));
    assert!(dry_json.contains("\"kind\": \"gate_pass\""));
    assert!(dry_json.contains("\"try_number\": 2"));
    assert!(format_plan_execution_output(&dry_out, OutputFormat::Text).contains("kind=gate"));
    Ok(())
}

#[test]
fn gate_loop_manifest_tamper_detection_and_resume() -> Result<(), Box<dyn Error>> {
    let root = OwnedTempDir::new("manifest-resume")?;
    let workdir = root.path().join("workspace");
    let ext_dir = root.path().join("external-gates");
    fs::create_dir_all(&workdir)?;
    fs::create_dir_all(&ext_dir)?;
    let plan = workdir.join("plan.yaml");
    fs::write(&plan, CHAIN_PLAN)?;
    let ext_spec = ext_dir.join("gates.json");
    let orig_manifest = json!({
        "format_version": 1,
        "gates": [{ "program": "cargo", "args": ["test"] }],
        "task_gates": { "T-A": [{ "program": "cargo", "args": ["check"] }] }
    })
    .to_string();
    fs::write(&ext_spec, &orig_manifest)?;

    // Run part 1 stopping at tick budget mid-loop (after T-A W1 + G1 fail!).
    let state = root.path().join("resume-state");
    let part1_opts = parse_run_plan(&[
        "run-plan",
        plan.to_str().ok_or("utf8")?,
        "--state-dir",
        state.to_str().ok_or("utf8")?,
        "--gate-spec",
        ext_spec.to_str().ok_or("utf8")?,
        "--max-task-tries",
        "2",
        "--max-ticks",
        "8",
    ])?;
    let mut wp_p1 = Vec::new();
    let mut gi_p1 = Vec::new();
    let p1_res = execute_plan_with_spawner(
        &part1_opts,
        ScriptedGateAndProvider {
            work_outcomes: VecDeque::from([(1, "p1-work-1".to_owned())]),
            gate_results: VecDeque::from([Ok(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::const_new::<1>()),
                String::new(),
                "p1-gate-fail".to_owned(),
            ))]),
            work_prompts: &mut wp_p1,
            gate_invocations: &mut gi_p1,
        },
        |_| {},
        |_| {},
    );
    assert!(matches!(p1_res, Err(AppError::TickBudgetExceeded { .. })), "{p1_res:?}");
    assert_eq!(gi_p1.len(), 1);
    assert_eq!(gi_p1[0].1, ["check"]);

    // Tampering with the external gate manifest before --resume MUST fail closed!
    fs::write(&ext_spec, r#"{"format_version":1,"gates":[{"program":"true","args":[]}]}"#)?;
    let resume_opts = parse_run_plan(&[
        "run-plan",
        plan.to_str().ok_or("utf8")?,
        "--state-dir",
        state.to_str().ok_or("utf8")?,
        "--gate-spec",
        ext_spec.to_str().ok_or("utf8")?,
        "--max-task-tries",
        "2",
        "--resume",
    ])?;
    let (mut wp_tamper, mut gi_tamper) = (Vec::new(), Vec::new());
    let tamper_spawner = ScriptedGateAndProvider {
        work_outcomes: VecDeque::new(),
        gate_results: VecDeque::new(),
        work_prompts: &mut wp_tamper,
        gate_invocations: &mut gi_tamper,
    };
    let tamper_res = execute_plan_with_spawner(&resume_opts, tamper_spawner, |_| {}, |_| {});
    assert!(matches!(tamper_res, Err(AppError::InvalidConfig { field: "gate_loop", .. })));

    // Restore original manifest and resume cleanly to Completed!
    fs::write(&ext_spec, &orig_manifest)?;
    let (mut wp_p2, mut gi_p2) = (Vec::new(), Vec::new());
    let p2_spawner = ScriptedGateAndProvider {
        work_outcomes: VecDeque::from([(1, "p2-work-2".to_owned()), (1, "p2-bravo-1".to_owned())]),
        gate_results: VecDeque::from([
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new())),
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new())),
        ]),
        work_prompts: &mut wp_p2,
        gate_invocations: &mut gi_p2,
    };
    let p2_res = execute_plan_with_spawner(&resume_opts, p2_spawner, |_| {}, |_| {})?;
    assert!(matches!(p2_res, PlanExecutionOutput::Executed(_)));
    assert_eq!(wp_p2.len(), 2);
    assert!(wp_p2[0].contains("p1-gate-fail"));
    assert_eq!(gi_p2[0].1, ["check"]);
    assert_eq!(gi_p2[1].1, ["test"]);

    let status = inspect_session_status(resume_opts.state_dir.as_ref().ok_or("state dir")?)?;
    assert_eq!(status.disposition, StatusDisposition::Completed);
    Ok(())
}

struct CancelGateSpawner {
    gate_killed: std::sync::Arc<AtomicBool>,
    interrupt_on_gate: std::sync::Arc<AtomicBool>,
}

enum EitherHandle {
    Ready(ReadyHandle),
    Hang(HangingHandle),
}

impl SpawnedProcess for EitherHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        match self {
            Self::Ready(h) => h.try_wait(),
            Self::Hang(h) => h.try_wait(),
        }
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        match self {
            Self::Ready(h) => h.kill(),
            Self::Hang(h) => h.kill(),
        }
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        match self {
            Self::Ready(h) => h.poll_stop_status(),
            Self::Hang(h) => h.poll_stop_status(),
        }
    }
}

impl ProcessSpawner for CancelGateSpawner {
    type Handle = EitherHandle;

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        if spec.program.as_str() == "agy" {
            let answer = json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 1, "context_delta": ["done"] }
            });
            Ok(EitherHandle::Ready(ReadyHandle(Some(Ok(ProcessOutput::new(
                ProcessExit::SUCCESS,
                answer.to_string(),
                String::new(),
            ))))))
        } else {
            self.interrupt_on_gate.store(true, Ordering::Release);
            Ok(EitherHandle::Hang(HangingHandle {
                killed: std::sync::Arc::clone(&self.gate_killed),
            }))
        }
    }
}

struct HangingGateSpawner {
    gate_spawned: std::sync::Arc<AtomicBool>,
}

enum GateOrWorkHandle {
    Ready(ReadyHandle),
    Hang,
}

impl SpawnedProcess for GateOrWorkHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        match self {
            Self::Ready(h) => h.try_wait(),
            Self::Hang => Ok(None),
        }
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Ok(())
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        gate_stop::confirmed()
    }
}

impl ProcessSpawner for HangingGateSpawner {
    type Handle = GateOrWorkHandle;

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        if spec.program.as_str() == "agy" {
            let answer = json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 1, "context_delta": ["work-done"] }
            });
            Ok(GateOrWorkHandle::Ready(ReadyHandle(Some(Ok(ProcessOutput::new(
                ProcessExit::SUCCESS,
                answer.to_string(),
                String::new(),
            ))))))
        } else {
            self.gate_spawned.store(true, Ordering::Release);
            Ok(GateOrWorkHandle::Hang)
        }
    }
}

#[test]
fn gate_loop_cli_validation_and_cooperative_gate_cancellation() -> Result<(), Box<dyn Error>> {
    // Reject --max-task-tries without gates and conflicting --gate-cmd + --gate-spec.
    assert!(matches!(
        parse_cli_args(["run-plan", "plan.yaml", "--max-task-tries", "2"]),
        Err(CliParseError::MissingRequiredFlag("--gate-cmd or --gate-spec"))
    ));
    assert!(matches!(
        parse_cli_args([
            "run-plan",
            "plan.yaml",
            "--gate-cmd",
            "cargo test",
            "--gate-spec",
            "/tmp/gates.json"
        ]),
        Err(CliParseError::ConflictingFlags { first: "--gate-cmd", second: "--gate-spec" })
    ));

    // Cooperative interrupt kills an in-flight external gate process cleanly.
    let root = OwnedTempDir::new("cancel-gate")?;
    let workdir = root.path().join("workspace");
    fs::create_dir_all(&workdir)?;
    let plan = workdir.join("plan.yaml");
    fs::write(&plan, "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n")?;
    let opts = parse_run_plan(&[
        "run-plan",
        plan.to_str().ok_or("utf8")?,
        "--gate-cmd",
        "cargo test",
        "--max-task-tries",
        "1",
    ])?;

    let gate_killed = std::sync::Arc::new(AtomicBool::new(false));
    let interrupt = std::sync::Arc::new(AtomicBool::new(false));
    let spawner = CancelGateSpawner {
        gate_killed: std::sync::Arc::clone(&gate_killed),
        interrupt_on_gate: std::sync::Arc::clone(&interrupt),
    };
    let res = execute_plan_with_spawner_clock_and_interrupt(
        &opts,
        spawner,
        SystemClock::new(),
        &interrupt,
        |_| {},
        |_| {},
    );
    assert!(matches!(res, Err(AppError::Interrupted { .. })), "{res:?}");
    assert!(gate_killed.load(Ordering::Acquire));
    Ok(())
}

#[test]
fn gate_loop_in_doubt_external_gate_requires_reconcile_and_completes_on_resume()
-> Result<(), Box<dyn Error>> {
    let root = OwnedTempDir::new("reconcile-gate")?;
    let workdir = root.path().join("workspace");
    let state_dir = root.path().join("state");
    fs::create_dir_all(&workdir)?;
    let plan = workdir.join("plan.yaml");
    fs::write(&plan, "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n")?;

    let first_opts = parse_run_plan(&[
        "run-plan",
        plan.to_str().ok_or("utf8")?,
        "--state-dir",
        state_dir.to_str().ok_or("utf8")?,
        "--gate-cmd",
        "cargo test",
        "--max-task-tries",
        "2",
        "--max-blocked-polls",
        "1",
    ])?;

    let gate_spawned = std::sync::Arc::new(AtomicBool::new(false));
    let first_res = execute_plan_with_spawner(
        &first_opts,
        HangingGateSpawner { gate_spawned: std::sync::Arc::clone(&gate_spawned) },
        |_| {},
        |_| {},
    );
    assert!(gate_spawned.load(Ordering::Acquire));
    match first_res {
        Err(AppError::JobsInDoubt(list)) => {
            assert_eq!(list.len(), 1);
            assert_eq!(list[0].task_id.as_ref().map(symbiote_plan::TaskId::as_str), Some("T-A"));
        }
        other => return Err(format!("expected JobsInDoubt, got {other:?}").into()),
    }

    // Status must classify the external Gate job as InDoubt (never auto-retried as synthetic).
    let state_dir_path = StateDirPath::try_new(state_dir.to_str().ok_or("utf8")?.to_owned())?;
    let status = inspect_session_status(&state_dir_path)?;
    assert_eq!(status.disposition, StatusDisposition::InDoubt);
    assert_eq!(status.admission_count.as_usize(), 1);

    // Reconcile the InDoubt Gate job with operator evidence.
    let reconcile = reconcile_session_jobs(&ReconcileOptions {
        state_dir: state_dir_path.clone(),
        target: ReconcileTarget::All,
        evidence: ReconcileEvidence::try_new("confirmed gate did not mutate state".to_owned())?,
        format: OutputFormat::Json,
    })?;
    assert_eq!(reconcile.reconciled_jobs.len(), 1);

    // Resume now re-executes the external gate cleanly and completes the plan.
    let resume_opts = parse_run_plan(&[
        "run-plan",
        plan.to_str().ok_or("utf8")?,
        "--state-dir",
        state_dir.to_str().ok_or("utf8")?,
        "--resume",
        "--gate-cmd",
        "cargo test",
        "--max-task-tries",
        "2",
    ])?;
    let mut work_prompts = Vec::new();
    let mut gate_invocations = Vec::new();
    let resume_spawner = ScriptedGateAndProvider {
        work_outcomes: VecDeque::new(),
        gate_results: VecDeque::from([Ok(ProcessOutput::new(
            ProcessExit::SUCCESS,
            "gate ok".to_owned(),
            String::new(),
        ))]),
        work_prompts: &mut work_prompts,
        gate_invocations: &mut gate_invocations,
    };
    let resumed = execute_plan_with_spawner(&resume_opts, resume_spawner, |_| {}, |_| {})?;
    let PlanExecutionOutput::Executed(resumed_summary) = resumed else {
        return Err("expected Executed".into());
    };
    assert!(resumed_summary.accepted_events.as_usize() > 0);
    assert_eq!(work_prompts, Vec::<String>::new());
    assert_eq!(gate_invocations.len(), 1);
    assert_eq!(gate_invocations[0].0, "cargo");

    let final_status = inspect_session_status(&state_dir_path)?;
    assert_eq!(final_status.disposition, StatusDisposition::Completed);
    Ok(())
}

#[test]
fn gate_loop_timeout_retries_with_feedback_and_deduplicates_workspace_write_workdirs()
-> Result<(), Box<dyn Error>> {
    let root = OwnedTempDir::new("timeout-and-write")?;
    let workdir = root.path().join("workspace");
    fs::create_dir_all(&workdir)?;
    let plan = workdir.join("plan.yaml");
    fs::write(&plan, CHAIN_PLAN)?;

    // Multi-try gate loop under --worker-mode workspace-write --capacity 2 deduplicates per-task
    // workdirs across tries and retries cleanly after a gate command timeout with feedback Context.
    let opts = parse_run_plan(&[
        "run-plan",
        plan.to_str().ok_or("utf8")?,
        "--worker-mode",
        "workspace-write",
        "--capacity",
        "2",
        "--gate-cmd",
        "cargo test",
        "--max-task-tries",
        "2",
    ])?;
    let mut work_prompts = Vec::new();
    let mut gate_invocations = Vec::new();
    let spawner = ScriptedGateAndProvider {
        work_outcomes: VecDeque::from([
            (1, "a-try1".to_owned()),
            (1, "a-try2".to_owned()),
            (1, "b-try1".to_owned()),
        ]),
        gate_results: VecDeque::from([
            Err(ProcessError::TimedOut {
                timeout: symbiote_adapter_cli::CliTimeoutSecs::const_new::<30>(),
            }),
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new())),
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new())),
        ]),
        work_prompts: &mut work_prompts,
        gate_invocations: &mut gate_invocations,
    };
    let out = execute_plan_with_spawner(&opts, spawner, |_| {}, |_| {})?;
    assert!(matches!(out, PlanExecutionOutput::Executed(_)));
    assert_eq!(work_prompts.len(), 3);
    assert!(work_prompts[1].contains("exit=timed_out"));
    assert_eq!(gate_invocations.len(), 3);
    Ok(())
}

/// Refuse the first try with a gate that prints `stdout` and `stderr`, and return the next prompt.
fn prompt_after_refusal(
    command: &str,
    stdout: &str,
    stderr: &str,
) -> Result<String, Box<dyn Error>> {
    let root = OwnedTempDir::new("feedback")?;
    let plan = root.path().join("plan.yaml");
    fs::write(&plan, "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n")?;
    let opts = parse_run_plan(&["run-plan", plan.to_str().ok_or("utf8")?, "--gate-cmd", command])?;
    let refused = ProcessExit::Exited(ExitCode::const_new::<101>());
    let (mut prompts, mut gates) = (Vec::new(), Vec::new());
    let spawner = ScriptedGateAndProvider {
        work_outcomes: VecDeque::from([(1, "first".to_owned()), (1, "second".to_owned())]),
        gate_results: VecDeque::from([
            Ok(ProcessOutput::new(refused, stdout.to_owned(), stderr.to_owned())),
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new())),
        ]),
        work_prompts: &mut prompts,
        gate_invocations: &mut gates,
    };
    let _output = execute_plan_with_spawner(&opts, spawner, |_| {}, |_| {})?;
    let retry = prompts.get(1).ok_or("the task was not tried again")?;
    if !retry.contains("gate_failed task=T-A try=1/3") {
        return Err("the next try does not know that a gate failed".into());
    }
    Ok(retry.clone())
}

/// Known flaw: `T-BUG-GATE-FEEDBACK-LOSES-REASON`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "the next try does not see why the gate failed")]
fn the_next_try_sees_the_end_of_a_long_gate_output() {
    let failed = "test empty_input ... FAILED";
    let short = prompt_after_refusal("cargo test", failed, "");
    assert!(matches!(&short, Ok(prompt) if prompt.contains(failed)), "short output: {short:?}");

    let passed = "test some_module::some_case ... ok\n".repeat(120);
    let built = "   Compiling some-crate v1.0.0\n".repeat(60);
    let long = prompt_after_refusal("cargo test", &(passed + failed), &built);
    assert!(long.is_ok(), "setup: {long:?}");
    let seen = long.is_ok_and(|prompt| prompt.contains(failed));
    assert!(seen, "the next try does not see why the gate failed");
}

/// Known flaw: `T-BUG-GATE-FEEDBACK-LOSES-REASON`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "the command left no room for the output of the gate")]
fn the_next_try_sees_the_output_of_a_gate_with_a_long_command() {
    let command = format!("rustfmt --check{}", " crates/example/src/some_module.rs".repeat(118));
    let retry = prompt_after_refusal(&command, "Diff in some_module.rs", "");
    assert!(retry.is_ok(), "setup: {retry:?}");
    let seen = retry
        .is_ok_and(|prompt| prompt.contains("exit=code_101") && prompt.contains("Diff in some"));
    assert!(seen, "the command left no room for the output of the gate");
}

/// Refuse the only try with a gate that prints `reason`, and return all that the user sees.
fn shown_after_last_refusal(reason: &str) -> Result<String, Box<dyn Error>> {
    let root = OwnedTempDir::new("refused")?;
    let plan = root.path().join("plan.yaml");
    fs::write(&plan, "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n")?;
    let plan = plan.to_str().ok_or("utf8")?;
    let args = ["run-plan", plan, "--gate-cmd", "cargo test", "--max-task-tries", "1"];
    let refused = ProcessExit::Exited(ExitCode::const_new::<101>());
    let (mut prompts, mut gates, mut shown) = (Vec::new(), Vec::new(), String::new());
    let spawner = ScriptedGateAndProvider {
        work_outcomes: VecDeque::from([(1, "first".to_owned())]),
        gate_results: VecDeque::from([Ok(ProcessOutput::new(
            refused,
            reason.to_owned(),
            String::new(),
        ))]),
        work_prompts: &mut prompts,
        gate_invocations: &mut gates,
    };
    let ended =
        execute_plan_with_spawner(&parse_run_plan(&args)?, spawner, |_| {}, |line| shown += line);
    let Err(AppError::SessionHalted(kind)) = ended else {
        return Err("the refused plan did not halt".into());
    };
    shown += &AppError::SessionHalted(kind).to_string();
    Ok(shown)
}

/// Known flaw: `T-BUG-GATE-REFUSAL-IS-NOT-SHOWN`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "the user does not see why the gate refused the last try")]
fn the_user_sees_why_a_gate_refused_the_last_try() {
    let reason = "test empty_input ... FAILED";
    let shown = shown_after_last_refusal(reason);
    assert!(shown.is_ok(), "setup: {shown:?}");
    let seen = shown.is_ok_and(|text| text.contains(reason));
    assert!(seen, "the user does not see why the gate refused the last try");
}

fn resume_with_restored_contexts() -> Result<Vec<String>, Box<dyn Error>> {
    let root = OwnedTempDir::new("restore")?;
    let plan = root.path().join("plan.yaml");
    fs::write(&plan, CHAIN_PLAN)?;
    let plan = plan.to_str().ok_or("utf8")?;
    let backup = root.path().join("backup");
    let current = root.path().join("current");
    for (dir, result) in [(&backup, "old build"), (&current, "new build")] {
        let opts = parse_run_plan(&[
            "run-plan",
            plan,
            "--state-dir",
            dir.to_str().ok_or("utf8")?,
            "--max-ticks",
            "4",
        ])?;
        let mut prompts = Vec::new();
        let spawner = ScriptedGateAndProvider {
            work_outcomes: VecDeque::from([(1, result.to_owned())]),
            gate_results: VecDeque::new(),
            work_prompts: &mut prompts,
            gate_invocations: &mut Vec::new(),
        };
        let run = execute_plan_with_spawner(&opts, spawner, |_| {}, |_| {});
        assert!(matches!(run, Err(AppError::TickBudgetExceeded { .. })), "setup: {run:?}");
        assert_eq!(prompts.len(), 1);
        assert!(fs::read_to_string(dir.join("contexts.jsonl"))?.contains(result));
    }

    fs::copy(backup.join("contexts.jsonl"), current.join("contexts.jsonl"))?;
    let opts = parse_run_plan(&[
        "run-plan",
        plan,
        "--state-dir",
        current.to_str().ok_or("utf8")?,
        "--resume",
    ])?;
    let mut prompts = Vec::new();
    let spawner = ScriptedGateAndProvider {
        work_outcomes: VecDeque::from([(1, "integrated".to_owned())]),
        gate_results: VecDeque::new(),
        work_prompts: &mut prompts,
        gate_invocations: &mut Vec::new(),
    };
    let _resume = execute_plan_with_spawner(&opts, spawner, |_| {}, |_| {});
    Ok(prompts)
}

/// Known flaw: `T-BUG-RESUME-USES-RESULT-OF-OTHER-RUN`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "the dependent task received another run's result")]
fn resume_rejects_contexts_restored_from_another_run() {
    let prompts = resume_with_restored_contexts();
    assert!(prompts.is_ok(), "setup: {prompts:?}");
    assert!(
        prompts.is_ok_and(|items| !items
            .iter()
            .any(|prompt| prompt.contains("plan task `T-B`") && prompt.contains("old build"))),
        "the dependent task received another run's result"
    );
}

/// Run the chain until its first task is done, replace the text of the plan, and go on.
///
/// The change comes between a stop and a resume, or in the same run if `is_running`. Gives the
/// prompts of the second task.
fn prompts_after_edit(edited: &str, is_running: bool) -> Result<Vec<String>, Box<dyn Error>> {
    let root = OwnedTempDir::new("edit")?;
    let plan = root.path().join("plan.yaml");
    fs::write(&plan, CHAIN_PLAN)?;
    let state = root.path().join("state");
    let base =
        ["run-plan", plan.to_str().ok_or("utf8")?, "--state-dir", state.to_str().ok_or("utf8")?];
    let mut prompts = Vec::new();
    let mut run = |more: &[&str], answers: &[&str], on_line: &mut dyn FnMut(&str)| {
        let opts = parse_run_plan(&[&base[..], more].concat())?;
        let spawner = ScriptedGateAndProvider {
            work_outcomes: answers.iter().map(|text| (1, (*text).to_owned())).collect(),
            gate_results: VecDeque::new(),
            work_prompts: &mut prompts,
            gate_invocations: &mut Vec::new(),
        };
        let result = execute_plan_with_spawner(&opts, spawner, |_| {}, |line| on_line(line));
        Ok::<_, Box<dyn Error>>(result)
    };
    if is_running {
        let mut written = None;
        let result = run(&[], &["built", "integrated"], &mut |line| {
            if written.is_none() && line.contains("job_succeeded") {
                written = Some(fs::write(&plan, edited));
            }
        })?;
        written.ok_or("the first task did not end")??;
        let _done = result?;
    } else {
        let stopped = run(&["--max-ticks", "4"], &["built"], &mut |_| {})?;
        if !matches!(stopped, Err(AppError::TickBudgetExceeded { .. })) {
            return Err(format!("the first run did not stop: {stopped:?}").into());
        }
        fs::write(&plan, edited)?;
        let _done = run(&["--resume"], &["integrated"], &mut |_| {})??;
    }
    prompts.retain(|prompt| prompt.contains("plan task `T-B`"));
    Ok(prompts)
}

/// Known flaw: `T-ADD-EDITS-OF-TASKS-THAT-DID-NOT-START`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "a finished task cannot be marked as completed")]
fn a_resume_accepts_the_completed_mark_of_a_finished_task() {
    let same = prompts_after_edit(CHAIN_PLAN, false);
    assert!(same.is_ok_and(|prompts| prompts.len() == 1), "a resume without a change fails");
    let marked = CHAIN_PLAN.replacen("pending", "completed", 1);
    let prompts = prompts_after_edit(&marked, false);
    assert!(
        prompts.as_ref().is_ok_and(|all| all.len() == 1 && all[0].contains("built")),
        "a finished task cannot be marked as completed: {prompts:?}"
    );
}

/// Known flaw: `T-ADD-EDITS-OF-TASKS-THAT-DID-NOT-START`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "a resume does not take the new text of a waiting task")]
fn a_resume_takes_the_new_text_of_a_task_that_did_not_start() {
    let edited = CHAIN_PLAN.replace("Integrate feature", "Integrate behind a flag");
    let prompts = prompts_after_edit(&edited, false);
    assert!(
        prompts.as_ref().is_ok_and(|all| all.len() == 1 && all[0].contains("behind a flag")),
        "a resume does not take the new text of a waiting task: {prompts:?}"
    );
}

/// Known flaw: `T-ADD-EDITS-OF-TASKS-THAT-DID-NOT-START`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "a running plan does not take the new text of a waiting task")]
fn a_running_plan_takes_the_new_text_of_a_task_that_did_not_start() {
    let same = prompts_after_edit(CHAIN_PLAN, true);
    assert!(same.is_ok_and(|prompts| prompts.len() == 1), "a run without a change fails");
    let edited = CHAIN_PLAN.replace("Integrate feature", "Integrate behind a flag");
    let prompts = prompts_after_edit(&edited, true);
    assert!(
        prompts.as_ref().is_ok_and(|all| all.len() == 1 && all[0].contains("behind a flag")),
        "a running plan does not take the new text of a waiting task: {prompts:?}"
    );
}

/// Bound to `spec/features/app.feature` (`@APP-49`).
#[test]
fn gate_trial_resume_keeps_each_message_and_runs_all_gates_after_work() -> Result<(), Box<dyn Error>>
{
    let root = OwnedTempDir::new("trial-resume")?;
    let workdir = root.path().join("workspace");
    fs::create_dir_all(&workdir)?;
    let plan = workdir.join("plan.yaml");
    let state = root.path().join("state");
    let spec = root.path().join("gates.json");
    fs::write(&plan, "tasks:\n- id: T-A\n  title: Fix\n  status: pending\n")?;
    fs::write(
        &spec,
        json!({
            "format_version": 1,
            "gates": [{"program": "other"}],
            "task_gates": {"T-A": [
                {"program": "first", "fails_before_work": true},
                {"program": "lint", "fails_before_work": false},
                {"program": "second", "fails_before_work": true},
                {"program": "all"}
            ]}
        })
        .to_string(),
    )?;
    let mut opts = parse_run_plan(&[
        "run-plan",
        plan.to_str().ok_or("plan")?,
        "--state-dir",
        state.to_str().ok_or("state")?,
        "--gate-spec",
        spec.to_str().ok_or("spec")?,
        "--max-task-tries",
        "1",
        "--max-ticks",
        "4",
    ])?;
    let mut prompts = Vec::new();
    let mut gates = Vec::new();
    for name in ["first", "second"] {
        let spawner = ScriptedGateAndProvider {
            work_outcomes: VecDeque::new(),
            gate_results: VecDeque::from([Ok(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::const_new::<1>()),
                format!("{name} failure"),
                String::new(),
            ))]),
            work_prompts: &mut prompts,
            gate_invocations: &mut gates,
        };
        let mut events = Vec::new();
        let halted =
            execute_plan_with_spawner(&opts, spawner, |_| {}, |line| events.push(line.to_owned()));
        assert!(matches!(halted, Err(AppError::TickBudgetExceeded { .. })), "{halted:?}");
        assert_eq!(prompts.len(), 0);
        assert_eq!(gates.pop(), Some((name.to_owned(), vec![])));
        assert_eq!(gates.len(), 0);
        assert!(
            events.iter().any(|line| line.contains("\"step_kind\":\"gate_trial\"")
                && !line.contains("try_number"))
        );
        assert!(events.iter().any(|line| line.contains("\"event\":\"job_succeeded\"")));
        opts.resume = symbiote::ResumeMode::Resume;
    }

    opts.max_ticks = symbiote::MaxTicks::const_new::<64>();
    let spawner = ScriptedGateAndProvider {
        work_outcomes: VecDeque::from([(1, "fixed".to_owned())]),
        gate_results: (0..4)
            .map(|_| Ok(ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new())))
            .collect(),
        work_prompts: &mut prompts,
        gate_invocations: &mut gates,
    };
    let output = execute_plan_with_spawner(&opts, spawner, |_| {}, |_| {})?;

    assert!(matches!(output, PlanExecutionOutput::Executed(_)));
    assert_eq!(prompts.len(), 1);
    for message in ["Attempt: 1 of 1", "first failure", "second failure"] {
        assert_eq!(prompts[0].matches(message).count(), 1);
    }
    assert_eq!(
        gates.iter().map(|(program, _)| program.as_str()).collect::<Vec<_>>(),
        ["first", "lint", "second", "all"]
    );
    assert_eq!(inspect_session_status(opts.state_dir.as_ref().ok_or("state")?)?.jobs.len(), 5);
    Ok(())
}

fn gates_that_read_a_file_of_the_worktree() -> Result<Vec<&'static str>, Box<dyn Error>> {
    let root = OwnedTempDir::new("bare-relative-gate")?;
    let worktree = root.path().join("worktree");
    fs::create_dir_all(worktree.join("scripts"))?;
    for script in ["check.sh", "scripts/check.sh"] {
        fs::write(worktree.join(script), "#!/bin/sh\nexit 1\n")?;
    }
    let plan = root.path().join("plan.yaml");
    fs::write(
        &plan,
        format!(
            "tasks:\n- id: T-A\n  title: Build\n  status: pending\n  git_worktree_path: {}\n",
            worktree.display()
        ),
    )?;
    let mut accepted = Vec::new();
    for gate in ["sh ./scripts/check.sh", "sh scripts/check.sh", "sh check.sh"] {
        let opts = parse_run_plan(&[
            "run-plan",
            plan.to_str().ok_or("utf8")?,
            "--gate-cmd",
            gate,
            "--dry-run",
        ])?;
        match run_dummy_gate_plan(&opts) {
            Ok(_) => accepted.push(gate),
            Err(AppError::InvalidConfig { field: "gate_cmd", .. }) => {}
            Err(other) => return Err(other.into()),
        }
    }
    Ok(accepted)
}

/// Bound to `spec/features/app.feature` (`@APP-42`).
/// Known flaw: `T-BUG-WORKER-CAN-CHANGE-ITS-GATE`. Remove `should_panic` with the fix.
#[test]
#[should_panic(
    expected = "a worker can change these gates: [\"sh scripts/check.sh\", \"sh check.sh\"]"
)]
fn rejects_a_gate_script_named_without_a_leading_dot() {
    let checked = gates_that_read_a_file_of_the_worktree();
    assert!(checked.is_ok(), "setup failed: {checked:?}");
    let accepted = checked.unwrap_or_default();
    assert!(accepted.is_empty(), "a worker can change these gates: {accepted:?}");
}

/// Uses a directory called `name` in each place where `run-plan` takes a path.
/// Returns the places that refuse it.
fn places_that_refuse_a_directory(name: &str) -> Result<Vec<&'static str>, Box<dyn Error>> {
    let root = OwnedTempDir::new("directory-name")?;
    let named = root.path().join(name);
    fs::create_dir_all(&named)?;
    let task = "tasks:\n- id: T-A\n  title: Build\n  status: pending\n";
    // The worker may write next to its plan, so the gate file must be somewhere else.
    let work = root.path().join("work");
    fs::create_dir_all(&work)?;
    let plain_plan = work.join("plan.yaml");
    fs::write(&plain_plan, task)?;
    let plan_in_named = named.join("plan.yaml");
    fs::write(&plan_in_named, task)?;
    let plan_of_named = work.join("worktree-plan.yaml");
    fs::write(&plan_of_named, format!("{task}  git_worktree_path: {}\n", named.display()))?;
    let gates = named.join("gates.json");
    let gate = r#"{"format_version":1,"gates":[{"program":"cargo","args":["test"]}]}"#;
    fs::write(&gates, gate)?;
    let state = named.join("state");

    let plain = plain_plan.to_str().ok_or("utf8")?;
    let cases = [
        ("plan", vec![plan_in_named.to_str().ok_or("utf8")?, "--dry-run"]),
        ("worktree", vec![plan_of_named.to_str().ok_or("utf8")?, "--dry-run"]),
        ("state directory", vec![plain, "--state-dir", state.to_str().ok_or("utf8")?]),
        ("gate file", vec![plain, "--gate-spec", gates.to_str().ok_or("utf8")?, "--dry-run"]),
    ];
    let mut refused = Vec::new();
    for (place, args) in cases {
        let words: Vec<&str> = core::iter::once("run-plan").chain(args).collect();
        // A dry run takes no state directory. The next test runs a plan with one.
        let accepted = parse_run_plan(&words)
            .is_ok_and(|opts| opts.state_dir.is_some() || run_dummy_gate_plan(&opts).is_ok());
        if !accepted {
            refused.push(place);
        }
    }
    Ok(refused)
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-26`).
#[test]
fn accepts_directories_with_letters_of_every_language() {
    let plain = places_that_refuse_a_directory("Mueller");
    assert!(plain.as_ref().is_ok_and(Vec::is_empty), "setup failed: {plain:?}");
    let checked = places_that_refuse_a_directory("Müller");
    assert!(checked.is_ok(), "setup failed: {checked:?}");
    let refused = checked.unwrap_or_default();
    assert!(refused.is_empty(), "refused `Müller`: {refused:?}");
}

/// Bound to `spec/features/kernel.feature` (`@KERNEL-26`).
#[test]
fn runs_and_resumes_a_plan_below_a_directory_with_letters_of_every_language()
-> Result<(), Box<dyn Error>> {
    let root = OwnedTempDir::new("named-state")?;
    let named = root.path().join("Müller");
    let work = named.join("Straße");
    fs::create_dir_all(&work)?;
    let plan = work.join("plan.yaml");
    fs::write(
        &plan,
        format!(
            "tasks:\n- id: T-A\n  title: Build\n  status: pending\n  git_worktree_path: {}\n",
            work.display()
        ),
    )?;
    let state = named.join("state");
    let words = [
        "run-plan",
        plan.to_str().ok_or("utf8")?,
        "--state-dir",
        state.to_str().ok_or("utf8")?,
        "--gate-cmd",
        "cargo test",
    ];
    let run = |more: &[&str]| -> Result<(String, usize, usize), Box<dyn Error>> {
        let opts = parse_run_plan(&[&words[..], more].concat())?;
        let (mut work_prompts, mut gate_invocations) = (Vec::new(), Vec::new());
        let spawner = ScriptedGateAndProvider {
            work_outcomes: VecDeque::from([(1, "built".to_owned())]),
            gate_results: VecDeque::from([Ok(ProcessOutput::new(
                ProcessExit::SUCCESS,
                "ok".to_owned(),
                String::new(),
            ))]),
            work_prompts: &mut work_prompts,
            gate_invocations: &mut gate_invocations,
        };
        let output = execute_plan_with_spawner(&opts, spawner, |_| {}, |_| {})?;
        let PlanExecutionOutput::Executed(summary) = output else {
            return Err("expected Executed".into());
        };
        Ok((format!("{:?}", summary.final_context), work_prompts.len(), gate_invocations.len()))
    };

    let (first, worked, checked) = run(&[])?;
    assert_eq!((worked, checked), (1, 1), "{first}");
    // The saved session has all results, so a resume finds it and starts nothing.
    let (second, worked, checked) = run(&["--resume"])?;
    assert_eq!((worked, checked), (0, 0), "{second}");
    assert_eq!(second, first);
    Ok(())
}
