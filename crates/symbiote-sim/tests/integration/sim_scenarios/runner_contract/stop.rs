//! Real-process group stop-confirmation and cleanup-exhaustion regression checks.
//!
//! Spawns both group members as direct children so the test controls when each
//! zombie is reaped, even on failure.

#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use symbiote_adapter_cli::{
    ChildEnvPolicy, ChildOutputStream, ChildStdinStream, CommandSpec, CommandStdin,
    GroupKillOutcome, GroupProbeStatus, LeaderPollStatus, ManagedChildPort, OsManagedChild,
    OsProcessControl, ProcessControlPort, ProcessError, ProcessExit, ProcessFailure,
    ProcessSpawner, ProcessStopStatus, ProgramName, SpawnedProcess, StdProcessRunner,
};
use symbiote_sim::{SimChildScript, SimClock, SimError, SimProcessControlPort, SimStdinPlan};

use super::{Scratch, check, fail, until, wait_for_file};

fn check_retries(spec: &CommandSpec) -> Result<(), SimError> {
    let mut control = SimProcessControlPort::new();
    let mut live = SimChildScript::running();
    live.group_probe_outcomes = (0..50).map(|_| Ok(GroupProbeStatus::LiveMembersRemain)).collect();
    control.push_child(live);

    let mut exited = SimChildScript::running();
    exited.stdin_plan = SimStdinPlan::InitError("stdin setup".to_owned());
    exited.group_kill_outcomes = (0..17).map(|_| Err("kill failed".to_owned())).collect();
    exited.leader_polls = (0..17).map(|_| Ok(LeaderPollStatus::Running)).collect();
    control.push_child(exited.clone());
    exited.leader_polls.push_back(Ok(LeaderPollStatus::ExitedUnreaped));
    control.push_child(exited);
    let mut runner = StdProcessRunner::with_clock_and_control(Arc::new(SimClock::new()), control);
    let mut handle = runner.spawn(spec).map_err(|_| fail("stop_spawn"))?;
    check(
        matches!(handle.kill(), Err(ProcessError::IoFailed(detail))
            if detail == "live process group members remained after termination signal"),
        "stop_live_reap_diagnostic",
    )?;
    check(
        matches!(runner.spawn_with_stop_handle(spec, None, None),
            Err(ProcessFailure::Unconfirmed {
                error: ProcessError::UnconfirmedTermination(detail),
                stop_handle: Some(_),
            }) if detail == "stdin setup; cleanup retries exhausted: process stream I/O failed: kill failed"),
        "stop_unconfirmed_after_exhaustion",
    )?;
    check(
        matches!(runner.spawn_with_stop_handle(spec, None, None),
            Err(ProcessFailure::Terminal(ProcessError::IoFailed(detail))) if detail == "stdin setup"),
        "stop_confirmed_after_exhaustion",
    )
}

struct Denied(OsManagedChild);

impl Denied {
    fn cleanup(&mut self) -> Result<(), SimError> {
        if self.0.try_wait_exit().map_err(|_| fail("stop_leader_reap"))?.is_none() {
            self.0.kill_direct_child().map_err(|_| fail("stop_leader_kill"))?;
            until("stop_leader_reap_timeout", || self.0.try_wait_exit().transpose())?
                .map_err(|_| fail("stop_leader_reap"))?;
        }
        Ok(())
    }
}

impl Drop for Denied {
    fn drop(&mut self) {
        drop(self.cleanup());
    }
}

#[derive(Clone)]
struct SharedLeader(Arc<Mutex<Denied>>);

impl SharedLeader {
    fn lock(&self) -> MutexGuard<'_, Denied> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ManagedChildPort for SharedLeader {
    fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
        self.lock().0.poll_leader_state()
    }

    fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
        self.lock().0.try_wait_exit()
    }

    fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
        Ok(GroupKillOutcome::PermissionDenied)
    }

    fn kill_direct_child(&mut self) -> io::Result<()> {
        self.lock().0.kill_direct_child()
    }

    fn probe_group_has_only_zombies(&mut self) -> io::Result<bool> {
        self.lock().0.probe_group_has_only_zombies()
    }

    fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
        self.lock().0.probe_group_stopped()
    }

    fn probe_reaped_group_absent(&mut self) -> io::Result<bool> {
        self.lock().0.probe_reaped_group_absent()
    }

    fn adopt_orphan_on_drop(&self) -> bool {
        false
    }

    #[cfg(target_os = "macos")]
    fn finalize_containment(&mut self) -> io::Result<()> {
        if self.lock().0.probe_group_has_only_zombies()? {
            return Err(io::Error::other("zombie probe accepted a missing leader"));
        }
        self.lock().0.finalize_containment()
    }
}

