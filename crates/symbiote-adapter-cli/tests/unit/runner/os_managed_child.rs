use super::*;

fn spawn_sleep_child() -> Option<crate::runner::OsManagedChild> {
    let mut control = OsProcessControl::new();
    let spec = sample_spec("/bin/sh", &["-c", "exec sleep 30"], "")?;
    control.spawn_child(&spec, &ChildEnvPolicy::minimal()).ok()
}

mod managed_child_port {
    use super::*;

    mod poll_leader_state {
        use super::*;

        #[test]
        fn observes_running_while_active_and_reaps_cleanly() {
            let child = spawn_sleep_child();
            assert!(child.is_some());
            if let Some(mut child) = child {
                assert_eq!(child.poll_leader_state().ok(), Some(LeaderPollStatus::Running));
                reap_real_child(&mut child);
                assert_eq!(child.probe_reaped_group_absent().ok(), Some(true));
            }
        }

        #[test]
        fn preserves_normal_and_signaled_exits_for_the_reaper() -> std::io::Result<()> {
            let mut control = OsProcessControl::new();
            for (script, expected) in [
                ("read line; exit 0", ProcessExit::SUCCESS),
                ("read line; kill -KILL $$", ProcessExit::Signaled),
            ] {
                let spec = sample_spec("/bin/sh", &["-c", script], "").expect("shell command");
                let mut child = control.spawn_child(&spec, &ChildEnvPolicy::minimal())?;

                // The shell cannot exit until we close its input.
                for _ in 0..2 {
                    assert_eq!(child.poll_leader_state()?, LeaderPollStatus::Running);
                }
                drop(child.child.stdin.take());
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut state = child.poll_leader_state()?;
                while state == LeaderPollStatus::Running {
                    assert!(Instant::now() < deadline, "child still running: {script}");
                    thread::yield_now();
                    state = child.poll_leader_state()?;
                }

                assert_eq!(state, LeaderPollStatus::ExitedUnreaped);
                assert_eq!(child.poll_leader_state()?, LeaderPollStatus::ExitedUnreaped);
                assert_eq!(child.try_wait_exit()?, Some(expected));
                #[cfg(target_os = "macos")]
                assert_eq!(
                    child.poll_leader_state().unwrap_err().raw_os_error(),
                    Some(rustix::io::Errno::CHILD.raw_os_error())
                );
            }
            Ok(())
        }
    }

    mod try_wait_exit {
        use super::*;

        #[test]
        fn returns_none_while_running_and_exit_after_kill() {
            let child = spawn_sleep_child();
            assert!(child.is_some());
            if let Some(mut child) = child {
                assert_eq!(child.try_wait_exit().ok(), Some(None));
                drop(child.kill_direct_child());
                let deadline = Instant::now() + Duration::from_secs(60);
                let mut exited = None;
                while Instant::now() < deadline {
                    if let Ok(Some(exit)) = child.try_wait_exit() {
                        exited = Some(exit);
                        break;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(exited.is_some());
            }
        }
    }

    mod kill_process_group {
        use super::*;

        #[test]
        fn signals_active_process_group() {
            let child = spawn_sleep_child();
            assert!(child.is_some());
            if let Some(mut child) = child {
                let outcome = child.kill_process_group();
                assert!(outcome.is_ok());
                reap_real_child(&mut child);
            }
        }
    }

    mod kill_direct_child {
        use super::*;

        #[test]
        fn kills_direct_child_without_error() {
            let child = spawn_sleep_child();
            assert!(child.is_some());
            if let Some(mut child) = child {
                assert!(child.kill_direct_child().is_ok());
                reap_real_child(&mut child);
            }
        }
    }

    mod probe_group_has_only_zombies {
        use super::*;

        #[test]
        fn probes_running_group_without_claiming_only_zombies() {
            let child = spawn_sleep_child();
            assert!(child.is_some());
            if let Some(mut child) = child {
                assert_eq!(child.probe_group_has_only_zombies().ok(), Some(false));
                reap_real_child(&mut child);
            }
        }
    }

    mod probe_group_stopped {
        use super::*;

        #[test]
        fn observes_live_members_then_no_live_members_after_reap() {
            let child = spawn_sleep_child();
            assert!(child.is_some());
            if let Some(mut child) = child {
                assert_eq!(
                    child.probe_group_stopped().ok(),
                    Some(GroupProbeStatus::LiveMembersRemain)
                );
                reap_real_child(&mut child);
                assert_eq!(child.probe_group_stopped().ok(), Some(GroupProbeStatus::NoLiveMembers));
            }
        }
    }

    mod probe_reaped_group_absent {
        use super::*;

        #[test]
        fn reports_present_while_running_and_absent_after_reap() {
            let child = spawn_sleep_child();
            assert!(child.is_some());
            if let Some(mut child) = child {
                assert_eq!(child.probe_reaped_group_absent().ok(), Some(false));
                reap_real_child(&mut child);
                assert_eq!(child.probe_reaped_group_absent().ok(), Some(true));
            }
        }
    }

    mod containment_tier {
        use super::*;

        #[test]
        fn reports_process_group_only_without_cgroup_leaf() {
            let child = spawn_sleep_child();
            assert!(child.is_some());
            if let Some(mut child) = child {
                assert_eq!(child.containment_tier(), ContainmentTier::ProcessGroupOnly);
                reap_real_child(&mut child);
            }
        }
    }

    mod finalize_containment {
        use super::*;

        #[test]
        fn succeeds_for_process_group_only_child() {
            let child = spawn_sleep_child();
            assert!(child.is_some());
            if let Some(mut child) = child {
                reap_real_child(&mut child);
                assert!(child.finalize_containment().is_ok());
            }
        }
    }
}
