//! Integration tests verifying that compiled plan tasks complete only on outcome 1
//! while dynamic expansion steps retain full multi-outcome guard routing.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::error::Error;
use std::fs;

use serde_json::json;
use symbiote::{
    AppError, CliCommand, PlanExecutionOutput, execute_plan_with_spawner, inspect_session_status,
    parse_cli_args,
};
use symbiote_adapter_cli::{
    CommandSpec, ProcessError, ProcessExit, ProcessOutput, ProcessSpawner, SpawnedProcess,
};
use symbiote_kernel::JobPhase;

const PLAN: &str = "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n- id: T-B\n  title: Bravo\n  status: pending\n  depends_on:\n  - T-A\n";

mod temp_dir {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    pub(super) struct OwnedTempDir(PathBuf);

    impl OwnedTempDir {
        pub(super) fn create(prefix: &str) -> io::Result<Self> {
            let seq = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
            fs::create_dir(&path)?;
            Ok(Self(path))
        }

        pub(super) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for OwnedTempDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }
}

use temp_dir::OwnedTempDir;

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
    let root = OwnedTempDir::create("symbiote-task-outcome")?;
    let (plan, state) = (root.path().join("plan.yaml"), root.path().join("state"));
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

    let root = OwnedTempDir::create("symbiote-task-outcome-exp")?;
    let (plan, state) = (root.path().join("plan.yaml"), root.path().join("state"));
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

/// Bound to `spec/features/app.feature` (`@APP-53`).
#[test]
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

struct CaptureProvider<'a> {
    provider_name: &'static str,
    captured_prompts: &'a mut Vec<String>,
}

impl ProcessSpawner for CaptureProvider<'_> {
    type Handle = ReadyHandle;

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        for arg in spec.args.as_slice() {
            std::ffi::CString::new(arg.as_bytes()).map_err(|err| ProcessError::SpawnFailed {
                program: self.provider_name.to_owned(),
                detail: err.to_string(),
            })?;
        }
        let prompt = if self.provider_name == "agy" {
            spec.args
                .as_slice()
                .iter()
                .find_map(|arg| arg.strip_prefix("--print="))
                .ok_or(ProcessError::NoScriptedResponse)?
                .to_owned()
        } else {
            spec.stdin.as_str().to_owned()
        };
        self.captured_prompts.push(prompt);
        let payload = if self.provider_name == "agy" {
            json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 1, "context_delta": ["ok"] }
            })
            .to_string()
        } else {
            let text = json!({ "outcome": 1, "context_delta": ["ok"] }).to_string();
            json!({
                "type": "item.completed",
                "item": { "id": "m1", "type": "agent_message", "text": text }
            })
            .to_string()
        };
        let output = ProcessOutput::new(ProcessExit::SUCCESS, payload, String::new());
        Ok(ReadyHandle(Some(output)))
    }
}

fn task_instruction_block(full: &str) -> &str {
    full.split("Execute Symbiote Job").next().unwrap_or(full)
}

fn run_plan_capturing_prompts(
    provider: &'static str,
    yaml: &str,
) -> Result<(Vec<String>, String), Box<dyn Error>> {
    let root = OwnedTempDir::create(&format!("symbiote-ctrl-quote-{provider}"))?;
    let (plan, state) = (root.path().join("plan.yaml"), root.path().join("state"));
    fs::write(&plan, yaml)?;
    let (plan_s, state_s) = (plan.to_str().ok_or("UTF-8")?, state.to_str().ok_or("UTF-8")?);
    let command =
        parse_cli_args(["run-plan", plan_s, "--provider", provider, "--state-dir", state_s])?;
    let CliCommand::RunPlan(options) = command else {
        return Err("not run-plan".into());
    };
    let mut captured = Vec::new();
    let spawner = CaptureProvider { provider_name: provider, captured_prompts: &mut captured };
    let res = execute_plan_with_spawner(&options, spawner, |_| {}, |_| {});
    assert!(matches!(res, Ok(PlanExecutionOutput::Executed(_))), "{provider}: {res:?}");
    let bindings = fs::read_to_string(state.join("plan_bindings.json"))?;
    Ok((captured, bindings))
}

