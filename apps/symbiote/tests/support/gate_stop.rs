//! A sealed stop status for scripted gate handles.

use std::sync::LazyLock;

use symbiote_adapter_cli::{
    CommandArgs, CommandSpec, CommandStdin, FakeProcessRunner, ProcessSpawner, ProcessStopStatus,
    ProgramName, SpawnedProcess, ThreadedProcessSpawner,
};
use symbiote_runtime::{ClockPort as _, SystemClock};

pub(crate) fn confirmed() -> ProcessStopStatus {
    static STATUS: LazyLock<ProcessStopStatus> =
        LazyLock::new(|| scripted_stop().unwrap_or(ProcessStopStatus::Inconclusive));
    assert!(STATUS.is_confirmed(), "the scripted gate did not stop");
    STATUS.clone()
}

// Only the adapter can witness termination. Keep the successful output so
// a test can also detect a gate that runs its next command after a stop.
fn scripted_stop() -> Option<ProcessStopStatus> {
    let mut runner = FakeProcessRunner::new();
    runner.push_stdout("done");
    let mut handle = ThreadedProcessSpawner::new(runner)
        .spawn(&CommandSpec {
            program: ProgramName::try_new("gate").ok()?,
            args: CommandArgs::default(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        })
        .ok()?;
    let clock = SystemClock::new();
    let deadline = clock.now().saturating_add_millis(60_000);
    while !clock.now().has_reached(deadline) {
        let status = handle.poll_stop_status();
        if status != ProcessStopStatus::StillRunning {
            return Some(status);
        }
        clock.sleep(core::time::Duration::from_millis(1));
    }
    None
}
