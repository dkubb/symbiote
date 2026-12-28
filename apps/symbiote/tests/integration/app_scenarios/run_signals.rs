//! The signals that `sym run-plan` writes about slow jobs, read back from the log of the run.

use core::sync::atomic::AtomicBool;
use core::time::Duration;
use std::error::Error;
use std::sync::Arc;

use serde_json::json;
use symbiote::{
    CliCommand, execute_plan_with_ports_and_warnings, execute_plan_with_spawner_and_clock,
    parse_cli_args,
};
use symbiote_adapter_cli::{
    CommandSpec, ProcessError, ProcessExit, ProcessOutput, ProcessSpawner, SpawnedProcess,
};
use symbiote_babl::SignalBody;
use symbiote_runtime::{
    BABL_SIGNAL_LOG_FILE_NAME, DrainWaitKind, DrainWaitPort, FileSignalLogStore, ManualClock,
    OsTempIdPort,
};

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

struct AdvanceClockWait(Arc<ManualClock>);

impl DrainWaitPort for AdvanceClockWait {
    fn wait(&self, _kind: DrainWaitKind, _duration: Duration) {
        let _ = self.0.advance(BETWEEN_LOOKS);
    }
}

#[derive(Clone, Copy)]
enum BusyLogScenario {
    HeldDuringFirstJob,
    HeldEntireRun,
    DamagedLog,
}

#[derive(Debug)]
struct BusyLogOutcome {
    signals: Option<Vec<String>>,
    warnings: String,
}

fn run_slow_plan_with_log_scenario(
    label: &str,
    scenario: BusyLogScenario,
) -> Result<BusyLogOutcome, Box<dyn Error>> {
    let tmp = ScenarioTempDir::new(label)?;
    let (plan, state) = (tmp.0.join("plan.yaml"), tmp.0.join("state"));
    std::fs::write(&plan, PLAN)?;
    let log = state.join(BABL_SIGNAL_LOG_FILE_NAME);
    let (plan_str, state_str) = (plan.to_str().ok_or("UTF-8")?, state.to_str().ok_or("UTF-8")?);
    let CliCommand::RunPlan(options) =
        parse_cli_args(["run-plan", plan_str, "--state-dir", state_str])?
    else {
        return Err("not run-plan".into());
    };

    let mut held_lock: Option<FileSignalLogStore> = None;
    let mut armed = true;
    let release_on_first_success = matches!(scenario, BusyLogScenario::HeldDuringFirstJob);
    let clock = Arc::new(ManualClock::new());
    let wait = AdvanceClockWait(Arc::clone(&clock));
    let temp_id = OsTempIdPort::new();
    let interrupt = AtomicBool::new(false);
    let mut warning_bytes = Vec::new();

    let _summary = execute_plan_with_ports_and_warnings(
        &options,
        SlowProvider,
        clock.as_ref(),
        &temp_id,
        &wait,
        &interrupt,
        |line| {
            if armed && line.contains("\"event\":\"job_submitted\"") {
                armed = false;
                match scenario {
                    BusyLogScenario::HeldDuringFirstJob | BusyLogScenario::HeldEntireRun => {
                        held_lock = FileSignalLogStore::open(&log).ok();
                    }
                    BusyLogScenario::DamagedLog => {
                        drop(std::fs::write(&log, "{damaged-json-line}\n"));
                    }
                }
            }
            if release_on_first_success && line.contains("\"event\":\"job_succeeded\"") {
                held_lock = None;
            }
        },
        &mut warning_bytes,
    )?;
    drop(held_lock);

    let warnings = String::from_utf8(warning_bytes)?;
    let signals = if matches!(scenario, BusyLogScenario::DamagedLog) {
        assert_eq!(std::fs::read_to_string(&log)?, "{damaged-json-line}\n");
        None
    } else {
        let replayed = FileSignalLogStore::load_readonly(&log)?;
        let texts = replayed.accepted().iter().filter_map(|signal| match signal.payload().body() {
            SignalBody::Observation(seen) => Some(seen.summary.as_str().to_owned()),
            SignalBody::Proposal(_)
            | SignalBody::PreferenceTension(_)
            | SignalBody::HumanRuling(_) => None,
        });
        Some(texts.collect())
    };
    Ok(BusyLogOutcome { signals, warnings })
}

