//! `run-plan` with a task that takes as long as real work does, in simulated time.

use std::fs;
use std::sync::Arc;

use serde_json::json;
use symbiote::execute_plan_with_ports;
use symbiote_adapter_cli::{
    CommandSpec, ProcessError, ProcessExit, ProcessOutput, ProcessSpawner, SpawnedProcess,
};
use symbiote_runtime::{ClockPort as _, ManualClock};

use super::{AppDstPorts, ScratchDir, parse_run_plan_opts};

/// A provider that answers after `minutes`.
struct Slow {
    minutes: u64,
    clock: Arc<ManualClock>,
}

struct Working {
    ends_at_ms: u64,
    clock: Arc<ManualClock>,
}

impl ProcessSpawner for Slow {
    type Handle = Working;

    fn spawn(&mut self, _: &CommandSpec) -> Result<Working, ProcessError> {
        let ends_at_ms = self.clock.now_epoch_millis().as_millis() + self.minutes * 60_000;
        Ok(Working { ends_at_ms, clock: Arc::clone(&self.clock) })
    }
}

impl SpawnedProcess for Working {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        let answer = json!({
            "status": "SUCCESS",
            "structured_output": { "outcome": 1, "context_delta": ["done"] }
        });
        let ended = self.clock.now_epoch_millis().as_millis() >= self.ends_at_ms;
        Ok(ended.then(|| ProcessOutput::new(ProcessExit::SUCCESS, answer.to_string(), "")))
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Ok(())
    }
}

/// Run a plan with one task of `minutes`, and return if it ended well and the lines on failures.
fn run_task_of(minutes: u64) -> Result<(bool, String), String> {
    let scratch = ScratchDir::new("long-task")?;
    let plan = scratch.path().join("plan.yaml");
    fs::write(&plan, "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n")
        .map_err(|error| format!("write plan: {error}"))?;
    let plan = plan.to_str().ok_or("non-utf8 plan")?;
    let opts = parse_run_plan_opts(&["run-plan", plan, "--poll-ms", "10000"])?;
    let ports = AppDstPorts::new(scratch.path(), 1_700_000_000_000);
    let mut lines = String::new();
    let ended = execute_plan_with_ports(
        &opts,
        Slow { minutes, clock: Arc::clone(&ports.clock) },
        ports.clock.as_ref(),
        &ports.temp_id,
        &ports.drain_wait,
        &ports.interrupt,
        |line| {
            if line.contains("job_failed") {
                lines += line;
            }
        },
    );
    Ok((ended.is_ok(), lines))
}

/// Known flaw: `T-BUG-PLAN-TASK-HAS-FIVE-MINUTES`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "a task of twenty minutes cannot end")]
fn a_task_may_take_twenty_minutes() {
    let short = run_task_of(4);
    assert!(matches!(short, Ok((true, _))), "four minutes: {short:?}");
    let long = run_task_of(20);
    assert!(long.is_ok(), "setup: {long:?}");
    assert!(matches!(long, Ok((true, _))), "a task of twenty minutes cannot end: {long:?}");
}