/// Bound to `spec/features/app.feature` (`@APP-53`).
#[test]
fn quotes_control_descriptions_identically_for_agy_and_codex_while_preserving_plan_bindings()
-> Result<(), Box<dyn Error>> {
    let yaml = "\
tasks:
- id: T-ESC
  title: Escaped controls
  description: \"Handle a\\0b and \\\\0 and \\x1b\"
  status: pending
- id: T-LIT
  title: Literal backslash zero
  description: 'Handle a\\0b literally'
  status: pending
  depends_on:
  - T-ESC
";

    let (agy_prompts, agy_bindings) = run_plan_capturing_prompts("agy", yaml)?;
    let (codex_prompts, codex_bindings) = run_plan_capturing_prompts("codex", yaml)?;
    assert_eq!(agy_prompts.len(), 2);
    assert_eq!(codex_prompts.len(), 2);

    assert_eq!(task_instruction_block(&agy_prompts[0]), task_instruction_block(&codex_prompts[0]));
    assert_eq!(task_instruction_block(&agy_prompts[1]), task_instruction_block(&codex_prompts[1]));

    assert!(
        agy_prompts[0].contains("Description (quoted): \"Handle a\\0b and \\\\0 and \\u{001b}\"\n"),
        "{}",
        agy_prompts[0]
    );
    assert!(agy_prompts[1].contains("Description: Handle a\\0b literally\n"), "{}", agy_prompts[1]);
    assert!(!agy_prompts[1].contains("Description (quoted):"), "{}", agy_prompts[1]);

    // Persisted plan_bindings.json preserves the raw decoded description unchanged.
    for bindings_raw in [&agy_bindings, &codex_bindings] {
        let bindings_json: serde_json::Value = serde_json::from_str(bindings_raw)?;
        let entries = bindings_json["bindings"].as_array().ok_or("bindings array")?;
        let esc_desc = entries
            .iter()
            .find(|entry| entry["task_id"].as_str() == Some("T-ESC"))
            .and_then(|entry| entry["description"].as_str());
        assert_eq!(esc_desc, Some("Handle a\0b and \\0 and \x1b"));
    }

    // Post-encoding oversized description fails closed before any task runs (including dry-run).
    let oversized_desc = "\\x01".repeat(16_384);
    let oversized_yaml = format!(
        "tasks:\n- id: T-BIG\n  title: Big\n  description: \"{oversized_desc}\"\n  status: pending\n"
    );
    let root = OwnedTempDir::create("symbiote-ctrl-big")?;
    let plan = root.path().join("plan.yaml");
    fs::write(&plan, oversized_yaml)?;
    let command = parse_cli_args(["run-plan", plan.to_str().ok_or("UTF-8")?, "--dry-run"])?;
    let CliCommand::RunPlan(options) = command else {
        return Err("not run-plan".into());
    };
    let mut prompts = Vec::new();
    let res = execute_plan_with_spawner(
        &options,
        CaptureProvider { provider_name: "agy", captured_prompts: &mut prompts },
        |_| {},
        |_| {},
    );
    assert!(matches!(res, Err(AppError::InvalidConfig { field: "instructions", .. })), "{res:?}");
    assert_eq!(prompts, Vec::<String>::new());
    Ok(())
}

