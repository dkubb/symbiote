use super::*;

struct DefaultTraitChild;
impl ManagedChildPort for DefaultTraitChild {
    fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
        Ok(LeaderPollStatus::Running)
    }
    fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
        Ok(None)
    }
    fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
        Ok(GroupKillOutcome::Signaled)
    }
    fn kill_direct_child(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct FullTierDefaultChild;
impl ManagedChildPort for FullTierDefaultChild {
    fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
        Ok(LeaderPollStatus::Running)
    }
    fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
        Ok(None)
    }
    fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
        Ok(GroupKillOutcome::Signaled)
    }
    fn kill_direct_child(&mut self) -> std::io::Result<()> {
        Ok(())
    }
    fn containment_tier(&self) -> ContainmentTier {
        ContainmentTier::FullContainment
    }
}

struct DefaultTraitControl;
impl ProcessControlPort for DefaultTraitControl {
    type Child = DefaultTraitChild;
    fn spawn_child(
        &mut self,
        _spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
    ) -> std::io::Result<Self::Child> {
        Ok(DefaultTraitChild)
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
        Ok(None)
    }
    fn start_stderr(
        &mut self,
        _child: &mut Self::Child,
    ) -> std::io::Result<Option<ChildOutputStream>> {
        Ok(None)
    }
}

mod new {
    use super::*;

    #[test]
    fn constructs_default_os_process_control_without_cgroup_root() {
        let control = OsProcessControl::new();
        assert_eq!(control, OsProcessControl::new());
        assert_eq!(control.cgroup_v2_root(), None);
    }
}

mod with_cgroup_v2_root {
    use super::*;

    #[test]
    fn configures_explicit_cgroup_v2_root() {
        if let Ok(root) = crate::cgroup::CgroupV2Root::try_new("/sys/fs/cgroup/symbiote-test") {
            let with_root = OsProcessControl::with_cgroup_v2_root(root.clone());
            assert_eq!(with_root.cgroup_v2_root(), Some(&root));
        }
    }
}

mod cgroup_v2_root {
    use super::*;

    #[test]
    fn returns_none_by_default_and_some_when_configured() {
        assert_eq!(OsProcessControl::new().cgroup_v2_root(), None);
        if let Ok(root) = crate::cgroup::CgroupV2Root::try_new("/sys/fs/cgroup/symbiote-test") {
            let with_root = OsProcessControl::with_cgroup_v2_root(root.clone());
            assert_eq!(with_root.cgroup_v2_root(), Some(&root));
        }
    }
}

mod process_control_port {
    use super::*;

    mod containment_tier {
        use super::*;

        #[test]
        fn reports_process_group_only_without_active_linux_cgroup() {
            assert_eq!(
                OsProcessControl::new().containment_tier(),
                ContainmentTier::ProcessGroupOnly
            );
            if let Ok(root) = crate::cgroup::CgroupV2Root::try_new("/sys/fs/cgroup/symbiote-test") {
                let with_root = OsProcessControl::with_cgroup_v2_root(root);
                assert_eq!(with_root.containment_tier(), ContainmentTier::ProcessGroupOnly);
            }
        }
    }

    mod spawn_child {
        use super::*;

