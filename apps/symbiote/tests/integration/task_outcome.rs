//! Integration tests verifying that compiled plan tasks complete only on outcome 1
//! while dynamic expansion steps retain full multi-outcome guard routing.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;
use symbiote::{
    AppError, CliCommand, PlanExecutionOutput, execute_plan_with_spawner, inspect_session_status,
    parse_cli_args,
};
use symbiote_adapter_cli::{
    CommandSpec, ProcessError, ProcessExit, ProcessOutput, ProcessSpawner, SpawnedProcess,
};
use symbiote_kernel::JobPhase;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

const PLAN: &str = "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n- id: T-B\n  title: Bravo\n  status: pending\n  depends_on:\n  - T-A\n";

struct OwnedTempDir(PathBuf);

impl Drop for OwnedTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

struct ReadyHandle(Option<ProcessOutput>);

impl SpawnedProcess for ReadyHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(self.0.take())
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Ok(())
    }
}

/// Scripted provider returning `outcomes` in order for T-A and `1` for T-B.
struct ScriptedProvider<'a> {
    outcomes: VecDeque<u16>,
    prompts: &'a mut Vec<String>,
}

impl ProcessSpawner for ScriptedProvider<'_> {
    type Handle = ReadyHandle;

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        let prompt = format!("{}\n{}", spec.args.as_slice().join(" "), spec.stdin.as_str());
        self.prompts.push(prompt.clone());
        // Like Command::spawn, refuse an argument that cannot be passed to exec.
        for arg in spec.args.as_slice() {
            std::ffi::CString::new(arg.as_bytes()).map_err(|err| ProcessError::SpawnFailed {
                program: "agy".to_owned(),
                detail: err.to_string(),
            })?;
        }
        let outcome = if prompt.contains("plan task `T-A`") {
            self.outcomes.pop_front().ok_or(ProcessError::NoScriptedResponse)?
        } else {
            1
        };
        let answer = json!({
            "status": "SUCCESS",
            "structured_output": { "outcome": outcome, "context_delta": [format!("said-{outcome}")] }
        });
        let output = ProcessOutput::new(ProcessExit::SUCCESS, answer.to_string(), String::new());
        Ok(ReadyHandle(Some(output)))
    }
}

struct Run {
    result: Result<PlanExecutionOutput, AppError>,
    /// Prompts sent for T-A and prompts sent for T-B.
    asked: (Vec<String>, Vec<String>),
    phases: Vec<JobPhase>,
}

fn run_plan(outcomes: &[u16]) -> Result<Run, Box<dyn Error>> {
    run_yaml(PLAN, outcomes)
}

fn run_yaml(yaml: &str, outcomes: &[u16]) -> Result<Run, Box<dyn Error>> {
    let seq = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = format!("symbiote-task-outcome-{}-{seq}", std::process::id());
    let root = OwnedTempDir(std::env::temp_dir().join(name));
    fs::create_dir(&root.0)?;
    let (plan, state) = (root.0.join("plan.yaml"), root.0.join("state"));
    fs::write(&plan, yaml)?;
    let (plan, state) = (plan.to_str().ok_or("UTF-8")?, state.to_str().ok_or("UTF-8")?);
    let command = parse_cli_args(["run-plan", plan, "--state-dir", state])?;
    let CliCommand::RunPlan(options) = command else {
        return Err("not run-plan".into());
    };

    let mut prompts = Vec::new();
    let provider =
        ScriptedProvider { outcomes: outcomes.iter().copied().collect(), prompts: &mut prompts };
    let result = execute_plan_with_spawner(&options, provider, |_| {}, |_| {});
    let state_dir = options.state_dir.as_ref().ok_or("no state directory")?;
    let status = inspect_session_status(state_dir)?;
    Ok(Run {
        result,
        asked: prompts.into_iter().partition(|prompt| prompt.contains("plan task `T-A`")),
        phases: status.jobs.iter().map(|job| job.phase).collect(),
    })
}

/// Bound to `spec/features/app.feature` (`@APP-40`).
#[test]
fn a_task_that_keeps_answering_another_outcome_stops_the_plan() -> Result<(), Box<dyn Error>> {
    let run = run_plan(&[9, 9, 1])?;

    assert!(run.result.is_err(), "the plan ended as done: {:?}", run.result);
    assert_eq!(run.asked.0.len(), 2, "T-A is asked once more, and not again");
    assert_eq!(run.asked.1.len(), 0, "T-B needs T-A, so it must not start");
    assert_eq!(run.phases, [JobPhase::Failed]);
    Ok(())
}