/// Bound to `spec/features/babl.feature` (`@BABL-29`).
#[test]
fn a_log_that_was_in_use_gets_the_later_signals() {
    let signals = signals_of_a_slow_run("busy-signal-log", true);

    assert!(signals.is_ok(), "the run did not work: {signals:?}");
    let signals = signals.unwrap_or_default();
    assert!(
        signals.iter().any(|text| text.contains("job 1:")),
        "expected deferred job 1 signal to be flushed once log became free: {signals:?}"
    );
    assert!(
        signals.iter().any(|text| text.contains("job 2:")),
        "the log is free again, but has no signal about job 2: {signals:?}"
    );
}

/// Bound to `spec/features/babl.feature` (`@BABL-29`).
#[test]
fn a_log_that_was_in_use_flushes_deferred_signals_in_order_without_warning() {
    let outcome = run_slow_plan_with_log_scenario(
        "busy-signal-log-fifo-no-warn",
        BusyLogScenario::HeldDuringFirstJob,
    );
    assert!(outcome.is_ok(), "the run did not work: {outcome:?}");
    let Ok(BusyLogOutcome { signals: Some(signals), warnings }) = outcome else {
        return;
    };
    let first_job_1 = signals.iter().position(|text| text.contains("job 1:"));
    let first_job_2 = signals.iter().position(|text| text.contains("job 2:"));
    assert!(first_job_1.is_some(), "expected deferred job 1 signal: {signals:?}");
    assert!(first_job_2.is_some(), "expected later job 2 signal: {signals:?}");
    assert!(
        first_job_1 < first_job_2,
        "deferred job 1 signals must flush before job 2 signals: {signals:?}"
    );
    assert_eq!(warnings, "", "expected no warning when all signals flushed, got: {warnings:?}");
}

/// Bound to `spec/features/babl.feature` (`@BABL-29`).
#[test]
fn a_log_that_stays_in_use_warns_once_with_reason_and_count() {
    let outcome = run_slow_plan_with_log_scenario(
        "busy-signal-log-stays-held",
        BusyLogScenario::HeldEntireRun,
    );
    assert!(outcome.is_ok(), "the run did not work: {outcome:?}");
    let Ok(BusyLogOutcome { signals: Some(signals), warnings }) = outcome else {
        return;
    };
    assert_eq!(signals, Vec::<String>::new(), "locked log must remain empty: {signals:?}");
    let lines: Vec<&str> = warnings.lines().collect();
    assert_eq!(lines.len(), 1, "expected exactly one unsaved-signals warning, got: {warnings:?}");
    assert!(lines[0].starts_with("symbiote: warning: "), "unexpected prefix: {}", lines[0]);
    assert!(lines[0].contains("not saved to signal log:"), "missing summary: {}", lines[0]);
    assert!(lines[0].contains("lock is held by another writer"), "missing reason: {}", lines[0]);
    let count: u64 = lines[0]
        .strip_prefix("symbiote: warning: ")
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    assert!(count >= 2, "expected at least 2 unsaved signals across both slow jobs, got {count}");
}

/// Bound to `spec/features/babl.feature` (`@BABL-29`).
#[test]
fn a_damaged_log_warns_once_with_reason_and_count() {
    let outcome =
        run_slow_plan_with_log_scenario("damaged-signal-log", BusyLogScenario::DamagedLog);
    assert!(outcome.is_ok(), "the run did not work: {outcome:?}");
    let Ok(BusyLogOutcome { signals: None, warnings }) = outcome else {
        return;
    };
    let lines: Vec<&str> = warnings.lines().collect();
    assert_eq!(lines.len(), 1, "expected exactly one damaged-log warning, got: {warnings:?}");
    assert!(lines[0].starts_with("symbiote: warning: "), "unexpected prefix: {}", lines[0]);
    assert!(lines[0].contains("not saved to signal log:"), "missing summary: {}", lines[0]);
    assert!(lines[0].contains("invalid babl signal log line 1"), "missing reason: {}", lines[0]);
    let count: u64 = lines[0]
        .strip_prefix("symbiote: warning: ")
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    assert!(count >= 2, "expected at least 2 unsaved signals across both slow jobs, got {count}");
}
