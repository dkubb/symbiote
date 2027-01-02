//! A sealed stop status for scripted gate handles.

use std::io;
use std::sync::{Arc, LazyLock};

use symbiote_adapter_cli::{
    ChildEnvPolicy, ChildOutputStream, ChildStdinStream, CliTimeoutSecs, CommandArgs, CommandSpec,
    CommandStdin, GroupKillOutcome, GroupProbeStatus, LeaderPollStatus, ManagedChildPort,
    ProcessControlPort, ProcessExit, ProcessSpawner as _, ProcessStopStatus, ProgramName,
    SpawnedProcess as _, StdProcessRunner,
};
use symbiote_runtime::ManualClock;

struct ExitedChild;

impl ManagedChildPort for ExitedChild {
    fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
        Ok(LeaderPollStatus::ExitedUnreaped)
    }

    fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
        Ok(Some(ProcessExit::SUCCESS))
    }

    fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
        Ok(GroupKillOutcome::NoSuchProcessGroup)
    }

    fn kill_direct_child(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
        Ok(GroupProbeStatus::NoLiveMembers)
    }

    fn adopt_orphan_on_drop(&self) -> bool {
        false
    }
}

struct ExitedControl;

impl ProcessControlPort for ExitedControl {
    type Child = ExitedChild;

    fn spawn_child(
        &mut self,
        _spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
    ) -> io::Result<Self::Child> {
        Ok(ExitedChild)
    }

    fn start_stdin(
        &mut self,
        _child: &mut Self::Child,
        _stdin: &CommandStdin,
    ) -> io::Result<Option<ChildStdinStream>> {
        Ok(None)
    }

    fn start_stdout(&mut self, _child: &mut Self::Child) -> io::Result<Option<ChildOutputStream>> {
        Ok(None)
    }

    fn start_stderr(&mut self, _child: &mut Self::Child) -> io::Result<Option<ChildOutputStream>> {
        Ok(None)
    }
}

pub(crate) fn confirmed() -> ProcessStopStatus {
    static STATUS: LazyLock<ProcessStopStatus> =
        LazyLock::new(|| scripted_stop().unwrap_or(ProcessStopStatus::Inconclusive));
    assert!(STATUS.is_confirmed(), "the scripted gate did not stop");
    STATUS.clone()
}

// Only the adapter can witness termination. Keep the successful output so
// a test can also detect a gate that runs its next command after a stop.
fn scripted_stop() -> Option<ProcessStopStatus> {
    let mut runner = StdProcessRunner::with_clock_control_and_timeout(
        Arc::new(ManualClock::new()),
        ExitedControl,
        CliTimeoutSecs::const_new::<1>(),
    );
    let mut handle = runner
        .spawn(&CommandSpec {
            program: ProgramName::try_new("gate").ok()?,
            args: CommandArgs::default(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        })
        .ok()?;
    Some(handle.poll_stop_status())
}
