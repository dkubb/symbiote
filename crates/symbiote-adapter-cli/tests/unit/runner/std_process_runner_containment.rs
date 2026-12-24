use std::collections::VecDeque;

use super::*;

struct ContainmentTestChild {
    tier: ContainmentTier,
    escape: SessionEscapeStatus,
    polls: VecDeque<std::io::Result<LeaderPollStatus>>,
    waits: VecDeque<std::io::Result<Option<ProcessExit>>>,
    probes: VecDeque<std::io::Result<GroupProbeStatus>>,
    absent: VecDeque<std::io::Result<bool>>,
    finalize: VecDeque<std::io::Result<()>>,
}

impl ManagedChildPort for ContainmentTestChild {
    fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
        self.polls.pop_front().unwrap_or(Ok(LeaderPollStatus::Running))
    }
    fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
        self.waits.pop_front().unwrap_or(Ok(Some(ProcessExit::SUCCESS)))
    }
    fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
        Ok(GroupKillOutcome::Signaled)
    }
    fn kill_direct_child(&mut self) -> std::io::Result<()> {
        Ok(())
    }
    fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
        self.probes.pop_front().unwrap_or(Ok(GroupProbeStatus::NoLiveMembers))
    }
    fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
        self.absent.pop_front().unwrap_or(Ok(true))
    }
    fn adopt_orphan_on_drop(&self) -> bool {
        false
    }
    fn containment_tier(&self) -> ContainmentTier {
        self.tier
    }
    fn session_escape_status(&self) -> SessionEscapeStatus {
        self.escape
    }
    fn finalize_containment(&mut self) -> std::io::Result<()> {
        self.finalize.pop_front().unwrap_or(Ok(()))
    }
}

struct ContainmentTestControl {
    tier: ContainmentTier,
    children: VecDeque<ContainmentTestChild>,
}

impl ProcessControlPort for ContainmentTestControl {
    type Child = ContainmentTestChild;

    fn containment_tier(&self) -> ContainmentTier {
        self.tier
    }

    fn spawn_child(
        &mut self,
        _spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
    ) -> std::io::Result<Self::Child> {
        self.children.pop_front().ok_or_else(|| std::io::Error::other("no containment test child"))
    }

    fn start_stdin(
        &mut self,
        _child: &mut Self::Child,
        _stdin: &CommandStdin,
    ) -> std::io::Result<Option<ChildStdinStream>> {
        Ok(None)
    }

    fn start_stdout(
        &mut self,
        _child: &mut Self::Child,
    ) -> std::io::Result<Option<ChildOutputStream>> {
        Ok(Some(ChildOutputStream::ready(b"ok".to_vec())))
    }

    fn start_stderr(
        &mut self,
        _child: &mut Self::Child,
    ) -> std::io::Result<Option<ChildOutputStream>> {
        Ok(Some(ChildOutputStream::ready(Vec::new())))
    }
}

#[test]
fn forwards_process_control_port_containment_tier_and_finalizes_full_containment() {
    let default_runner = StdProcessRunner::new();
    assert_eq!(default_runner.containment_tier(), ContainmentTier::ProcessGroupOnly);

    let Some(spec) = sample_spec("contained-cli", &[], "") else {
        return;
    };

    let c1 = ContainmentTestChild {
        tier: ContainmentTier::FullContainment,
        escape: SessionEscapeStatus::Contained,
        polls: VecDeque::from([Ok(LeaderPollStatus::Running)]),
        waits: VecDeque::from([Ok(Some(ProcessExit::Signaled))]),
        probes: VecDeque::from([Ok(GroupProbeStatus::NoLiveMembers)]),
        absent: VecDeque::new(),
        finalize: VecDeque::from([
            Err(std::io::Error::other("leaf busy 1")),
            Err(std::io::Error::other("leaf busy 2")),
            Ok(()),
        ]),
    };
    let c2 = ContainmentTestChild {
        tier: ContainmentTier::FullContainment,
        escape: SessionEscapeStatus::Contained,
        polls: VecDeque::from([Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))]),
        waits: VecDeque::new(),
        probes: VecDeque::new(),
        absent: VecDeque::new(),
        finalize: VecDeque::from([Err(std::io::Error::other("cleanup busy")), Ok(())]),
    };
    let control = ContainmentTestControl {
        tier: ContainmentTier::FullContainment,
        children: VecDeque::from([c1, c2]),
    };
    let mut runner = StdProcessRunner::with_clock_control_and_timeout(
        Arc::new(ManualClock::new()),
        control,
        CliTimeoutSecs::const_new::<5>(),
    );
    assert_eq!(runner.containment_tier(), ContainmentTier::FullContainment);

    if let Ok(mut h1) = runner.spawn(&spec) {
        assert!(h1.kill().is_err());
        assert_eq!(h1.poll_stop_status(), ProcessStopStatus::Inconclusive);
        assert_eq!(
            h1.poll_stop_status(),
            ProcessStopStatus::ConfirmedStopped(ConfirmedTermination::from_cgroup_v2_reaped())
        );
    }

    if let Ok(mut h2) = runner.spawn(&spec) {
        assert!(h2.try_wait().is_err());
        assert_eq!(
            h2.try_wait(),
            Ok(Some(
                ProcessOutput::new(ProcessExit::SUCCESS, "ok", "")
                    .with_containment_tier(ContainmentTier::FullContainment)
            ))
        );
    }
}