        #[test]
        fn spawns_os_managed_child_and_reaps_cleanly() {
            let mut control = OsProcessControl::new();
            let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                let mut child = control.spawn_child(&spec, &ChildEnvPolicy::minimal())?;
                assert!(format!("{child:?}").contains("OsManagedChild"));
                reap_real_child(&mut child);
                Ok::<(), std::io::Error>(())
            });
            assert!(matches!(checked, Some(Ok(()))));
        }
    }

    mod start_stdin {
        use super::*;

        #[test]
        fn returns_none_for_empty_stdin_idempotently() {
            let mut control = OsProcessControl::new();
            let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                let mut child = control.spawn_child(&spec, &ChildEnvPolicy::minimal())?;
                assert!(control.start_stdin(&mut child, &spec.stdin)?.is_none());
                assert!(control.start_stdin(&mut child, &spec.stdin)?.is_none());
                reap_real_child(&mut child);
                Ok::<(), std::io::Error>(())
            });
            assert!(matches!(checked, Some(Ok(()))));
        }
    }

    mod start_stdout {
        use super::*;

        #[test]
        fn takes_stdout_pipe_once_idempotently() {
            let mut control = OsProcessControl::new();
            let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                let mut child = control.spawn_child(&spec, &ChildEnvPolicy::minimal())?;
                assert!(control.start_stdout(&mut child)?.is_some());
                assert!(control.start_stdout(&mut child)?.is_none());
                reap_real_child(&mut child);
                Ok::<(), std::io::Error>(())
            });
            assert!(matches!(checked, Some(Ok(()))));
        }
    }

    mod start_stderr {
        use super::*;

        #[test]
        fn takes_stderr_pipe_once_idempotently() {
            let mut control = OsProcessControl::new();
            let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                let mut child = control.spawn_child(&spec, &ChildEnvPolicy::minimal())?;
                assert!(control.start_stderr(&mut child)?.is_some());
                assert!(control.start_stderr(&mut child)?.is_none());
                reap_real_child(&mut child);
                Ok::<(), std::io::Error>(())
            });
            assert!(matches!(checked, Some(Ok(()))));
        }
    }
}

#[test]
fn spawns_child_and_takes_pipes_idempotently() {
    let mut control = OsProcessControl::new();
    assert_eq!(control, OsProcessControl::new());
    assert_eq!(control.cgroup_v2_root(), None);
    assert_eq!(control.containment_tier(), ContainmentTier::ProcessGroupOnly);

    let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
        let mut child = control.spawn_child(&spec, &ChildEnvPolicy::minimal())?;
        assert!(format!("{child:?}").contains("OsManagedChild"));
        assert!(child.adopt_orphan_on_drop());
        assert_eq!(child.containment_tier(), ContainmentTier::ProcessGroupOnly);
        assert_eq!(child.session_escape_status(), SessionEscapeStatus::UnverifiedProcessGroupOnly);
        assert!(control.start_stdin(&mut child, &spec.stdin)?.is_none());
        assert!(control.start_stdin(&mut child, &spec.stdin)?.is_none());
        assert!(control.start_stdout(&mut child)?.is_some());
        assert!(control.start_stdout(&mut child)?.is_none());
        assert!(control.start_stderr(&mut child)?.is_some());
        assert!(control.start_stderr(&mut child)?.is_none());
        reap_real_child(&mut child);
        assert_eq!(child.probe_reaped_group_absent().ok(), Some(true));
        Ok::<(), std::io::Error>(())
    });
    assert!(matches!(checked, Some(Ok(()))));
}

#[test]
fn default_port_and_child_methods_fail_closed_and_retain_cgroup_root() {
    assert_eq!(DefaultTraitControl.containment_tier(), ContainmentTier::ProcessGroupOnly);

    if let Ok(root) = crate::cgroup::CgroupV2Root::try_new("/sys/fs/cgroup/symbiote-test") {
        let with_root = OsProcessControl::with_cgroup_v2_root(root.clone());
        assert_eq!(with_root.cgroup_v2_root(), Some(&root));
        assert_eq!(with_root.containment_tier(), ContainmentTier::ProcessGroupOnly);
    }

    let mut default_child = DefaultTraitChild;
    assert_eq!(default_child.probe_group_has_only_zombies().ok(), Some(false));
    assert!(matches!(
        default_child.probe_group_stopped(),
        Err(ref err) if err.kind() == std::io::ErrorKind::Unsupported
    ));
    assert!(matches!(
        default_child.probe_reaped_group_absent(),
        Err(ref err) if err.kind() == std::io::ErrorKind::Unsupported
    ));
    assert!(default_child.adopt_orphan_on_drop());
    assert_eq!(default_child.containment_tier(), ContainmentTier::ProcessGroupOnly);
    assert_eq!(
        default_child.session_escape_status(),
        SessionEscapeStatus::UnverifiedProcessGroupOnly
    );
    assert!(default_child.finalize_containment().is_ok());

    let full_default = FullTierDefaultChild;
    assert_eq!(full_default.containment_tier(), ContainmentTier::FullContainment);
    assert_eq!(full_default.session_escape_status(), SessionEscapeStatus::Contained);
    assert_eq!(
        ToggleTierChild { full: true }.session_escape_status(),
        SessionEscapeStatus::Contained
    );
    assert_eq!(
        ToggleTierChild { full: false }.session_escape_status(),
        SessionEscapeStatus::UnverifiedProcessGroupOnly
    );
}

