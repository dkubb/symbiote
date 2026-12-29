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
            "structured_output": { "outcome": 1, "context_delta": ["done"] },
            "usage": {
                "input_tokens": 1200, "output_tokens": 300, "thinking_tokens": 100,
                "cache_read_tokens": 800, "total_tokens": 1500
            }
        });
        let ended = self.clock.now_epoch_millis().as_millis() >= self.ends_at_ms;
        Ok(ended.then(|| ProcessOutput::new(ProcessExit::SUCCESS, answer.to_string(), "")))
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Ok(())
    }
}

/// Run a plan with one task of `minutes`, and return if it ended well and the lines of `event`.
fn run_task_of(minutes: u64, poll_ms: &str, event: &str) -> Result<(bool, Vec<String>), String> {
    let scratch = ScratchDir::new("long-task")?;
    let plan = scratch.path().join("plan.yaml");
    fs::write(&plan, "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n")
        .map_err(|error| format!("write plan: {error}"))?;
    let plan = plan.to_str().ok_or("non-utf8 plan")?;
    let opts = parse_run_plan_opts(&["run-plan", plan, "--poll-ms", poll_ms])?;
    let ports = AppDstPorts::new(scratch.path(), 1_700_000_000_000);
    let mut lines = Vec::new();
    let ended = execute_plan_with_ports(
        &opts,
        Slow { minutes, clock: Arc::clone(&ports.clock) },
        ports.clock.as_ref(),
        &ports.temp_id,
        &ports.drain_wait,
        &ports.interrupt,
        |line| {
            if line.contains(event) {
                lines.push(line.to_owned());
            }
        },
    );
    Ok((ended.is_ok(), lines))
}

/// Known flaw: `T-BUG-PLAN-TASK-HAS-FIVE-MINUTES`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "a task of twenty minutes cannot end")]
fn a_task_may_take_twenty_minutes() {
    let short = run_task_of(4, "10000", "job_failed");
    assert!(matches!(short, Ok((true, _))), "four minutes: {short:?}");
    let long = run_task_of(20, "10000", "job_failed");
    assert!(long.is_ok(), "setup: {long:?}");
    assert!(matches!(long, Ok((true, _))), "a task of twenty minutes cannot end: {long:?}");
}

/// Known flaw: `T-BUG-TELEMETRY-FLOODS-OUTPUT`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "a silent worker gave more than one line for each second")]
fn a_silent_worker_gives_few_lines() {
    let ran = run_task_of(4, "50", "worker_telemetry");
    let Ok((true, lines)) = ran else {
        return;
    };
    assert!(lines.len() <= 4 * 60, "a silent worker gave more than one line for each second");
}

/// The answer of the provider says how many tokens it took.
///
/// Known flaw: `T-BUG-TOKENS-OF-CLI-PROVIDERS-ARE-LOST`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "no line has the tokens of the worker")]
fn the_tokens_of_a_worker_are_reported() {
    let ran = run_task_of(1, "10000", "\"total_tokens\":1500");
    let Ok((true, lines)) = ran else {
        return;
    };
    assert!(!lines.is_empty(), "no line has the tokens of the worker");
}
