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

/// Real work, such as a fix with its tests, takes longer than five minutes.
#[test]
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

#[test]
fn a_task_that_passes_thirty_minutes_warns_once_and_can_finish() -> Result<(), String> {
    let (ended, warnings) = run_task_of(31, "60000", "task_soft_limit")?;
    assert!(ended);
    assert_eq!(warnings.len(), 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&warnings[0]).expect("progress JSON"),
        json!({
            "format_version": 1,
            "event": "task_soft_limit",
            "job_id": 1,
            "task_id": "T-A",
            "try_number": 1,
            "soft_limit": "PT30M",
            "hard_limit": "PT1H",
        })
    );
    Ok(())
}

#[test]
fn the_default_poll_budget_allows_the_worker_to_reach_the_hard_limit() -> Result<(), String> {
    let (ended, failures) = run_task_of(61, "50", "job_failed")?;
    assert!(!ended);
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(failures[0].contains("\"reason\":\"timed_out\""));
    assert!(failures[0].contains("--task-timeout PT1H"));
    Ok(())
}

/// The first gate times out. The next try passes.
struct RetryOnce<'a> {
    worker: Slow,
    limits: &'a mut Vec<(String, u16)>,
}

impl ProcessSpawner for RetryOnce<'_> {
    type Handle = Working;

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Working, ProcessError> {
        self.worker.spawn(spec)
    }

    fn spawn_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: symbiote_adapter_cli::CliTimeoutSecs,
    ) -> Result<Working, ProcessError> {
        self.limits.push((spec.program.as_str().to_owned(), timeout.as_u16()));
        if self.limits.len() == 2 {
            return Err(ProcessError::TimedOut { timeout });
        }
        self.spawn(spec)
    }
}

#[test]
fn each_try_warns_once_and_continues_to_its_gate() -> Result<(), String> {
    let scratch = ScratchDir::new("long-retry")?;
    let plan = scratch.path().join("plan.yaml");
    fs::write(&plan, "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n")
        .map_err(|error| format!("write plan: {error}"))?;
    let opts = parse_run_plan_opts(&[
        "run-plan",
        plan.to_str().ok_or("plan path")?,
        "--poll-ms",
        "10000",
        "--task-timeout",
        "PT10M",
        "--gate-cmd",
        "true",
    ])?;
    let ports = AppDstPorts::new(scratch.path(), 1_700_000_000_000);
    let mut limits = Vec::new();
    let mut warnings = Vec::new();
    let result = execute_plan_with_ports(
        &opts,
        RetryOnce {
            worker: Slow { minutes: 7, clock: Arc::clone(&ports.clock) },
            limits: &mut limits,
        },
        ports.clock.as_ref(),
        &ports.temp_id,
        &ports.drain_wait,
        &ports.interrupt,
        |line| {
            if line.contains("\"task_soft_limit\"") {
                warnings
                    .push(serde_json::from_str::<serde_json::Value>(line).expect("progress JSON"));
            }
        },
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(limits, ["agy", "true", "agy", "true"].map(|name| (name.to_owned(), 600)));
    assert_eq!(warnings.len(), 2);
    for (warning, attempt) in warnings.iter().zip(1..=2) {
        assert_eq!(warning["task_id"], "T-A");
        assert_eq!(warning["try_number"], attempt);
        assert_eq!(warning["soft_limit"], "PT5M");
        assert_eq!(warning["hard_limit"], "PT10M");
    }
    Ok(())
}
