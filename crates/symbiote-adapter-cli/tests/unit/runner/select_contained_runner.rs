use super::super::{CONTAINMENT_PROBE_TIMEOUT, OsManagedChild, probe_full_containment};
use super::*;
use symbiote_runtime::SystemClock;

/// Runs the real self-test command but reports a scripted tier.
struct TieredControl {
    os: OsProcessControl,
    tier: ContainmentTier,
    spawns: bool,
    exit: Option<ProcessExit>,
}

struct TieredChild {
    os: OsManagedChild,
    tier: ContainmentTier,
    exit: Option<ProcessExit>,
}

impl ManagedChildPort for TieredChild {
    fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
        self.os.poll_leader_state()
    }
    fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
        Ok(self.os.try_wait_exit()?.map(|exit| self.exit.unwrap_or(exit)))
    }
    fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
        self.os.kill_process_group()
    }
    fn kill_direct_child(&mut self) -> std::io::Result<()> {
        self.os.kill_direct_child()
    }
    fn probe_group_has_only_zombies(&mut self) -> std::io::Result<bool> {
        self.os.probe_group_has_only_zombies()
    }
    fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
        self.os.probe_group_stopped()
    }
    fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
        self.os.probe_reaped_group_absent()
    }
    fn containment_tier(&self) -> ContainmentTier {
        self.tier
    }
}

impl ProcessControlPort for TieredControl {
    type Child = TieredChild;

    fn spawn_child(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
    ) -> std::io::Result<TieredChild> {
        if !self.spawns {
            return Err(std::io::Error::other("no leaf"));
        }
        Ok(TieredChild {
            os: self.os.spawn_child(spec, env_policy)?,
            tier: self.tier,
            exit: self.exit,
        })
    }
    fn start_stdin(
        &mut self,
        child: &mut TieredChild,
        stdin: &CommandStdin,
    ) -> std::io::Result<Option<ChildStdinStream>> {
        self.os.start_stdin(&mut child.os, stdin)
    }
    fn start_stdout(
        &mut self,
        child: &mut TieredChild,
    ) -> std::io::Result<Option<ChildOutputStream>> {
        self.os.start_stdout(&mut child.os)
    }
    fn start_stderr(
        &mut self,
        child: &mut TieredChild,
    ) -> std::io::Result<Option<ChildOutputStream>> {
        self.os.start_stderr(&mut child.os)
    }
}

type TieredRunner = StdProcessRunner<SystemClock, TieredControl>;

fn candidate(tier: ContainmentTier, spawns: bool, exit: Option<ProcessExit>) -> TieredRunner {
    let control = TieredControl { os: OsProcessControl::new(), tier, spawns, exit };
    StdProcessRunner::with_clock_and_control(SystemClock::new(), control)
}

#[test]
fn keeps_only_a_candidate_that_proved_full_containment() {
    let full = ContainmentTier::FullContainment;
    let mut kept = candidate(full, true, None);
    assert!(probe_full_containment(&mut kept));
    assert_ne!(kept.timeout(), CONTAINMENT_PROBE_TIMEOUT);

    let failed = ProcessExit::Exited(ExitCode::const_new::<125>());
    for mut refused in [
        candidate(ContainmentTier::ProcessGroupOnly, true, None),
        candidate(full, false, None),
        candidate(full, true, Some(failed)),
        candidate(full, true, Some(ProcessExit::Signaled)),
    ] {
        assert!(!probe_full_containment(&mut refused));
    }
}

#[test]
fn a_root_that_is_no_cgroup_directory_is_not_used() {
    assert_eq!(
        StdProcessRunner::with_containment_root(SystemClock::new(), None),
        StdProcessRunner::new()
    );
    let root = crate::cgroup::CgroupV2Root::try_new("/nonexistent/symbiote-cgroup").ok();
    assert!(root.is_some());
    let runner = StdProcessRunner::with_containment_root(SystemClock::new(), root.clone());
    assert_eq!(runner, StdProcessRunner::new());
    assert_eq!(runner.containment_tier(), ContainmentTier::ProcessGroupOnly);

    let accepted =
        StdProcessRunner::with_containment_root_and_probe(SystemClock::new(), root.clone(), |_| {
            true
        });
    assert_eq!(accepted.control.cgroup_v2_root(), root.as_ref());
}

#[test]
fn detected_runner_keeps_the_default_configuration() {
    let detected = StdProcessRunner::with_detected_containment(SystemClock::new());
    assert_eq!(detected.timeout(), StdProcessRunner::new().timeout());
    if cfg!(not(target_os = "linux")) {
        assert_eq!(detected, StdProcessRunner::new());
    }
}
