//! `run-plan` with a provider that does the first task and then fails, as a service may do.

use std::fs;
use std::path::Path;

use serde_json::json;
use symbiote::{AppError, execute_plan_with_spawner};
use symbiote_adapter_cli::{
    CommandSpec, ExitCode, ProcessError, ProcessExit, ProcessOutput, ProcessSpawner, SpawnedProcess,
};

use super::{ScratchDir, parse_run_plan_opts};

const PLAN: &str = "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n- id: T-B\n  title: Bravo\n  status: pending\n  depends_on:\n  - T-A\n";

struct Ready(Option<ProcessOutput>);

impl SpawnedProcess for Ready {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(self.0.take())
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Ok(())
    }
}

/// Does each task, but refuses `times` starts after the first with `reason` on stderr.
struct Fails<'a> {
    times: usize,
    reason: &'a str,
    starts: &'a mut usize,
}

impl ProcessSpawner for Fails<'_> {
    type Handle = Ready;

    fn spawn(&mut self, _: &CommandSpec) -> Result<Ready, ProcessError> {
        *self.starts += 1;
        let output = if (2..2 + self.times).contains(self.starts) {
            let exit = ProcessExit::Exited(ExitCode::const_new::<1>());
            ProcessOutput::new(exit, String::new(), self.reason.to_owned())
        } else {
            let answer = json!({
                "status": "SUCCESS",
                "structured_output": { "outcome": 1, "context_delta": ["done"] }
            });
            ProcessOutput::new(ProcessExit::SUCCESS, answer.to_string(), String::new())
        };
        Ok(Ready(Some(output)))
    }
}

/// Run the plan with a provider that fails `times`, and resume it up to `resumes` times.
///
/// Returns the starts of the provider, how the last run ended, and what `look` finds in the state
/// directory.
fn run_with_failure<T>(
    reason: &str,
    times: usize,
    resumes: usize,
    look: impl FnOnce(&Path) -> Result<T, String>,
) -> Result<(usize, Result<(), AppError>, T), String> {
    let scratch = ScratchDir::new("provider-failure")?;
    let (plan, state) = (scratch.path().join("plan.yaml"), scratch.path().join("state"));
    fs::write(&plan, PLAN).map_err(|error| format!("write plan: {error}"))?;
    let args = [
        "run-plan",
        plan.to_str().ok_or("non-utf8 plan")?,
        "--state-dir",
        state.to_str().ok_or("non-utf8 state")?,
    ];
    let mut starts = 0;
    let mut run = |extra: &[&str]| -> Result<Result<(), AppError>, String> {
        let opts = parse_run_plan_opts(&[&args, extra].concat())?;
        let provider = Fails { times, reason, starts: &mut starts };
        Ok(execute_plan_with_spawner(&opts, provider, |_| {}, |_| {}).map(drop))
    };
    let mut ended = run(&[])?;
    for _ in 0..resumes {
        if ended.is_err() {
            ended = run(&["--resume"])?;
        }
    }
    Ok((starts, ended, look(&state)?))
}

/// Known flaw: `T-BUG-ONE-FAILED-TASK-ENDS-SESSION`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "no resume can end a plan after one failure of its provider")]
fn a_plan_can_end_after_its_provider_failed_once() {
    let ran = run_with_failure("rate limit reached, try again in 30 seconds", 1, 3, |_| Ok(()));
    assert!(ran.is_ok(), "setup: {ran:?}");
    let ended = matches!(ran, Ok((3, Ok(()), ())));
    assert!(ended, "no resume can end a plan after one failure of its provider");
}