/// Bound to `spec/features/app.feature` (`@APP-40`).
#[test]
fn a_task_that_corrects_its_outcome_is_done() -> Result<(), Box<dyn Error>> {
    let run = run_plan(&[9, 1])?;

    assert!(run.result.is_ok(), "{:?}", run.result);
    assert_eq!((run.asked.0.len(), run.asked.1.len()), (2, 1));
    assert_eq!(run.phases, [JobPhase::Succeeded, JobPhase::Succeeded]);
    assert!(run.asked.0[1].contains("`outcome` 9"), "{}", run.asked.0[1]);
    assert!(run.asked.1[0].contains("said-1"), "T-B sees the second answer");
    assert!(!run.asked.1[0].contains("said-9"), "T-B must not see the refused answer");
    Ok(())
}

/// Bound to `spec/features/app.feature` (`@APP-40`).
#[test]
fn a_task_that_answers_not_done_stops_the_plan_at_once() -> Result<(), Box<dyn Error>> {
    let run = run_plan(&[2, 1])?;

    assert!(run.result.is_err(), "the plan ended as done: {:?}", run.result);
    assert_eq!((run.asked.0.len(), run.asked.1.len()), (1, 0));
    assert_eq!(run.phases, [JobPhase::Failed]);
    Ok(())
}

/// Bound to `spec/features/app.feature` (`@APP-40`).
#[test]
fn the_prompt_says_which_outcome_means_done() -> Result<(), Box<dyn Error>> {
    let run = run_plan(&[1])?;

    assert!(run.result.is_ok(), "{:?}", run.result);
    assert_eq!((run.asked.0.len(), run.asked.1.len()), (1, 1));
    for prompt in run.asked.0.iter().chain(&run.asked.1) {
        assert!(prompt.contains("`outcome` 1 if the task is done"), "{prompt}");
        assert!(prompt.contains("`outcome` 2 if it is not"), "{prompt}");
    }
    Ok(())
}

/// Bound to `spec/features/app.feature` (`@APP-40`).
#[test]
fn expansion_steps_keep_any_outcome_for_guarded_branches() -> Result<(), Box<dyn Error>> {
    struct RecordingExpansionProvider<'a> {
        responses: VecDeque<serde_json::Value>,
        prompts: &'a mut Vec<String>,
    }

    impl ProcessSpawner for RecordingExpansionProvider<'_> {
        type Handle = ReadyHandle;

        fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            let prompt = format!("{}\n{}", spec.args.as_slice().join(" "), spec.stdin.as_str());
            self.prompts.push(prompt);
            let answer = self.responses.pop_front().ok_or(ProcessError::NoScriptedResponse)?;
            let output =
                ProcessOutput::new(ProcessExit::SUCCESS, answer.to_string(), String::new());
            Ok(ReadyHandle(Some(output)))
        }
    }

    let seq = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = format!("symbiote-task-outcome-exp-{}-{seq}", std::process::id());
    let root = OwnedTempDir(std::env::temp_dir().join(name));
    fs::create_dir(&root.0)?;
    let (plan, state) = (root.0.join("plan.yaml"), root.0.join("state"));
    fs::write(&plan, "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n")?;
    let (plan, state) = (plan.to_str().ok_or("UTF-8")?, state.to_str().ok_or("UTF-8")?);
    let command = parse_cli_args(["run-plan", plan, "--state-dir", state, "--catalog", "starter"])?;
    let CliCommand::RunPlan(options) = command else {
        return Err("not run-plan".into());
    };

    let mut prompts = Vec::new();

    // T-A succeeds with outcome 1 and splices starter pattern `remediation` v1. The spliced child
    // step keeps `AnswerRule::AnyOutcome`, so returning outcome 2 succeeds without triggering the
    // plan-task `DoneOrNotDone` rule.
    let provider = RecordingExpansionProvider {
        responses: VecDeque::from([
            json!({
                "status": "SUCCESS",
                "structured_output": {
                    "outcome": 1,
                    "context_delta": ["expanded"],
                    "expansion": { "PatternRef": { "id": "remediation", "version": 1 } }
                }
            }),
            json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 2, "context_delta": ["child-outcome-2"] }
            }),
        ]),
        prompts: &mut prompts,
    };
    let result = execute_plan_with_spawner(&options, provider, |_| {}, |_| {});
    assert!(matches!(result, Ok(PlanExecutionOutput::Executed(_))), "{result:?}");
    assert_eq!(prompts.len(), 2);
    assert!(prompts[0].contains("## Outcome"), "plan task prompt carries outcome rule");
    assert!(!prompts[1].contains("## Outcome"), "expansion step prompt keeps AnyOutcome");
    let state_dir = options.state_dir.as_ref().ok_or("no state directory")?;
    let status = inspect_session_status(state_dir)?;
    assert_eq!(
        status.jobs.iter().map(|job| job.phase).collect::<Vec<_>>(),
        vec![JobPhase::Succeeded, JobPhase::Succeeded]
    );
    Ok(())
}

