//! `run-plan` with a task that takes as long as real work does, in simulated time.

use std::fs;
use std::sync::Arc;

use serde_json::{Value, json};
use symbiote::{AppError, PlanExecutionOutput, execute_plan_with_ports};
use symbiote_adapter_cli::{
    CommandSpec, ExitCode, ProcessError, ProcessExit, ProcessOutput, ProcessSpawner, SpawnedProcess,
};
use symbiote_runtime::{ClockPort as _, ManualClock};

use super::{AppDstPorts, ScratchDir, parse_run_plan_opts};

/// Each worker leaves a change but hangs. The first stop request is inconclusive.
struct HangingWorkers<'a> {
    prompts: &'a mut Vec<String>,
    confirmed: Arc<std::sync::atomic::AtomicUsize>,
    pass_on: usize,
}

struct DelayedStop {
    gate: Option<ProcessOutput>,
    confirmed: Arc<std::sync::atomic::AtomicUsize>,
    stopping: bool,
}

impl SpawnedProcess for DelayedStop {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(self.gate.take())
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        if !self.stopping {
            self.stopping = true;
            return Err(ProcessError::UnconfirmedTermination("still writing".to_owned()));
        }
        self.confirmed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

impl ProcessSpawner for HangingWorkers<'_> {
    type Handle = DelayedStop;

    fn spawn(&mut self, spec: &CommandSpec) -> Result<DelayedStop, ProcessError> {
        let stopped = self.confirmed.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(stopped, self.prompts.len(), "the previous worker still owns the directory");
        let gate = match spec.program.as_str() {
            "agy" => {
                self.prompts.push(format!(
                    "{}\n{}",
                    spec.args.as_slice().join(" "),
                    spec.stdin.as_str()
                ));
                None
            }
            "check" if stopped == self.pass_on => {
                Some(ProcessOutput::new(ProcessExit::SUCCESS, "", ""))
            }
            "check" => Some(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::new(1)),
                "incomplete",
                "missing test",
            )),
            _ => return Err(ProcessError::NoScriptedResponse),
        };
        Ok(DelayedStop { gate, confirmed: Arc::clone(&self.confirmed), stopping: false })
    }
}

/// Bound to `spec/features/app.feature` (`@APP-52`).
#[test]
fn the_gate_waits_for_the_worker_and_spends_only_the_configured_tries() -> Result<(), String> {
    for pass_on in 1..=3 {
        let scratch = ScratchDir::new("timeout-gate")?;
        let plan = scratch.path().join("plan.yaml");
        let state = scratch.path().join("state");
        fs::write(&plan, "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n")
            .map_err(|e| e.to_string())?;
        let opts = parse_run_plan_opts(&[
            "run-plan",
            plan.to_str().ok_or("plan")?,
            "--state-dir",
            state.to_str().ok_or("state")?,
            "--poll-ms",
            "5000",
            "--task-timeout",
            "PT4S",
            "--gate-cmd",
            "check",
            "--max-task-tries",
            "2",
        ])?;
        let ports = AppDstPorts::new(scratch.path(), 1_700_000_000_000);
        let mut prompts = Vec::new();
        let mut notices = Vec::new();
        let result = execute_plan_with_ports(
            &opts,
            HangingWorkers { prompts: &mut prompts, confirmed: Arc::default(), pass_on },
            ports.clock.as_ref(),
            &ports.temp_id,
            &ports.drain_wait,
            &ports.interrupt,
            |line| {
                let event: Value = serde_json::from_str(line).expect("progress JSON");
                if event["failure_class"] == "timed_out" {
                    notices.push(event);
                }
            },
        );

        let tries = pass_on.min(2);
        assert_eq!(prompts.len(), tries);
        assert_eq!(notices.len(), tries);
        assert_eq!(ports.clock.now().as_millis(), 4050 * u64::try_from(tries).expect("tries"));
        if let Some(second) = prompts.get(1) {
            assert!(second.contains("continue from where the previous worker stopped"));
            assert!(second.contains("missing test"));
            assert!(second.contains("incomplete"));
        }
        let notice = "Worker 1 timed out at the hard limit (--task-timeout PT4S) without reporting done. Work may be unfinished.";
        let expected: Value =
            serde_json::from_str(include_str!("../../fixtures/gated_timeout_v1.json"))
                .map_err(|e| e.to_string())?;
        assert_eq!(notices[0], expected);
        let records = |name: &str| -> Result<Vec<Value>, String> {
            fs::read_to_string(state.join(name))
                .map_err(|e| e.to_string())?
                .lines()
                .map(|line| serde_json::from_str(line).map_err(|e| e.to_string()))
                .collect()
        };
        let events = records("event_log.jsonl")?;
        let work = &events[4]["event"]["payload"]["JobSucceeded"];
        assert_eq!(work["job"], 1);
        assert_eq!(work["output_context_id"], notices[0]["output_context_id"]);
        let contexts = records("contexts.jsonl")?;
        let context = contexts
            .iter()
            .find(|row| row["id"] == work["output_context_id"])
            .ok_or("missing work context")?;
        assert_eq!(context["context"][1], notice);
        if pass_on <= 2 {
            let Ok(PlanExecutionOutput::Executed(summary)) = result else {
                return Err(format!("did not complete: {result:?}"));
            };
            assert_eq!(summary.final_context.items()[1], notice);
            assert_eq!(
                summary.final_context.items().last().expect("gate"),
                &format!("gate_passed task=T-A try={tries}/2 commands=1")
            );
        } else {
            assert!(
                matches!(result, Err(AppError::InvalidConfig { field: "max_task_tries", detail })
                if detail.contains("timed out") && detail.contains("gate rejected"))
            );
        }
    }
    Ok(())
}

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