/// Bound to `spec/features/app.feature` (`@APP-53`).
#[test]
fn rejects_oversized_encoded_successor_before_spawning_predecessor_for_agy_and_codex()
-> Result<(), Box<dyn Error>> {
    // Test both:
    // - 16_346 escaped controls: bare instructions are 131,070 <= MAX_PROMPT_BYTES (131,072),
    //   yet the mandatory task wrapper raises it to 131,091 > 131,072 before schema overhead.
    // - 16_384 escaped controls: bare instructions themselves exceed MAX_PROMPT_BYTES.
    for count in [16_346usize, 16_384usize] {
        let oversized_desc = "\\x01".repeat(count);
        let oversized_yaml = format!(
            "\
tasks:
- id: T-PRE
  title: Valid predecessor
  status: pending
- id: T-BIG
  title: Oversized control successor
  description: \"{oversized_desc}\"
  status: pending
  depends_on:
  - T-PRE
"
        );
        for provider in ["agy", "codex"] {
            let root = OwnedTempDir::create(&format!("symbiote-ctrl-big-exec-{count}-{provider}"))?;
            let (plan, state) = (root.path().join("plan.yaml"), root.path().join("state"));
            fs::write(&plan, &oversized_yaml)?;
            let (plan_s, state_s) = (plan.to_str().ok_or("UTF-8")?, state.to_str().ok_or("UTF-8")?);
            let command = parse_cli_args([
                "run-plan",
                plan_s,
                "--provider",
                provider,
                "--state-dir",
                state_s,
            ])?;
            let CliCommand::RunPlan(options) = command else {
                return Err("not run-plan".into());
            };
            let mut prompts = Vec::new();
            let res = execute_plan_with_spawner(
                &options,
                CaptureProvider { provider_name: provider, captured_prompts: &mut prompts },
                |_| {},
                |_| {},
            );
            assert!(
                matches!(res, Err(AppError::InvalidConfig { field: "instructions", .. })),
                "count={count} {provider}: {res:?}"
            );
            assert!(
                prompts.is_empty(),
                "count={count} {provider} must not spawn predecessor T-PRE when successor T-BIG exceeds prompt limit"
            );
        }
    }
    Ok(())
}

struct EmptyDeltaCaptureProvider<'a> {
    provider_name: &'static str,
    captured_prompts: &'a mut Vec<String>,
}

impl ProcessSpawner for EmptyDeltaCaptureProvider<'_> {
    type Handle = ReadyHandle;

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        let prompt = if self.provider_name == "agy" {
            spec.args
                .as_slice()
                .iter()
                .find_map(|arg| arg.strip_prefix("--print="))
                .ok_or(ProcessError::NoScriptedResponse)?
                .to_owned()
        } else {
            spec.stdin.as_str().to_owned()
        };
        self.captured_prompts.push(prompt);
        let payload = if self.provider_name == "agy" {
            json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 1, "context_delta": [] }
            })
            .to_string()
        } else {
            let text = json!({ "outcome": 1, "context_delta": [] }).to_string();
            json!({
                "type": "item.completed",
                "item": { "id": "m1", "type": "agent_message", "text": text }
            })
            .to_string()
        };
        Ok(ReadyHandle(Some(ProcessOutput::new(ProcessExit::SUCCESS, payload, String::new()))))
    }
}

fn build_ten_task_chain_yaml(final_yaml_escaped_desc: &str) -> String {
    use core::fmt::Write as _;

    let mut yaml = String::from("tasks:\n");
    for index in 1..=10usize {
        let _ = writeln!(yaml, "- id: T-{index}\n  title: Step {index}\n  status: pending");
        if index == 10 {
            let _ = writeln!(yaml, "  description: \"{final_yaml_escaped_desc}\"");
        }
        if index > 1 {
            let _ = writeln!(yaml, "  depends_on:\n  - T-{}", index - 1);
        }
    }
    yaml
}

