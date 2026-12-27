//! The signals that `sym run-plan` writes about slow jobs, read back from the log of the run.

use core::time::Duration;
use std::error::Error;
use std::sync::Arc;

use serde_json::json;
use symbiote::{CliCommand, execute_plan_with_spawner_and_clock, parse_cli_args};
use symbiote_adapter_cli::{
    CommandSpec, ProcessError, ProcessExit, ProcessOutput, ProcessSpawner, SpawnedProcess,
};
use symbiote_babl::SignalBody;
use symbiote_runtime::{BABL_SIGNAL_LOG_FILE_NAME, FileSignalLogStore, ManualClock};

use super::ScenarioTempDir;

const PLAN: &str = "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n- id: T-B\n  title: Bravo\n  status: pending\n  depends_on:\n  - T-A\n";

/// How often the runner looks at a job before the job is done.
const LOOKS: u8 = 20;

/// The time between two looks. A job takes 200 seconds, and the budget is 60.
const BETWEEN_LOOKS: Duration = Duration::from_secs(10);

/// A provider process that is done after some looks.
struct SlowJob {
    looks_left: u8,
}

impl SpawnedProcess for SlowJob {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        if let Some(left) = self.looks_left.checked_sub(1) {
            self.looks_left = left;
            return Ok(None);
        }
        let answer = json!({
            "status": "SUCCESS",
            "structured_output": { "outcome": 1, "context_delta": ["done"] }
        });
        Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, answer.to_string(), String::new())))
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Ok(())
    }
}

struct SlowProvider;

impl ProcessSpawner for SlowProvider {
    type Handle = SlowJob;

    fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        Ok(SlowJob { looks_left: LOOKS })
    }
}

/// Run both tasks and return the texts of the signals in the log. With `log_in_use`, another
/// program has the log open while the first job runs.
fn signals_of_a_slow_run(label: &str, mut log_in_use: bool) -> Result<Vec<String>, Box<dyn Error>> {
    let tmp = ScenarioTempDir::new(label)?;
    let (plan, state) = (tmp.0.join("plan.yaml"), tmp.0.join("state"));
    std::fs::write(&plan, PLAN)?;
    let log = state.join(BABL_SIGNAL_LOG_FILE_NAME);
    let (plan, state) = (plan.to_str().ok_or("UTF-8")?, state.to_str().ok_or("UTF-8")?);
    let CliCommand::RunPlan(options) = parse_cli_args(["run-plan", plan, "--state-dir", state])?
    else {
        return Err("not run-plan".into());
    };

    let mut other = None;
    let clock = Arc::new(ManualClock::new());
    let hand = Arc::clone(&clock);
    let _summary = execute_plan_with_spawner_and_clock(
        &options,
        SlowProvider,
        clock,
        |_| {
            let _ = hand.advance(BETWEEN_LOOKS);
        },
        |line| {
            if log_in_use && line.contains("\"event\":\"job_submitted\"") {
                other = Some(FileSignalLogStore::open(&log));
                log_in_use = false;
            }
            if line.contains("\"event\":\"job_succeeded\"") {
                other = None;
            }
        },
    )?;

    let log = FileSignalLogStore::load_readonly(&log)?;
    let texts = log.accepted().iter().filter_map(|signal| match signal.payload().body() {
        SignalBody::Observation(seen) => Some(seen.summary.as_str().to_owned()),
        SignalBody::Proposal(_) | SignalBody::PreferenceTension(_) | SignalBody::HumanRuling(_) => {
            None
        }
    });
    Ok(texts.collect())
}

/// Known flaw: `T-BUG-RUN-PLAN-REPEATS-SLOW-JOB-SIGNAL`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "each slow job is one signal")]
fn a_slow_job_is_one_signal() {
    let signals = signals_of_a_slow_run("slow-job-signal", false);

    assert!(signals.is_ok(), "the run did not work: {signals:?}");
    let signals = signals.unwrap_or_default();
    let about = |job: &str| signals.iter().filter(|text| text.contains(job)).count();
    assert_eq!((about("job 1:"), about("job 2:")), (1, 1), "each slow job is one signal");
}

/// Known flaw: `T-BUG-RUN-PLAN-LOSES-SIGNALS-AFTER-BUSY-LOG`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "the log is free again, but has no signal about job 2")]
fn a_log_that_was_in_use_gets_the_later_signals() {
    let signals = signals_of_a_slow_run("busy-signal-log", true);

    assert!(signals.is_ok(), "the run did not work: {signals:?}");
    let signals = signals.unwrap_or_default();
    assert!(
        signals.iter().any(|text| text.contains("job 2:")),
        "the log is free again, but has no signal about job 2: {signals:?}"
    );
}