struct Member(Child);

impl Member {
    fn cleanup(&mut self) -> Result<(), SimError> {
        if self.0.try_wait().map_err(|_| fail("stop_member_reap"))?.is_none() {
            self.0.kill().map_err(|_| fail("stop_member_reap"))?;
            until("stop_member_reap_timeout", || self.0.try_wait().transpose())?
                .map_err(|_| fail("stop_member_reap"))?;
        }
        Ok(())
    }
}

impl Drop for Member {
    fn drop(&mut self) {
        drop(self.cleanup());
    }
}

/// Runs `probe` on a group whose only member is a `sleep` of `seconds`, which this test starts
/// itself and collects only after `probe`. With `ended`, waits until the member has ended.
pub(super) fn with_group_of_one<T>(
    seconds: &str,
    ended: bool,
    probe: impl FnOnce(u32) -> Result<T, SimError>,
) -> Result<T, SimError> {
    let mut member = Member(
        Command::new("/bin/sleep")
            .arg(seconds)
            .process_group(0)
            .spawn()
            .map_err(|_| fail("group_of_one_spawn"))?,
    );
    let pid = member.0.id();
    let group_id = i32::try_from(pid).map_err(|_| fail("group_of_one_pid"))?;
    until("group_of_one_state_timeout", || in_group(pid, group_id, ended).then_some(()))?;
    let result = probe(pid);
    member.cleanup()?;
    result
}

/// Spawns a direct group leader and a direct second member in the same process
/// group without an intermediate shell. Kills only the leader (leaving it
/// uncollected), calls `probe` while the second member is live, kills the
/// second member (leaving both uncollected), calls `probe` again, and then
/// deterministically reaps both direct children.
pub(super) fn with_mixed_group<T>(
    mut probe: impl FnMut(u32) -> Result<T, SimError>,
) -> Result<(T, T), SimError> {
    let mut leader = Member(
        Command::new("/bin/sleep")
            .arg("300")
            .process_group(0)
            .spawn()
            .map_err(|_| fail("mixed_group_leader_spawn"))?,
    );
    let leader_pid = leader.0.id();
    let group_id = i32::try_from(leader_pid).map_err(|_| fail("mixed_group_leader_pid"))?;
    until("mixed_group_leader_live_timeout", || {
        in_group(leader_pid, group_id, false).then_some(())
    })?;

    let mut member = Member(
        Command::new("/bin/sleep")
            .arg("300")
            .process_group(group_id)
            .spawn()
            .map_err(|_| fail("mixed_group_member_spawn"))?,
    );
    let member_pid = member.0.id();
    until("mixed_group_member_live_timeout", || {
        in_group(member_pid, group_id, false).then_some(())
    })?;

    leader.0.kill().map_err(|_| fail("mixed_group_leader_kill"))?;
    until("mixed_group_leader_zombie_timeout", || {
        in_group(leader_pid, group_id, true).then_some(())
    })?;
    check(in_group(member_pid, group_id, false), "mixed_group_member_not_live")?;
    let while_member_alive = probe(leader_pid);

    let after_member_ended = match while_member_alive {
        Ok(first) => {
            member.0.kill().map_err(|_| fail("mixed_group_member_kill"))?;
            until("mixed_group_member_zombie_timeout", || {
                in_group(member_pid, group_id, true).then_some(())
            })?;
            probe(leader_pid).map(|second| (first, second))
        }
        Err(err) => Err(err),
    };

    let member_clean = member.cleanup();
    let leader_clean = leader.cleanup();
    let result = after_member_ended?;
    member_clean?;
    leader_clean?;
    Ok(result)
}

struct Prepared(Option<SharedLeader>);

impl ProcessControlPort for Prepared {
    type Child = SharedLeader;

    fn spawn_child(&mut self, _: &CommandSpec, _: &ChildEnvPolicy) -> io::Result<SharedLeader> {
        self.0.take().ok_or_else(|| io::Error::other("leader already taken"))
    }

    fn start_stdin(
        &mut self,
        _: &mut SharedLeader,
        _: &CommandStdin,
    ) -> io::Result<Option<ChildStdinStream>> {
        Ok(None)
    }

    fn start_stdout(&mut self, _: &mut SharedLeader) -> io::Result<Option<ChildOutputStream>> {
        Ok(None)
    }

    fn start_stderr(&mut self, _: &mut SharedLeader) -> io::Result<Option<ChildOutputStream>> {
        Ok(None)
    }
}

