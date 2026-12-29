//! `run-plan` with a worker that is stopped, while nothing confirms that it is gone.

use std::fs;
use std::sync::Arc;

use serde_json::Value;
use symbiote::{AppError, execute_plan_with_ports};
use symbiote_adapter_cli::{
    CommandSpec, ProcessError, ProcessOutput, ProcessSpawner, SpawnedProcess,
};
use symbiote_runtime::{ClockPort as _, ManualClock};

use super::{AppDstPorts, ScratchDir, parse_run_plan_opts};

const START_MS: u64 = 1_700_000_000_000;
const MINUTE_MS: u64 = 60_000;

/// The system does not answer about this process after its first minute, for example because it
/// refuses to start `/bin/ps`.
struct Unknown(Arc<ManualClock>);

impl ProcessSpawner for Unknown {
    type Handle = Self;

    fn spawn(&mut self, _: &CommandSpec) -> Result<Self, ProcessError> {
        Ok(Self(Arc::clone(&self.0)))
    }
}

impl SpawnedProcess for Unknown {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        if self.0.now_epoch_millis().as_millis() < START_MS + MINUTE_MS {
            return Ok(None);
        }
        Err(ProcessError::IoFailed("no answer about the process group".to_owned()))
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Err(ProcessError::IoFailed("no answer about the process group".to_owned()))
    }
}

/// Bound to `spec/features/app.feature` (`@APP-50`).
#[test]
fn a_stop_that_nothing_confirms_is_reported() -> Result<(), String> {
    let scratch = ScratchDir::new("silent-stop")?;
    let plan = scratch.path().join("plan.yaml");
    fs::write(&plan, "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n")
        .map_err(|error| format!("write plan: {error}"))?;
    let plan = plan.to_str().ok_or("non-utf8 plan")?;
    let opts = parse_run_plan_opts(&[
        "run-plan",
        plan,
        "--poll-ms",
        "10000",
        "--max-blocked-polls",
        "361",
        "--json",
    ])?;
    let ports = AppDstPorts::new(scratch.path(), START_MS);
    let mut notices = Vec::new();
    let ended = execute_plan_with_ports(
        &opts,
        Unknown(Arc::clone(&ports.clock)),
        ports.clock.as_ref(),
        &ports.temp_id,
        &ports.drain_wait,
        &ports.interrupt,
        |line| {
            let event: Value = serde_json::from_str(line).expect("progress JSON");
            if !notices.is_empty() {
                assert_ne!(event["event"], "worker_telemetry");
            }
            if event["event"] == "worker_stop_unconfirmed" {
                assert_eq!(event["elapsed_ms"], ports.clock.now().as_millis());
                notices.push(event);
            }
        },
    );
    assert!(matches!(ended, Err(AppError::BlockedPollBudgetExceeded { .. })));
    assert_eq!(ports.clock.now().as_millis(), 60 * MINUTE_MS);
    let expected: Value =
        serde_json::from_str(include_str!("../../fixtures/worker_stop_unconfirmed_v1.json"))
            .expect("golden event");
    assert_eq!(notices.first(), Some(&expected));
    assert_eq!(
        notices
            .iter()
            .filter_map(|notice| notice["stop_unconfirmed_ms"].as_u64())
            .collect::<Vec<_>>(),
        [0, 10_000, 30_000, 70_000, 150_000, 310_000, 630_000, 1_270_000, 2_550_000]
    );
    Ok(())
}
