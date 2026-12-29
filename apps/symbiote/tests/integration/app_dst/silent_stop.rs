//! `run-plan` with a worker that is stopped, while nothing confirms that it is gone.

use std::fs;
use std::sync::Arc;

use serde_json::Value;
use symbiote::execute_plan_with_ports;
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

/// The events of a run until minute ten, with the minute of each.
fn events() -> Result<Vec<(u64, String)>, String> {
    let scratch = ScratchDir::new("silent-stop")?;
    let plan = scratch.path().join("plan.yaml");
    fs::write(&plan, "tasks:\n- id: T-A\n  title: Alpha\n  status: pending\n")
        .map_err(|error| format!("write plan: {error}"))?;
    let plan = plan.to_str().ok_or("non-utf8 plan")?;
    let opts = parse_run_plan_opts(&["run-plan", plan, "--poll-ms", "10000"])?;
    let ports = AppDstPorts::new(scratch.path(), START_MS);
    let mut events = Vec::new();
    let _ended = execute_plan_with_ports(
        &opts,
        Unknown(Arc::clone(&ports.clock)),
        ports.clock.as_ref(),
        &ports.temp_id,
        &ports.drain_wait,
        &ports.interrupt,
        |line| {
            let minute = (ports.clock.now_epoch_millis().as_millis() - START_MS) / MINUTE_MS;
            let event = serde_json::from_str::<Value>(line)
                .ok()
                .and_then(|line| line["event"].as_str().map(ToOwned::to_owned));
            if let Some(event) = event.filter(|_| minute < 10) {
                events.push((minute, event));
            }
        },
    );
    Ok(events)
}

/// A user who waits needs to know that the worker is no longer at work, and why the run goes on.
///
/// Known flaw: `T-BUG-UNCONFIRMED-STOP-IS-SILENT`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "for nine minutes no event says that the worker is being stopped")]
fn a_stop_that_nothing_confirms_is_reported() {
    let Ok(events) = events() else {
        return;
    };
    if !events.iter().any(|(minute, event)| *minute == 9 && event == "worker_telemetry") {
        return;
    }
    assert!(
        events.iter().any(|(minute, event)| *minute >= 1 && event != "worker_telemetry"),
        "for nine minutes no event says that the worker is being stopped"
    );
}