struct ToggleTierChild {
    full: bool,
}

impl ManagedChildPort for ToggleTierChild {
    fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
        Ok(LeaderPollStatus::Running)
    }
    fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
        Ok(None)
    }
    fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
        Ok(GroupKillOutcome::Signaled)
    }
    fn kill_direct_child(&mut self) -> std::io::Result<()> {
        Ok(())
    }
    fn containment_tier(&self) -> ContainmentTier {
        if self.full { ContainmentTier::FullContainment } else { ContainmentTier::ProcessGroupOnly }
    }
}

#[test]
fn covers_process_group_parsers_and_safe_unix_error_paths() {
    #[cfg(target_os = "macos")]
    use super::super::process_group_has_only_zombies;
    use super::super::{
        parse_ps_group_has_only_zombies, parse_ps_group_stop_state, parse_ps_leader_is_zombie,
        parse_ps_linux_is_waitable_zombie,
    };
    #[cfg(unix)]
    use super::super::{
        probe_leader_is_zombie, probe_process_group_stopped, process_group_is_absent_via_kill_zero,
    };

    assert_eq!(parse_ps_group_has_only_zombies("\n  \n10 10 Z\n", 10), Some(true));
    assert_eq!(parse_ps_group_has_only_zombies("abc 10 Z\n", 10), None);
    assert_eq!(parse_ps_group_has_only_zombies("10\n", 10), None);
    assert_eq!(parse_ps_group_has_only_zombies("10 abc Z\n", 10), None);
    assert_eq!(parse_ps_group_has_only_zombies("10 10\n", 10), None);
    assert_eq!(parse_ps_group_has_only_zombies("10 10 Z extra\n", 10), None);

    assert_eq!(
        parse_ps_group_stop_state("\n  \n10 10 Z\n", 10),
        Some(GroupProbeStatus::NoLiveMembers)
    );
    assert_eq!(parse_ps_group_stop_state("abc 10 Z\n", 10), None);
    assert_eq!(parse_ps_group_stop_state("10\n", 10), None);
    assert_eq!(parse_ps_group_stop_state("10 abc Z\n", 10), None);
    assert_eq!(parse_ps_group_stop_state("10 10\n", 10), None);
    assert_eq!(parse_ps_group_stop_state("10 10 Z extra\n", 10), None);

    assert_eq!(parse_ps_leader_is_zombie("Z\nS\n"), None);
    assert_eq!(parse_ps_linux_is_waitable_zombie("\n  \nZ 1\n"), Some(true));
    assert_eq!(parse_ps_linux_is_waitable_zombie("Z 1\nS 1\n"), None);
    assert_eq!(parse_ps_linux_is_waitable_zombie("Z 1 extra\n"), None);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        use std::process::{Command, Stdio};

        let nonexistent_pid = PosixPid::MAX;
        assert!(probe_leader_is_zombie(nonexistent_pid).is_err());
        assert_eq!(
            probe_process_group_stopped(nonexistent_pid).ok(),
            Some(GroupProbeStatus::NoLiveMembers)
        );
        #[cfg(target_os = "macos")]
        assert_eq!(process_group_has_only_zombies(nonexistent_pid).ok(), Some(false));

        let spawned = Command::new("/bin/sleep")
            .arg("5")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn();
        assert!(spawned.is_ok());
        if let Ok(mut child) = spawned {
            let pgid = PosixPid::try_from_u32(child.id());
            assert!(pgid.is_some());
            if let Some(pgid) = pgid {
                assert_eq!(process_group_is_absent_via_kill_zero(pgid).ok(), Some(false));
            }
            drop(child.kill());
            drop(child.wait());
        }
    }
}