fn in_group(pid: u32, group_id: i32, zombie: bool) -> bool {
    Command::new("/bin/ps").args(["-o", "pgid=,stat=", "-p", &pid.to_string()]).output().is_ok_and(
        |out| {
            let row = String::from_utf8_lossy(&out.stdout);
            let mut fields = row.split_whitespace();
            out.status.success()
                && fields.next().and_then(|s| s.parse().ok()) == Some(group_id)
                && fields.next().is_some_and(|s| s.starts_with('Z') == zombie)
        },
    )
}

fn exercise(
    spec: &CommandSpec,
    mut leader: SharedLeader,
    group_id: i32,
    member: &mut Child,
) -> Result<(), SimError> {
    check(matches!(member.try_wait(), Ok(None)), "stop_member_exited")?;
    check(
        Command::new("/bin/kill")
            .args(["-0", &member.id().to_string()])
            .status()
            .is_ok_and(|s| s.success()),
        "stop_member_signal_zero",
    )?;
    leader.kill_direct_child().map_err(|_| fail("stop_leader_kill"))?;
    let pid = group_id.unsigned_abs();
    until("stop_leader_zombie_timeout", || in_group(pid, group_id, true).then_some(()))?;
    check(in_group(member.id(), group_id, false), "stop_member_live")?;
    let only_zombies =
        leader.probe_group_has_only_zombies().map_err(|_| fail("stop_probe_unavailable"))?;
    check(!only_zombies, "stop_live_group_probe")?;
    let mut runner =
        StdProcessRunner::with_clock_and_control(Arc::new(SimClock::new()), Prepared(Some(leader)));
    let mut handle = runner.spawn(spec).map_err(|_| fail("stop_prepared_spawn"))?;
    check(
        matches!(handle.kill(), Err(ProcessError::IoFailed(detail))
            if detail == "process group kill not permitted"),
        "stop_denied_live_member",
    )?;
    #[cfg(target_os = "linux")]
    let status = handle.poll_stop_status_after_kill_exhaustion();
    #[cfg(target_os = "macos")]
    let status = handle.poll_stop_status();
    check(in_group(member.id(), group_id, false), "stop_member_survived")?;
    check(matches!(status, ProcessStopStatus::StillRunning), "stop_live_status")?;
    member.kill().map_err(|_| fail("stop_member_kill"))?;
    until("stop_member_zombie_timeout", || in_group(member.id(), group_id, true).then_some(()))?;
    #[cfg(target_os = "macos")]
    check(handle.kill().is_ok(), "stop_denied_zombies")?;
    #[cfg(target_os = "linux")]
    until("stop_linux_member_reap_timeout", || member.try_wait().transpose())?
        .map_err(|_| fail("stop_linux_member_reap"))?;
    let status = handle.poll_stop_status();
    check(status.is_confirmed(), "stop_zombie_unconfirmed")?;
    let end = status.into_output();
    check(
        end.is_some_and(|end| end.exit == ProcessExit::Signaled && end.stdout.is_empty()),
        "stop_zombie_status",
    )?;
    check(
        matches!(handle.poll_stop_status(), ProcessStopStatus::ConfirmedStopped(_)),
        "stop_result_twice",
    )
}

pub(super) fn run() -> Result<(), SimError> {
    let dir = Scratch::new().ok_or_else(|| fail("stop_scratch"))?;
    let marker = dir.0.join("leader");
    let sh = ProgramName::try_new("/bin/sh").map_err(|_| fail("stop_shell"))?;
    let args = symbiote_adapter_cli::CommandArgs::try_new(vec![
        "-c".to_owned(),
        "echo $$ > \"$1\"; read -r line".to_owned(),
        "sh".to_owned(),
        marker.display().to_string(),
    ])
    .map_err(|_| fail("stop_args"))?;
    let spec = CommandSpec { program: sh, args, stdin: CommandStdin::empty(), working_dir: None };
    check_retries(&spec)?;
    let leader = Denied(
        OsProcessControl::new()
            .spawn_child(&spec, &ChildEnvPolicy::minimal())
            .map_err(|_| fail("stop_leader_spawn"))?,
    );
    let leader = SharedLeader(Arc::new(Mutex::new(leader)));
    let result = run_group(&spec, &marker, &leader);
    leader.lock().cleanup()?;
    result
}

fn run_group(
    spec: &CommandSpec,
    marker: &std::path::Path,
    leader: &SharedLeader,
) -> Result<(), SimError> {
    wait_for_file(marker)?;
    let group_id = std::fs::read_to_string(marker)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .filter(|id| *id > 1)
        .ok_or_else(|| fail("stop_pgid"))?;
    let mut member = Member(
        Command::new("/bin/sleep")
            .arg("300")
            .process_group(group_id)
            .spawn()
            .map_err(|_| fail("stop_member_spawn"))?,
    );
    let result = exercise(spec, leader.clone(), group_id, &mut member.0);
    member.cleanup()?;
    result
}