#[test]
fn finalizes_restricted_and_post_reap_abort_paths_fail_closed() {
    let Some(spec) = sample_spec("contained-cli", &[], "") else {
        return;
    };

    let c3 = ContainmentTestChild {
        tier: ContainmentTier::ProcessGroupOnly,
        escape: SessionEscapeStatus::EscapeDetected,
        polls: VecDeque::from([Ok(LeaderPollStatus::Running)]),
        waits: VecDeque::from([Ok(Some(ProcessExit::Signaled))]),
        probes: VecDeque::from([Ok(GroupProbeStatus::RestrictedVisibility)]),
        absent: VecDeque::from([Ok(true), Ok(true), Ok(true)]),
        finalize: VecDeque::from([
            Err(std::io::Error::other("absent cleanup busy 1")),
            Err(std::io::Error::other("absent cleanup busy 2")),
            Ok(()),
        ]),
    };
    let c4 = ContainmentTestChild {
        tier: ContainmentTier::FullContainment,
        escape: SessionEscapeStatus::Contained,
        polls: VecDeque::from([Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))]),
        waits: VecDeque::new(),
        probes: VecDeque::new(),
        absent: VecDeque::new(),
        finalize: VecDeque::from([Err(std::io::Error::other("abort cleanup busy")), Ok(())]),
    };
    let c5 = ContainmentTestChild {
        tier: ContainmentTier::FullContainment,
        escape: SessionEscapeStatus::Contained,
        polls: VecDeque::from([Ok(LeaderPollStatus::Running)]),
        waits: VecDeque::from([
            Err(std::io::Error::other("transient reap err")),
            Ok(Some(ProcessExit::Signaled)),
        ]),
        probes: VecDeque::from([
            Ok(GroupProbeStatus::NoLiveMembers),
            Ok(GroupProbeStatus::NoLiveMembers),
        ]),
        absent: VecDeque::new(),
        finalize: VecDeque::from([Err(std::io::Error::other("busy after group kill")), Ok(())]),
    };
    let control = ContainmentTestControl {
        tier: ContainmentTier::FullContainment,
        children: VecDeque::from([c3, c4, c5]),
    };
    let mut runner = StdProcessRunner::with_clock_control_and_timeout(
        Arc::new(ManualClock::new()),
        control,
        CliTimeoutSecs::const_new::<5>(),
    );

    if let Ok(mut h3) = runner.spawn(&spec) {
        assert!(h3.kill().is_err());
        assert_eq!(h3.poll_stop_status(), ProcessStopStatus::Inconclusive);
        let status = h3.poll_stop_status();
        assert_eq!(
            status.termination().map(ConfirmedTermination::basis),
            Some(TerminationProofBasis::LeaderReapedGroupAbsent)
        );
        assert_eq!(
            status.termination().map(ConfirmedTermination::escape_status),
            Some(SessionEscapeStatus::EscapeDetected)
        );
    }

    if let Ok(mut h4) = runner.spawn(&spec) {
        assert!(h4.try_wait().is_err());
        assert_eq!(h4.kill(), Ok(()));
        assert_eq!(
            h4.poll_stop_status().termination().map(ConfirmedTermination::basis),
            Some(TerminationProofBasis::CgroupV2Empty)
        );
    }

    if let Ok(mut h5) = runner.spawn(&spec) {
        assert!(h5.kill().is_err());
        assert!(h5.kill().is_err());
        assert_eq!(h5.kill(), Ok(()));
        assert_eq!(
            h5.poll_stop_status().termination().map(ConfirmedTermination::basis),
            Some(TerminationProofBasis::CgroupV2Empty)
        );
    }
}