/// Known flaw: `T-BUG-ZERO-BYTE-IN-TASK-TEXT-STOPS-AGY`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "dependent task has an unusable --print argument after T-A succeeded")]
fn passes_an_escaped_nul_in_a_description_to_agy() {
    let yaml = PLAN.replace(
        "title: Bravo",
        r#"title: Bravo
  description: "Handle a\0b in the input""#,
    );
    let result = run_yaml(&yaml, &[1]);
    assert!(result.is_ok(), "could not run the two-task fixture");
    if let Ok(run) = result {
        assert_eq!(run.asked.1.len(), 1);
        let prompt = &run.asked.1[0];
        assert!(prompt.contains("--print=") && prompt.contains("said-1"));
        assert!(prompt.contains("Handle a") && prompt.contains("b in the input"));
        assert_eq!(
            run.phases,
            [JobPhase::Succeeded, JobPhase::Succeeded],
            "dependent task has an unusable --print argument after T-A succeeded"
        );
    }
}

/// Known flaw: `T-BUG-FORK-RUNS-NEXT-TASK-TWICE`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "both exits dispatched the same dependent plan task")]
fn inline_fork_dispatches_the_dependent_at_most_once() {
    let checked = run_inline_fork();
    assert!(checked.is_ok(), "inline fork setup failed: {checked:?}");
}

fn run_inline_fork() -> Result<(), Box<dyn Error>> {
    struct ForkProvider<'a>(&'a mut Vec<String>);

    impl ProcessSpawner for ForkProvider<'_> {
        type Handle = ReadyHandle;

        fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
            let prompt = spec.args.as_slice().join(" ");
            let mut answer =
                json!({"outcome": 1, "context_delta": [format!("result-{}", self.0.len())]});
            if prompt.contains("plan task `T-A`") {
                // The same fork as APP-10, here followed by a dependent task.
                answer["expansion"] = json!({"InlineWorkflow": {
                    "entry": 1, "exit": 4, "terminals": [],
                    "net": {"places": [1, 2, 3, 4], "transitions": [
                        {"id": 1, "inputs": [{"place": 1, "kind": "dependency"}],
                         "outputs": [2, 3], "body": {"Atomic": 20}},
                        {"id": 2, "inputs": [{"place": 2, "kind": "dependency"}],
                         "outputs": [4], "body": {"Atomic": 21}},
                        {"id": 3, "inputs": [{"place": 3, "kind": "dependency"}],
                         "outputs": [4], "body": {"Atomic": 22}}
                    ]}
                }});
            }
            self.0.push(prompt);
            let body = json!({"status": "SUCCESS", "structured_output": answer});
            Ok(ReadyHandle(Some(ProcessOutput::new(
                ProcessExit::SUCCESS,
                body.to_string(),
                String::new(),
            ))))
        }
    }

    let root =
        OwnedTempDir(std::env::temp_dir().join(format!("symbiote-fork-{}", std::process::id())));
    fs::create_dir(&root.0)?;
    let plan = root.0.join("plan.yaml");
    fs::write(&plan, PLAN)?;
    let state = root.0.join("state");
    let args = [
        "run-plan",
        plan.to_str().ok_or("UTF-8")?,
        "--catalog",
        "starter",
        "--capacity",
        "1",
        "--state-dir",
        state.to_str().ok_or("UTF-8")?,
    ];
    let mut prompts = Vec::new();
    for flags in [&["--max-ticks", "1"][..], &["--resume"][..]] {
        let command = parse_cli_args(args.into_iter().chain(flags.iter().copied()))?;
        let CliCommand::RunPlan(options) = command else {
            return Err("not run-plan".into());
        };
        let result =
            execute_plan_with_spawner(&options, ForkProvider(&mut prompts), |_| {}, |_| {});
        if flags == ["--max-ticks", "1"] {
            assert!(matches!(result, Err(AppError::TickBudgetExceeded { .. })), "{result:?}");
        } else {
            assert!(
                matches!(
                    result,
                    Ok(PlanExecutionOutput::Executed(_)) | Err(AppError::SessionHalted(_))
                ),
                "{result:?}"
            );
        }
    }
    assert!(prompts.first().is_some_and(|p| p.contains("plan task `T-A`")));
    let requests = prompts.iter().filter(|p| p.contains("plan task `T-B`")).count();
    assert!(requests <= 1, "both exits dispatched the same dependent plan task: {requests}");
    Ok(())
}
