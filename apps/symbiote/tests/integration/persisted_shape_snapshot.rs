//! Persisted-shape snapshot test locking durable `FormatVersion` 2 `plan_bindings.json` schema.
//!
//! Any addition, removal, or rename of serialized `PlanBindings` / `PlanBinding`
//! fields fails this test loudly until `FormatVersion` is bumped and the snapshot updated.

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fs;
use std::sync::Arc;

use serde_json::{Value, json};
use symbiote::{
    CatalogMode, CliProviderChoice, ExecutionMode, MaxBlockedPolls, MaxTicks, OutputFormat,
    PlanExecutionOutput, PlanFilterMode, PlanPath, PollIntervalMs, ResumeMode, RunPlanOptions,
    StateDirPath, execute_plan_with_spawner_and_clock,
};
use symbiote_adapter_cli::{CliExecutionMode, FakeProcessRunner, ThreadedProcessSpawner};
use symbiote_atlas::ModelName;
use symbiote_runtime::{FormatVersion, ManualClock};
use symbiote_scheduler::Capacity;

fn sorted_object_keys(value: &Value) -> Vec<String> {
    let mut keys: Vec<String> =
        value.as_object().map_or_default(|map| map.keys().cloned().collect());
    keys.sort();
    keys
}

fn run_diamond_plan_for_snapshot(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let left_dir = dir.join("wt-left");
    let right_dir = dir.join("wt-right");
    fs::create_dir_all(&left_dir).ok()?;
    fs::create_dir_all(&right_dir).ok()?;
    let left_str = fs::canonicalize(&left_dir).ok()?.to_str()?.to_owned();
    let right_str = fs::canonicalize(&right_dir).ok()?.to_str()?.to_owned();

    // Two parallel roots force PlanFork, Task, and PlanJoin bindings to all serialize.
    let plan_file = dir.join("plan.yaml");
    fs::write(
        &plan_file,
        format!(
            "tasks:\n\
             \x20 - id: T-A\n\
             \x20   title: Branch A\n\
             \x20   description: Snapshot A\n\
             \x20   status: pending\n\
             \x20   git_branch: feat/a\n\
             \x20   git_worktree_path: {left_str}\n\
             \x20 - id: T-B\n\
             \x20   title: Branch B\n\
             \x20   description: Snapshot B\n\
             \x20   status: pending\n\
             \x20   git_branch: feat/b\n\
             \x20   git_worktree_path: {right_str}\n"
        ),
    )
    .ok()?;

    let state_path = dir.join("state");
    let state_dir = StateDirPath::try_new(state_path.to_str()?.to_owned()).ok()?;
    let opts = RunPlanOptions {
        plan_path: PlanPath::try_new(plan_file.to_str()?.to_owned()).ok()?,
        provider: CliProviderChoice::Codex,
        model: Some(ModelName::try_new("gpt-5".to_owned()).ok()?),
        worker_mode: CliExecutionMode::ReadOnly,
        catalog: CatalogMode::None,
        filter: PlanFilterMode::All,
        capacity: Capacity::const_new::<2>(),
        max_ticks: MaxTicks::const_new::<64>(),
        poll_ms: PollIntervalMs::const_new::<1>(),
        max_blocked_polls: MaxBlockedPolls::const_new::<200>(),
        execution_mode: ExecutionMode::Execute,
        state_dir: Some(state_dir),
        resume: ResumeMode::Fresh,
        format: OutputFormat::Json,
    };

    let mut runner = FakeProcessRunner::new();
    for note in ["done-a", "done-b"] {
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

    let out = execute_plan_with_spawner_and_clock(
        &opts,
        ThreadedProcessSpawner::new(runner),
        Arc::new(ManualClock::new()),
        std::thread::sleep,
        |_| {},
    )
    .ok()?;
    assert!(matches!(out, PlanExecutionOutput::Executed(_)));
    Some(state_path.join("plan_bindings.json"))
}

#[test]
fn plan_bindings_persisted_shape_snapshot() {
    let checked = (|| -> Option<()> {
        assert_eq!(FormatVersion::CURRENT.as_u16(), 2);

        let dir = std::env::temp_dir()
            .join(format!("symbiote-snapshot-plan-bindings-{}", std::process::id()));
        drop(fs::remove_dir_all(&dir));
        let bindings_path = run_diamond_plan_for_snapshot(&dir)?;

        let persisted: Value = serde_json::from_slice(&fs::read(bindings_path).ok()?).ok()?;
        assert_eq!(
            sorted_object_keys(&persisted),
            vec![
                "base_dir",
                "bindings",
                "capacity",
                "catalog",
                "filter",
                "format_version",
                "model",
                "provider",
                "worker_mode",
            ]
        );
        assert_eq!(persisted["format_version"], Value::from(FormatVersion::CURRENT.as_u16()));

        let bindings = persisted["bindings"].as_array()?;
        let mut kinds = BTreeSet::new();
        for binding in bindings {
            assert_eq!(
                sorted_object_keys(binding),
                vec![
                    "capability_id",
                    "description",
                    "git_branch",
                    "kind",
                    "task_id",
                    "title",
                    "transition_id",
                    "working_dir",
                ]
            );
            let _ = kinds.insert(binding["kind"].as_str()?.to_owned());
        }
        assert_eq!(
            kinds,
            BTreeSet::from(["plan_fork".to_owned(), "plan_join".to_owned(), "task".to_owned()])
        );

        drop(fs::remove_dir_all(&dir));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
