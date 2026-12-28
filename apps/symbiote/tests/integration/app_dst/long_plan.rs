//! `run-plan` over a long chain of tasks, each with an answer of ordinary size.
//!
//! The results of all earlier tasks are part of the prompt of a later task, so the prompt grows
//! with the chain. The plan must still end.

use std::fmt::Write as _;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;
use symbiote::execute_plan_with_spawner;
use symbiote_adapter_cli::{
    CommandSpec, ProcessError, ProcessExit, ProcessOutput, ProcessSpawner, SpawnedProcess,
};

use super::{ScratchDir, parse_run_plan_opts};

struct Ready(Option<ProcessOutput>);

impl SpawnedProcess for Ready {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(self.0.take())
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Ok(())
    }
}

/// Answers each task with `bytes` of text.
struct Answers<'a> {
    bytes: usize,
    started: &'a AtomicUsize,
}

impl ProcessSpawner for Answers<'_> {
    type Handle = Ready;

    fn spawn(&mut self, _: &CommandSpec) -> Result<Ready, ProcessError> {
        let number = self.started.fetch_add(1, Ordering::Relaxed);
        let text = format!("{number:<width$}", width = self.bytes);
        let answer = json!({
            "status": "SUCCESS",
            "structured_output": { "outcome": 1, "context_delta": [text] }
        });
        let output = ProcessOutput::new(ProcessExit::SUCCESS, answer.to_string(), String::new());
        Ok(Ready(Some(output)))
    }
}

/// Run a chain of `tasks`, and return how many started and how the run ended.
fn run_chain(tasks: usize, bytes: usize) -> Result<(usize, Result<(), String>), String> {
    let scratch = ScratchDir::new("long-plan")?;
    let path = scratch.path().join("plan.yaml");
    let mut plan = "tasks:\n".to_owned();
    for task in 1..=tasks {
        let _ = writeln!(plan, "- id: T-{task}\n  title: Task {task}\n  status: pending");
        if task > 1 {
            let _ = writeln!(plan, "  depends_on:\n  - T-{}", task - 1);
        }
    }
    fs::write(&path, plan).map_err(|error| format!("write plan: {error}"))?;
    let opts = parse_run_plan_opts(&["run-plan", path.to_str().ok_or("non-utf8 plan")?])?;
    let started = AtomicUsize::new(0);
    let answers = Answers { bytes, started: &started };
    let ended = execute_plan_with_spawner(&opts, answers, |_| {}, |_| {});
    Ok((started.into_inner(), ended.map(drop).map_err(|error| error.to_string())))
}

/// Known flaw: `T-BUG-LONG-PLAN-OUTGROWS-PROMPT`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "the plan stopped before its last task")]
fn a_long_chain_of_ordinary_answers_ends() {
    assert_eq!(run_chain(60, 1_000), Ok((60, Ok(()))), "short answers");
    let long = run_chain(60, 2_500);
    assert!(long.is_ok(), "setup: {long:?}");
    assert_eq!(long, Ok((60, Ok(()))), "the plan stopped before its last task");
}