fn measure_ten_task_final_prompt_len(
    plan_file: &std::path::Path,
    provider: &'static str,
    final_yaml_escaped_desc: &str,
    job_id: symbiote_kernel::JobId,
) -> Result<usize, Box<dyn Error>> {
    use symbiote_adapter_cli::{
        AnswerRule, PromptText, ResponseSchemaProfile, TaskRoute, TaskRouteKey,
        render_routed_job_prompt_for_profile,
    };
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::ROOT_SCOPE_ID;
    use symbiote_plan::{PlanFilter, PlanYaml, TaskBindingBody, TaskId, parse_plan_yaml};
    use symbiote_runtime::DispatchedJob;

    let plan_s = plan_file.to_str().ok_or("UTF-8")?;
    let probe_yaml = build_ten_task_chain_yaml("\\x01");
    fs::write(plan_file, &probe_yaml)?;
    let plan_path = symbiote::PlanPath::try_new(plan_s.to_owned())?;
    let probe_graph = parse_plan_yaml(&PlanYaml::try_new(probe_yaml)?)?;
    let probe_compiled = probe_graph.compile(PlanFilter::All)?;
    let (probe_router, probe_steps) =
        symbiote::build_plan_router(&plan_path, &probe_compiled, symbiote::ExecutionMode::DryRun)?;
    let probe_step = probe_steps
        .iter()
        .find(|step| step.task_id().map(TaskId::as_str) == Some("T-10"))
        .ok_or("missing T-10")?;
    let probe_key = TaskRouteKey::root(probe_step.transition_id(), probe_step.capability_id());
    let Some(TaskRoute::Cli(probe_route)) = probe_router.get(probe_key) else {
        return Err("missing CLI route for T-10".into());
    };
    let probe_instructions = probe_route.instructions().ok_or("missing instructions")?;

    let target_yaml = build_ten_task_chain_yaml(final_yaml_escaped_desc);
    let target_graph = parse_plan_yaml(&PlanYaml::try_new(target_yaml)?)?;
    let target_compiled = target_graph.compile(PlanFilter::All)?;
    let (target_binding, target_task) = target_compiled
        .bindings()
        .values()
        .find_map(|binding| match binding.body() {
            TaskBindingBody::Task(task) if task.task_id().as_str() == "T-10" => {
                Some((binding, task))
            }
            _ => None,
        })
        .ok_or("missing compiled T-10 binding")?;
    let target_desc = target_task.description().ok_or("missing T-10 description")?;
    let quoted_target = PromptText::quote_control_text(target_desc.as_str())
        .ok_or("expected control characters in T-10 description")?;
    let probe_marker = "Description (quoted): \"\\u{0001}\"\n";
    let target_line = format!("Description (quoted): {quoted_target}\n");
    assert!(
        probe_instructions.as_str().contains(probe_marker),
        "probe instructions must carry quoted control description"
    );
    let actual_instructions =
        PromptText::try_new(probe_instructions.as_str().replacen(probe_marker, &target_line, 1))?;

    let profile = if provider == "agy" {
        ResponseSchemaProfile::Standard
    } else {
        ResponseSchemaProfile::OpenAiStrict
    };
    let initial_context = Context::try_new(vec![format!("plan:{plan_s} filter:all")])?;
    let job = DispatchedJob {
        job_id,
        scope: ROOT_SCOPE_ID,
        transition: target_binding.transition_id(),
        input: EffectiveInput::new(target_binding.capability_id(), initial_context),
        deadline_epoch_ms: None,
    };
    let mut rendered =
        render_routed_job_prompt_for_profile(&job, &[], Some(&actual_instructions), profile);
    AnswerRule::DoneOrNotDone.append_to(&mut rendered);
    Ok(rendered.len())
}

fn build_exact_yaml_escaped_desc(delta: usize) -> String {
    let extra_ctrl = delta / 8;
    let extra_ascii = delta % 8;
    let mut out = String::with_capacity((1 + extra_ctrl) * 4 + extra_ascii);
    for _ in 0..=extra_ctrl {
        out.push_str("\\x01");
    }
    for _ in 0..extra_ascii {
        out.push('a');
    }
    out
}

fn assert_ten_task_desc_rejected_with_zero_spawns(
    plan: &std::path::Path,
    state: &std::path::Path,
    provider: &'static str,
    is_dry_run: bool,
    desc: &str,
    context_label: &str,
) -> Result<(), Box<dyn Error>> {
    let mode_label = if is_dry_run { "dry" } else { "exec" };
    fs::write(plan, build_ten_task_chain_yaml(desc))?;
    let (plan_s, state_s) = (plan.to_str().ok_or("UTF-8")?, state.to_str().ok_or("UTF-8")?);
    let command = if is_dry_run {
        parse_cli_args([
            "run-plan",
            plan_s,
            "--provider",
            provider,
            "--filter",
            "all",
            "--dry-run",
        ])?
    } else {
        parse_cli_args([
            "run-plan",
            plan_s,
            "--provider",
            provider,
            "--filter",
            "all",
            "--state-dir",
            state_s,
        ])?
    };
    let CliCommand::RunPlan(options) = command else {
        return Err("not run-plan".into());
    };
    let mut prompts = Vec::new();
    let res = execute_plan_with_spawner(
        &options,
        EmptyDeltaCaptureProvider { provider_name: provider, captured_prompts: &mut prompts },
        |_| {},
        |_| {},
    );
    assert!(
        matches!(res, Err(AppError::InvalidConfig { field: "instructions", .. })),
        "{provider} ({mode_label}, {context_label}): {res:?}"
    );
    assert!(prompts.is_empty(), "{provider} ({mode_label}, {context_label}) must spawn zero tasks");
    Ok(())
}

