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
                let stdout_stream = control.start_stdout(&mut child)?;
                assert!(stdout_stream.is_some());
                assert!(control.start_stdout(&mut child)?.is_none());
                reap_real_child(&mut child);
                if let Some(stream) = stdout_stream {
                    let mut slot = stream.into_slot();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while slot.poll("stdout") == Ok(false) {
                        assert!(Instant::now() < deadline, "timed out draining stdout stream");
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(slot.poll("stdout"), Ok(true));
                }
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
                let stderr_stream = control.start_stderr(&mut child)?;
                assert!(stderr_stream.is_some());
                assert!(control.start_stderr(&mut child)?.is_none());
                reap_real_child(&mut child);
                if let Some(stream) = stderr_stream {
                    let mut slot = stream.into_slot();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while slot.poll("stderr") == Ok(false) {
                        assert!(Instant::now() < deadline, "timed out draining stderr stream");
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(slot.poll("stderr"), Ok(true));
                    assert_eq!(slot.into_bytes(), b"");
                }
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
        let stdout_stream = control.start_stdout(&mut child)?;
        assert!(stdout_stream.is_some());
        assert!(control.start_stdout(&mut child)?.is_none());
        let stderr_stream = control.start_stderr(&mut child)?;
        assert!(stderr_stream.is_some());
        assert!(control.start_stderr(&mut child)?.is_none());
        reap_real_child(&mut child);
        for (name, stream) in [("stdout", stdout_stream), ("stderr", stderr_stream)] {
            if let Some(stream) = stream {
                let mut slot = stream.into_slot();
                let deadline = Instant::now() + Duration::from_secs(5);
                while slot.poll(name) == Ok(false) {
                    assert!(Instant::now() < deadline, "timed out draining {name} stream");
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(slot.poll(name), Ok(true));
            }
        }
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
    assert_eq!(
        super::super::classify_kill_zero_output(false, "kill: -1: Operation not permitted\n")
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert!(super::super::classify_kill_zero_output(false, "").is_err());
}

#[cfg(unix)]
#[test]
fn resolves_macos_group_probe_across_ps_and_kill_zero_outcomes() -> std::io::Result<()> {
    use std::io::ErrorKind;

    use super::super::{Answer, classify_kill_zero_output, resolve_macos_group_probe};

    let rows = |text: &str| Ok(Answer { succeeded: true, text: text.to_owned() });
    let probe = |ps, success, text| {
        resolve_macos_group_probe(ps, 42, || classify_kill_zero_output(success, text))
    };
    assert_eq!(probe(rows("42 42 Z+\n"), true, "")?, GroupProbeStatus::NoLiveMembers);
    assert_eq!(
        probe(rows("42 42 S+\n"), false, "No such process")?,
        GroupProbeStatus::LiveMembersRemain
    );
    assert!(probe(rows("malformed\n"), false, "No such process").is_err());
    let failed = Ok(Answer { succeeded: false, text: String::new() });
    assert_eq!(probe(failed, false, "No such process")?, GroupProbeStatus::NoLiveMembers);

    for error in [ErrorKind::PermissionDenied, ErrorKind::TimedOut] {
        let missing = || Err(error.into());
        assert_eq!(probe(missing(), true, "")?, GroupProbeStatus::LiveMembersRemain);
        assert_eq!(
            probe(missing(), false, "Operation not permitted")?,
            GroupProbeStatus::RestrictedVisibility
        );
        assert_eq!(probe(missing(), false, "No such process")?, GroupProbeStatus::NoLiveMembers);
        assert!(probe(missing(), false, "").is_err());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn a_late_ps_allows_the_stop_check_only_after_leader_exit() -> std::io::Result<()> {
    use std::io::ErrorKind;

    use super::super::Answer;
    use super::super::process_group::resolve_macos_group_kill;

    let pid = PosixPid::const_new::<42>();
    let late = |probe| resolve_macos_group_kill(Err(ErrorKind::TimedOut.into()), pid, probe);
    assert!(!late(|_| Ok(false))?);
    assert!(late(|leader| Ok(leader.as_u32() == 42))?);
    assert!(!late(|_| Err(nix::errno::Errno::ECHILD.into()))?);
    assert_eq!(late(|_| Err(ErrorKind::Other.into())).unwrap_err().kind(), ErrorKind::Other);

    let live = Answer { succeeded: true, text: "42 42 Z\n43 42 S\n".to_owned() };
    assert!(!resolve_macos_group_kill(Ok(live), pid, |_| Ok(true))?);
    let exiting = Answer { succeeded: true, text: "42 42 ?E\n".to_owned() };
    assert!(resolve_macos_group_kill(Ok(exiting), pid, |_| Ok(false))?);
    Ok(())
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

#[cfg(unix)]
#[test]
fn probes_linux_proc_group_and_zombie_paths_deterministically() {
    use std::ffi::OsString;
    use std::fs;
    use std::io;
    use std::os::unix::ffi::OsStringExt as _;

    use super::super::{
        is_proc_vanished_error, probe_linux_process_group_stopped_in, read_proc_dir_entries,
    };

    assert!(is_proc_vanished_error(&io::Error::new(io::ErrorKind::NotFound, "gone")));
    assert!(is_proc_vanished_error(&io::Error::from_raw_os_error(3)));
    assert!(!is_proc_vanished_error(&io::Error::new(io::ErrorKind::PermissionDenied, "denied")));

    let root = std::env::temp_dir().join(format!("symbiote-fake-proc-{}", std::process::id()));
    drop(fs::remove_dir_all(&root));
    assert!(fs::create_dir_all(root.join("self")).is_ok());

    let pgid = PosixPid::const_new::<42>();
    assert_eq!(
        probe_linux_process_group_stopped_in(&root, pgid, &mut || Ok(true), &mut |_| Ok(vec![]))
            .ok(),
        Some(GroupProbeStatus::NoLiveMembers)
    );
    assert!(
        probe_linux_process_group_stopped_in(
            &root,
            pgid,
            &mut || Err(io::Error::other("kill0")),
            &mut |_| Ok(vec![]),
        )
        .is_err()
    );
    assert!(
        probe_linux_process_group_stopped_in(&root, pgid, &mut || Ok(false), &mut |_| Ok(vec![]))
            .is_err()
    );
    assert!(read_proc_dir_entries(&root.join("missing")).is_err());

    let restricted = "20 1 0:4 / /proc rw,hidepid=2 - proc proc rw\n";
    assert!(fs::write(root.join("self/mountinfo"), restricted).is_ok());
    assert_eq!(
        probe_linux_process_group_stopped_in(&root, pgid, &mut || Ok(false), &mut |_| Ok(vec![]))
            .ok(),
        Some(GroupProbeStatus::RestrictedVisibility)
    );

    let unrestricted = "20 1 0:4 / /proc rw - proc proc rw\n";
    assert!(fs::write(root.join("self/mountinfo"), unrestricted).is_ok());
    assert!(
        probe_linux_process_group_stopped_in(&root, pgid, &mut || Ok(false), &mut |_| {
            Err(io::Error::other("read_dir"))
        })
        .is_err()
    );
    assert!(
        probe_linux_process_group_stopped_in(&root, pgid, &mut || Ok(false), &mut |_| {
            Ok(vec![Err(io::Error::other("entry"))])
        })
        .is_err()
    );

    // Non-UTF-8, non-numeric, vanished stat, different pgid, vanished status, and zombie member.
    assert!(fs::create_dir_all(root.join("100")).is_ok());
    assert!(fs::write(root.join("100/stat"), "100 (other) S 1 99\n").is_ok());
    assert!(fs::create_dir_all(root.join("101")).is_ok());
    assert!(fs::write(root.join("101/stat"), "101 (gone) S 1 42\n").is_ok());
    assert!(fs::create_dir_all(root.join("102")).is_ok());
    assert!(fs::write(root.join("102/stat"), "102 (zomb) Z 1 42\n").is_ok());
    assert!(fs::write(root.join("102/status"), "State:\tZ (zombie)\nThreads:\t1\n").is_ok());
    let mut entries = read_proc_dir_entries(&root).unwrap_or_default();
    entries.push(Ok(OsString::from_vec(vec![0xff])));
    entries.push(Ok(OsString::from("999999")));
    assert_eq!(
        probe_linux_process_group_stopped_in(&root, pgid, &mut || Ok(false), &mut |_| {
            Ok(entries
                .iter()
                .map(|item| {
                    item.as_ref()
                        .map_or_else(|e| Err(io::Error::other(e.to_string())), |v| Ok(v.clone()))
                })
                .collect())
        })
        .ok(),
        Some(GroupProbeStatus::NoLiveMembers)
    );

    // Live member returns LiveMembersRemain; malformed stat/status and EISDIR stat/status return Err.
    drop(fs::remove_dir_all(&root));
}

#[cfg(unix)]
#[test]
fn probes_linux_proc_group_live_member_and_malformed_stat_or_status_errors() {
    use std::fs;

    use super::super::{probe_linux_process_group_stopped_in, read_proc_dir_entries};

    let root = std::env::temp_dir().join(format!("symbiote-fake-proc-err-{}", std::process::id()));
    drop(fs::remove_dir_all(&root));
    assert!(fs::create_dir_all(root.join("self")).is_ok());
    assert!(fs::write(root.join("self/mountinfo"), "20 1 0:4 / /proc rw - proc proc rw\n").is_ok());
    assert!(fs::create_dir_all(root.join("102")).is_ok());
    assert!(fs::write(root.join("102/stat"), "102 (live) S 1 42\n").is_ok());
    let pgid = PosixPid::const_new::<42>();

    assert!(fs::write(root.join("102/status"), "State:\tS (sleeping)\nThreads:\t1\n").is_ok());
    assert_eq!(
        probe_linux_process_group_stopped_in(
            &root,
            pgid,
            &mut || Ok(false),
            &mut read_proc_dir_entries,
        )
        .ok(),
        Some(GroupProbeStatus::LiveMembersRemain)
    );
    assert!(fs::write(root.join("102/status"), "corrupt\n").is_ok());
    assert!(
        probe_linux_process_group_stopped_in(
            &root,
            pgid,
            &mut || Ok(false),
            &mut read_proc_dir_entries,
        )
        .is_err()
    );
    drop(fs::remove_file(root.join("102/status")));
    assert!(fs::create_dir_all(root.join("102/status")).is_ok());
    assert!(
        probe_linux_process_group_stopped_in(
            &root,
            pgid,
            &mut || Ok(false),
            &mut read_proc_dir_entries,
        )
        .is_err()
    );
    assert!(fs::write(root.join("102/stat"), "bad-stat").is_ok());
    assert!(
        probe_linux_process_group_stopped_in(
            &root,
            pgid,
            &mut || Ok(false),
            &mut read_proc_dir_entries,
        )
        .is_err()
    );
    drop(fs::remove_file(root.join("102/stat")));
    assert!(fs::create_dir_all(root.join("102/stat")).is_ok());
    assert!(
        probe_linux_process_group_stopped_in(
            &root,
            pgid,
            &mut || Ok(false),
            &mut read_proc_dir_entries,
        )
        .is_err()
    );

    drop(fs::remove_dir_all(&root));
}

#[cfg(unix)]
#[test]
fn probes_linux_leader_zombie_status_and_ps_fallback_deterministically() {
    use std::fs;
    use std::io;

    use super::super::{Answer, probe_linux_leader_is_zombie_in};

    let root = std::env::temp_dir().join(format!("symbiote-fake-proc-z-{}", std::process::id()));
    drop(fs::remove_dir_all(&root));
    assert!(fs::create_dir_all(root.join("103")).is_ok());

    let pid103 = PosixPid::const_new::<103>();
    assert!(fs::write(root.join("103/status"), "State:\tZ (zombie)\nThreads:\t1\n").is_ok());
    assert_eq!(
        probe_linux_leader_is_zombie_in(&root, pid103, &mut |_| unreachable_ps()).ok(),
        Some(true)
    );
    assert!(fs::write(root.join("103/status"), "State:\tS (sleeping)\nThreads:\t1\n").is_ok());
    assert_eq!(
        probe_linux_leader_is_zombie_in(&root, pid103, &mut |_| unreachable_ps()).ok(),
        Some(false)
    );
    assert!(fs::write(root.join("103/status"), "State:\tX (dead)\nThreads:\t0\n").is_ok());
    assert_eq!(
        probe_linux_leader_is_zombie_in(&root, pid103, &mut |_| unreachable_ps())
            .err()
            .map(|err| err.kind()),
        Some(io::ErrorKind::NotFound)
    );
    assert!(fs::write(root.join("103/status"), "corrupt").is_ok());
    assert_eq!(
        probe_linux_leader_is_zombie_in(&root, pid103, &mut |_| unreachable_ps())
            .err()
            .map(|err| err.kind()),
        Some(io::ErrorKind::Other)
    );

    let missing_pid = PosixPid::const_new::<104>();
    assert_eq!(
        probe_linux_leader_is_zombie_in(&root, missing_pid, &mut |_| {
            Ok(Answer { succeeded: true, text: "Z 1\n".to_owned() })
        })
        .ok(),
        Some(true)
    );
    assert!(
        probe_linux_leader_is_zombie_in(&root, missing_pid, &mut |_| {
            Ok(Answer { succeeded: true, text: "corrupt\n".to_owned() })
        })
        .is_err()
    );
    assert!(
        probe_linux_leader_is_zombie_in(&root, missing_pid, &mut |_| {
            Ok(Answer { succeeded: false, text: String::new() })
        })
        .is_err()
    );
    assert!(
        probe_linux_leader_is_zombie_in(&root, missing_pid, &mut |_| {
            Err(io::Error::other("ps-io"))
        })
        .is_err()
    );

    drop(fs::remove_dir_all(&root));
}

#[cfg(unix)]
fn unreachable_ps() -> std::io::Result<super::super::Answer> {
    Err(std::io::Error::other("ps fallback should not be called"))
}

#[cfg(target_os = "linux")]
fn make_prepared_linux_leaf(
    root: &crate::cgroup::CgroupV2Root,
) -> std::io::Result<crate::cgroup::CgroupV2Leaf<crate::cgroup::OsCgroupV2Fs>> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let idx = SEQ.fetch_add(1, Ordering::Relaxed);
    let leaf_dir = root.as_path().join(format!("leaf-{idx}"));
    std::fs::create_dir_all(&leaf_dir)?;
    std::fs::write(leaf_dir.join("cgroup.procs"), "")?;
    std::fs::write(leaf_dir.join("cgroup.kill"), "")?;
    Ok(crate::cgroup::CgroupV2Leaf::prepared_os_leaf_in_existing_dir(leaf_dir))
}

#[cfg(target_os = "linux")]
fn wait_for_linux_cgroup_launcher_exec(
    managed: &crate::runner::OsManagedChild,
    leaf_dir: &std::path::Path,
) {
    let pid = managed.child.id();
    let expected_pid = pid.to_string();
    let procs_path = leaf_dir.join("cgroup.procs");
    let cmdline_path = format!("/proc/{pid}/cmdline");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let wrote_pid =
            std::fs::read_to_string(&procs_path).is_ok_and(|s| s.trim() == expected_pid);
        let execed_sleep =
            std::fs::read(&cmdline_path).is_ok_and(|cmd| cmd.starts_with(b"/bin/sleep\0"));
        if wrote_pid && execed_sleep {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        std::fs::read(&cmdline_path).is_ok_and(|cmd| cmd.starts_with(b"/bin/sleep\0")),
        "cgroup launcher did not finish exec'ing /bin/sleep before deadline"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn exercises_linux_os_process_control_and_managed_child_cgroup_hooks() {
    use std::fs;

    use crate::cgroup::CgroupV2Root;

    let base = std::env::temp_dir().join(format!("symbiote-linux-cg-{}", std::process::id()));
    drop(fs::remove_dir_all(&base));
    let ready_dir = base.join("ready");
    let unready_dir = base.join("unready");
    assert!(fs::create_dir_all(&ready_dir).is_ok());
    assert!(fs::create_dir_all(&unready_dir).is_ok());
    assert!(fs::write(ready_dir.join("cgroup.procs"), "").is_ok());
    assert!(fs::write(ready_dir.join("cgroup.kill"), "").is_ok());

    let Some(ready_root) = CgroupV2Root::try_new(ready_dir.to_string_lossy().as_ref()).ok() else {
        return;
    };
    let Some(unready_root) = CgroupV2Root::try_new(unready_dir.to_string_lossy().as_ref()).ok()
    else {
        return;
    };

    let ready_ctrl = OsProcessControl::with_cgroup_v2_root(ready_root.clone());
    assert_eq!(ready_ctrl.containment_tier(), ContainmentTier::FullContainment);
    let mut unready_ctrl = OsProcessControl::with_cgroup_v2_root(unready_root);
    assert_eq!(unready_ctrl.containment_tier(), ContainmentTier::ProcessGroupOnly);

    let Some(sleep_spec) = ProgramName::try_new("/bin/sleep")
        .ok()
        .zip(CommandArgs::try_new(vec!["5".to_owned()]).ok())
        .map(|(program, args)| CommandSpec {
            program,
            args,
            stdin: CommandStdin::empty(),
            working_dir: None,
        })
    else {
        return;
    };
    let policy = ChildEnvPolicy::minimal();

    assert!(unready_ctrl.spawn_child(&sleep_spec, &policy).is_err());

    if let Ok(missing_prog) = ProgramName::try_new("/nonexistent/symbiote-missing-bin") {
        let bad_spec = CommandSpec {
            program: missing_prog,
            args: CommandArgs::empty(),
            stdin: CommandStdin::empty(),
            working_dir: None,
        };
        assert!(
            OsProcessControl::spawn_child_in_cgroup_with(
                &ready_root,
                &bad_spec,
                &policy,
                make_prepared_linux_leaf,
            )
            .is_err()
        );
    }

    let spawned = OsProcessControl::spawn_child_in_cgroup_with(
        &ready_root,
        &sleep_spec,
        &policy,
        make_prepared_linux_leaf,
    );
    assert!(spawned.is_ok());
    if let Ok(mut managed) = spawned {
        let leaf_dir = managed.cgroup.as_ref().map(|leaf| leaf.leaf_dir().to_path_buf());
        assert_eq!(managed.containment_tier(), ContainmentTier::FullContainment);
        assert_eq!(managed.probe_group_has_only_zombies().ok(), Some(false));
        if let Some(ref ldir) = leaf_dir {
            wait_for_linux_cgroup_launcher_exec(&managed, ldir);
            assert!(fs::write(ldir.join("cgroup.procs"), "12345\n").is_ok());
            assert_eq!(
                managed.probe_group_stopped().ok(),
                Some(GroupProbeStatus::LiveMembersRemain)
            );
            assert!(fs::write(ldir.join("cgroup.procs"), "not-a-pid\n").is_ok());
            assert!(managed.probe_group_stopped().is_err());
            assert!(fs::write(ldir.join("cgroup.procs"), "").is_ok());
            assert_eq!(
                managed.probe_group_stopped().ok(),
                Some(GroupProbeStatus::LiveMembersRemain)
            );
        }
        assert!(managed.kill_process_group().is_ok());
        drop(managed.child.wait());
        assert_eq!(managed.probe_group_stopped().ok(), Some(GroupProbeStatus::NoLiveMembers));
        assert!(managed.finalize_containment().is_err());
        if let Some(ref ldir) = leaf_dir {
            drop(fs::remove_file(ldir.join("cgroup.procs")));
            drop(fs::remove_file(ldir.join("cgroup.kill")));
        }
        assert_eq!(managed.finalize_containment().ok(), Some(()));
    }

    drop(fs::remove_dir_all(&base));
}

#[cfg(target_os = "linux")]
#[test]
fn propagates_linux_cgroup_kill_error_from_managed_child() {
    use std::fs;

    use crate::cgroup::CgroupV2Root;

    let base = std::env::temp_dir().join(format!("symbiote-linux-cg-err-{}", std::process::id()));
    drop(fs::remove_dir_all(&base));
    assert!(fs::create_dir_all(&base).is_ok());
    let Some(root) = CgroupV2Root::try_new(base.to_string_lossy().as_ref()).ok() else {
        return;
    };
    let Some(sleep_spec) = ProgramName::try_new("/bin/sleep")
        .ok()
        .zip(CommandArgs::try_new(vec!["5".to_owned()]).ok())
        .map(|(program, args)| CommandSpec {
            program,
            args,
            stdin: CommandStdin::empty(),
            working_dir: None,
        })
    else {
        return;
    };
    let spawned = OsProcessControl::spawn_child_in_cgroup_with(
        &root,
        &sleep_spec,
        &ChildEnvPolicy::minimal(),
        make_prepared_linux_leaf,
    );
    assert!(spawned.is_ok());
    if let Ok(mut managed) = spawned {
        if let Some(ldir) = managed.cgroup.as_ref().map(|leaf| leaf.leaf_dir().to_path_buf()) {
            wait_for_linux_cgroup_launcher_exec(&managed, &ldir);
            drop(fs::remove_file(ldir.join("cgroup.kill")));
            assert!(fs::create_dir_all(ldir.join("cgroup.kill")).is_ok());
            assert!(managed.kill_process_group().is_err());
            drop(fs::remove_dir_all(ldir.join("cgroup.kill")));
            drop(fs::remove_file(ldir.join("cgroup.procs")));
        }
        drop(managed.child.wait());
        assert_eq!(managed.finalize_containment().ok(), Some(()));
    }
    drop(fs::remove_dir_all(&base));
}

/// Ask about group 42 in a `/proc` that holds its zombie leader and process 103.
#[cfg(unix)]
fn probe_group_beside_an_ended_process(
    label: &str,
    stat: &str,
    status: &str,
) -> Result<GroupProbeStatus, String> {
    use std::fs;

    use super::super::{probe_linux_process_group_stopped_in, read_proc_dir_entries};

    let root = std::env::temp_dir().join(format!("symbiote-proc-{label}-{}", std::process::id()));
    drop(fs::remove_dir_all(&root));
    let files = [
        ("self", "mountinfo", "20 1 0:4 / /proc rw - proc proc rw\n"),
        ("42", "stat", "42 (leader) Z 1 42 42\n"),
        ("42", "status", "State:\tZ (zombie)\nThreads:\t1\n"),
        ("103", "stat", stat),
        ("103", "status", status),
    ];
    for (dir, name, text) in files {
        assert!(fs::create_dir_all(root.join(dir)).is_ok(), "no directory {dir}");
        assert!(fs::write(root.join(dir).join(name), text).is_ok(), "no file {dir}/{name}");
    }
    let probed = probe_linux_process_group_stopped_in(
        &root,
        PosixPid::const_new::<42>(),
        &mut || Ok(false),
        &mut read_proc_dir_entries,
    );
    drop(fs::remove_dir_all(&root));
    probed.map_err(|err| err.to_string())
}

/// Linux gives the group of a process as -1 when it was reaped after its `stat` was opened.
///
/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-25`).
#[cfg(unix)]
#[test]
fn linux_group_scan_passes_over_a_process_reaped_before_its_stat() {
    let probed = probe_group_beside_an_ended_process(
        "no-group",
        "103 (other) X 0 -1 -1 0 -1 4228108\n",
        "State:\tX (dead)\nThreads:\t0\n",
    );

    assert_eq!(
        probed,
        Ok(GroupProbeStatus::NoLiveMembers),
        "a process without a group stopped the scan"
    );
}

/// Linux gives a process no threads when it was reaped after its `status` was opened.
///
/// Bound to `spec/features/adapter-cli.feature` (`@ACLI-25`).
#[cfg(unix)]
#[test]
fn linux_group_scan_passes_over_a_member_reaped_before_its_status() {
    let probed = probe_group_beside_an_ended_process(
        "no-threads",
        "103 (member) Z 1 42 42\n",
        "State:\tX (dead)\nThreads:\t0\n",
    );

    assert_eq!(
        probed,
        Ok(GroupProbeStatus::NoLiveMembers),
        "a process without threads stopped the scan"
    );
}