#[cfg(unix)]
#[test]
fn classifies_kill_outputs_and_validates_child_posix_pids() {
    assert_eq!(super::super::parse_child_posix_pid(42).ok(), Some(PosixPid::const_new::<42>()));
    assert_eq!(super::super::parse_child_posix_pid(MAX_POSIX_PID).ok(), Some(PosixPid::MAX));
    assert_eq!(
        super::super::parse_child_posix_pid(0).err().map(|err| err.kind()),
        Some(std::io::ErrorKind::InvalidInput)
    );
    assert_eq!(
        super::super::parse_child_posix_pid(u32::MAX).err().map(|err| err.kind()),
        Some(std::io::ErrorKind::InvalidInput)
    );

    assert_eq!(super::super::classify_kill_output(true, "").ok(), Some(GroupKillOutcome::Signaled));
    assert_eq!(
        super::super::classify_kill_output(false, "kill: -99: No such process\n").ok(),
        Some(GroupKillOutcome::NoSuchProcessGroup)
    );
    assert_eq!(
        super::super::classify_kill_output(false, "kill: -1: Operation not permitted\n").ok(),
        Some(GroupKillOutcome::PermissionDenied)
    );
    assert!(super::super::classify_kill_output(false, "kill: invalid signal\n").is_err());

    assert_eq!(super::super::classify_kill_zero_output(true, "").ok(), Some(false));
    assert_eq!(
        super::super::classify_kill_zero_output(false, "kill: -99: No such process\n").ok(),
        Some(true)
    );
    assert!(
        super::super::classify_kill_zero_output(false, "kill: -1: Operation not permitted\n")
            .is_err()
    );
}

#[cfg(unix)]
#[test]
fn resolves_macos_group_probe_across_ps_and_kill_zero_outcomes() {
    use std::io;

    assert_eq!(
        super::super::resolve_macos_group_probe(true, "42 42 Z+\n", 42, &mut || Ok(false)).ok(),
        Some(GroupProbeStatus::NoLiveMembers)
    );
    assert_eq!(
        super::super::resolve_macos_group_probe(true, "42 42 S+\n", 42, &mut || Ok(true)).ok(),
        Some(GroupProbeStatus::LiveMembersRemain)
    );
    assert!(
        super::super::resolve_macos_group_probe(true, "malformed\n", 42, &mut || Ok(true)).is_err()
    );
    assert_eq!(
        super::super::resolve_macos_group_probe(false, "", 42, &mut || Ok(true)).ok(),
        Some(GroupProbeStatus::NoLiveMembers)
    );
    assert!(super::super::resolve_macos_group_probe(false, "", 42, &mut || Ok(false)).is_err());
    assert!(
        super::super::resolve_macos_group_probe(false, "", 42, &mut || {
            Err(io::Error::other("kill-zero-io-error"))
        })
        .is_err()
    );
}

#[test]
fn posix_pid_accepts_signed_range_and_rejects_zero_or_overflow() {
    assert_eq!(PosixPid::try_from_u32(0), None);
    assert_eq!(PosixPid::try_from_u32(MAX_POSIX_PID + 1), None);
    assert_eq!(PosixPid::try_from_u32(u32::MAX), None);
    assert_eq!(PosixPid::try_from_u32(1).map(PosixPid::as_u32), Some(1));
    assert_eq!(PosixPid::const_new::<42>().as_u32(), 42);
    assert_eq!(PosixPid::try_from_u32(MAX_POSIX_PID).map(PosixPid::as_u32), Some(MAX_POSIX_PID));
    assert_eq!(PosixPid::MAX.as_u32(), MAX_POSIX_PID);
}