fn provider_max_prompt_bytes(provider: &str) -> usize {
    match provider {
        "agy" => symbiote_adapter_cli::MAX_AGY_PRINT_PROMPT_BYTES,
        _ => symbiote_adapter_cli::MAX_PROMPT_BYTES,
    }
}

fn assert_ten_task_job_id_overflow_zero_spawns(
    provider: &'static str,
    is_dry_run: bool,
) -> Result<(), Box<dyn Error>> {
    use symbiote_kernel::JobId;

    let provider_limit = provider_max_prompt_bytes(provider);
    let mode_label = if is_dry_run { "dry" } else { "exec" };
    let root = OwnedTempDir::create(&format!("symbiote-ten-overflow-{mode_label}-{provider}"))?;
    let (plan, state) = (root.path().join("plan.yaml"), root.path().join("state"));
    let base_len_job_1 =
        measure_ten_task_final_prompt_len(&plan, provider, "\\x01", JobId::const_new::<1>())?;
    let base_len_job_10 =
        measure_ten_task_final_prompt_len(&plan, provider, "\\x01", JobId::const_new::<10>())?;
    assert_eq!(base_len_job_10, base_len_job_1 + 1, "{provider}: JobId(10) adds 1 byte");

    let delta_job_1 = provider_limit - base_len_job_1;
    let overflow_desc = build_exact_yaml_escaped_desc(delta_job_1);
    assert_eq!(
        measure_ten_task_final_prompt_len(
            &plan,
            provider,
            &overflow_desc,
            JobId::const_new::<1>()
        )?,
        provider_limit,
        "{provider}: overflow_desc at JobId(1) must render to exact provider limit"
    );
    assert_eq!(
        measure_ten_task_final_prompt_len(
            &plan,
            provider,
            &overflow_desc,
            JobId::const_new::<10>()
        )?,
        provider_limit + 1,
        "{provider}: overflow_desc at JobId(10) must render to provider limit + 1"
    );
    assert_ten_task_desc_rejected_with_zero_spawns(
        &plan,
        &state,
        provider,
        is_dry_run,
        &overflow_desc,
        "JobId(10) overflow",
    )?;

    // One-byte-over companion to the worst-case JobId::MAX budget: fits at 18 digits,
    // overflows by 1 byte at 19-digit JobId::MAX, and must reject with zero spawns.
    let base_len_job_max = measure_ten_task_final_prompt_len(&plan, provider, "\\x01", JobId::MAX)?;
    let one_over_fit_desc = build_exact_yaml_escaped_desc(provider_limit - base_len_job_max + 1);
    assert_eq!(
        measure_ten_task_final_prompt_len(
            &plan,
            provider,
            &one_over_fit_desc,
            JobId::const_new::<999_999_999_999_999_999>(),
        )?,
        provider_limit,
        "{provider}: one_over_fit_desc must still fit at 18-digit JobId"
    );
    assert_eq!(
        measure_ten_task_final_prompt_len(&plan, provider, &one_over_fit_desc, JobId::MAX)?,
        provider_limit + 1,
        "{provider}: one_over_fit_desc at JobId::MAX must render to provider limit + 1"
    );
    assert_ten_task_desc_rejected_with_zero_spawns(
        &plan,
        &state,
        provider,
        is_dry_run,
        &one_over_fit_desc,
        "JobId::MAX + 1 overflow",
    )
}

fn assert_ten_task_worst_case_budget_completes(
    provider: &'static str,
) -> Result<(), Box<dyn Error>> {
    use symbiote_kernel::JobId;

    let provider_limit = provider_max_prompt_bytes(provider);
    let root = OwnedTempDir::create(&format!("symbiote-ten-fit-{provider}"))?;
    let (plan, state) = (root.path().join("plan.yaml"), root.path().join("state"));
    let base_len_job_1 =
        measure_ten_task_final_prompt_len(&plan, provider, "\\x01", JobId::const_new::<1>())?;
    let base_len_job_max = measure_ten_task_final_prompt_len(&plan, provider, "\\x01", JobId::MAX)?;
    assert_eq!(base_len_job_max, base_len_job_1 + 18, "{provider}: max JobId adds 18 bytes");
    let fit_desc = build_exact_yaml_escaped_desc(provider_limit - base_len_job_max);
    assert_eq!(
        measure_ten_task_final_prompt_len(&plan, provider, &fit_desc, JobId::MAX)?,
        provider_limit,
        "{provider}: fit_desc at JobId::MAX must render to exact provider limit"
    );
    fs::write(&plan, build_ten_task_chain_yaml(&fit_desc))?;
    let (plan_s, state_s) = (plan.to_str().ok_or("UTF-8")?, state.to_str().ok_or("UTF-8")?);

    let dry_cmd = parse_cli_args([
        "run-plan",
        plan_s,
        "--provider",
        provider,
        "--filter",
        "all",
        "--dry-run",
    ])?;
    let CliCommand::RunPlan(dry_opts) = dry_cmd else {
        return Err("not run-plan".into());
    };
    let mut dry_prompts = Vec::new();
    let dry_res = execute_plan_with_spawner(
        &dry_opts,
        EmptyDeltaCaptureProvider { provider_name: provider, captured_prompts: &mut dry_prompts },
        |_| {},
        |_| {},
    );
    assert!(matches!(dry_res, Ok(PlanExecutionOutput::DryRun(_))), "{provider}: {dry_res:?}");
    assert_eq!(dry_prompts, Vec::<String>::new());

    let exec_cmd = parse_cli_args([
        "run-plan",
        plan_s,
        "--provider",
        provider,
        "--filter",
        "all",
        "--state-dir",
        state_s,
    ])?;
    let CliCommand::RunPlan(exec_opts) = exec_cmd else {
        return Err("not run-plan".into());
    };
    let mut exec_prompts = Vec::new();
    let exec_res = execute_plan_with_spawner(
        &exec_opts,
        EmptyDeltaCaptureProvider { provider_name: provider, captured_prompts: &mut exec_prompts },
        |_| {},
        |_| {},
    );
    assert!(matches!(exec_res, Ok(PlanExecutionOutput::Executed(_))), "{provider}: {exec_res:?}");
    assert_eq!(exec_prompts.len(), 10, "{provider}: all 10 tasks must run");
    assert!(
        exec_prompts[9].contains("Execute Symbiote Job 10 in ScopeInstance 1."),
        "{provider}: tenth task must receive JobId 10"
    );
    assert_eq!(
        exec_prompts[9].len(),
        provider_limit - 17,
        "{provider}: tenth task at JobId(10) must be 17 bytes below provider limit"
    );
    let status = inspect_session_status(exec_opts.state_dir.as_ref().ok_or("state dir")?)?;
    assert_eq!(
        status.jobs.iter().map(|job| job.phase).collect::<Vec<_>>(),
        vec![JobPhase::Succeeded; 10],
        "{provider}: all 10 jobs must succeed"
    );
    Ok(())
}

/// Bound to `spec/features/app.feature` (`@APP-53`).
#[test]
fn rejects_ten_task_chain_job_id_width_overflow_before_spawning_for_agy_and_codex()
-> Result<(), Box<dyn Error>> {
    for provider in ["agy", "codex"] {
        for is_dry_run in [true, false] {
            assert_ten_task_job_id_overflow_zero_spawns(provider, is_dry_run)?;
        }
        assert_ten_task_worst_case_budget_completes(provider)?;
    }
    Ok(())
}

fn assert_resumes_raw_control_bindings_for_provider(
    provider: &'static str,
    yaml: &str,
) -> Result<(), Box<dyn Error>> {
    let root = OwnedTempDir::create(&format!("symbiote-ctrl-resume-{provider}"))?;
    let (plan, state) = (root.path().join("plan.yaml"), root.path().join("state"));
    fs::write(&plan, yaml)?;
    let (plan_s, state_s) = (plan.to_str().ok_or("UTF-8")?, state.to_str().ok_or("UTF-8")?);

    let initial_cmd = parse_cli_args([
        "run-plan",
        plan_s,
        "--provider",
        provider,
        "--capacity",
        "1",
        "--max-ticks",
        "2",
        "--state-dir",
        state_s,
    ])?;
    let CliCommand::RunPlan(initial_opts) = initial_cmd else {
        return Err("not run-plan".into());
    };
    let mut initial_prompts = Vec::new();
    let initial_res = execute_plan_with_spawner(
        &initial_opts,
        CaptureProvider { provider_name: provider, captured_prompts: &mut initial_prompts },
        |_| {},
        |_| {},
    );
    assert!(
        matches!(initial_res, Err(AppError::TickBudgetExceeded { .. })),
        "{provider}: {initial_res:?}"
    );
    assert_eq!(initial_prompts.len(), 1, "{provider}: T-A runs before budget pauses");
    assert!(initial_prompts[0].contains("plan task `T-A`"), "{provider}");
    let initial_state_dir = initial_opts.state_dir.as_ref().ok_or("no state directory")?;
    let initial_status = inspect_session_status(initial_state_dir)?;
    assert_eq!(
        initial_status.jobs.iter().map(|job| job.phase).collect::<Vec<_>>(),
        vec![JobPhase::Succeeded],
        "{provider}: T-A succeeded before pause"
    );

    let bindings_raw = fs::read_to_string(state.join("plan_bindings.json"))?;
    let bindings_json: serde_json::Value = serde_json::from_str(&bindings_raw)?;
    let entries = bindings_json["bindings"].as_array().ok_or("bindings array")?;
    let b_desc = entries
        .iter()
        .find(|entry| entry["task_id"].as_str() == Some("T-B"))
        .and_then(|entry| entry["description"].as_str());
    assert_eq!(b_desc, Some("Handle a\0b and \\0 and \x1b"), "{provider}");

    let resume_cmd = parse_cli_args([
        "run-plan",
        plan_s,
        "--provider",
        provider,
        "--capacity",
        "1",
        "--state-dir",
        state_s,
        "--resume",
    ])?;
    let CliCommand::RunPlan(resume_opts) = resume_cmd else {
        return Err("not run-plan".into());
    };
    let mut resumed_prompts = Vec::new();
    let resume_res = execute_plan_with_spawner(
        &resume_opts,
        CaptureProvider { provider_name: provider, captured_prompts: &mut resumed_prompts },
        |_| {},
        |_| {},
    );
    assert!(
        matches!(resume_res, Ok(PlanExecutionOutput::Executed(_))),
        "{provider}: {resume_res:?}"
    );
    assert_eq!(resumed_prompts.len(), 1, "{provider}: only T-B runs on resume");
    assert!(resumed_prompts[0].contains("plan task `T-B`"), "{provider}");
    assert!(
        resumed_prompts[0]
            .contains("Description (quoted): \"Handle a\\0b and \\\\0 and \\u{001b}\"\n"),
        "{provider}: {}",
        resumed_prompts[0]
    );
    assert!(!resumed_prompts[0].contains('\0'), "{provider}");
    let state_dir = resume_opts.state_dir.as_ref().ok_or("no state directory")?;
    let status = inspect_session_status(state_dir)?;
    assert_eq!(
        status.jobs.iter().map(|job| job.phase).collect::<Vec<_>>(),
        vec![JobPhase::Succeeded, JobPhase::Succeeded],
        "{provider}"
    );
    Ok(())
}

/// Bound to `spec/features/app.feature` (`@APP-53`).
#[test]
fn resumes_session_with_persisted_raw_control_plan_bindings_without_plan_drift()
-> Result<(), Box<dyn Error>> {
    let yaml = "\
tasks:
- id: T-A
  title: Alpha
  status: pending
- id: T-B
  title: Bravo
  description: \"Handle a\\0b and \\\\0 and \\x1b\"
  status: pending
  depends_on:
  - T-A
";
    for provider in ["agy", "codex"] {
        assert_resumes_raw_control_bindings_for_provider(provider, yaml)?;
    }
    Ok(())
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

    let root = OwnedTempDir::create("symbiote-fork")?;
    let plan = root.path().join("plan.yaml");
    fs::write(&plan, PLAN)?;
    let state = root.path().join("state");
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
