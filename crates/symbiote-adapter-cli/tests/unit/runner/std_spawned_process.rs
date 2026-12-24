use super::*;

mod spawned_process {
    use super::*;

    mod try_wait {
        use super::*;

        #[test]
        fn polls_non_blocking_until_output_is_ready() {
            let mut spawner = StdProcessRunner::new();
            let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                let launched = spawner.spawn(&spec);
                assert!(launched.is_ok());
                if let Ok(mut handle) = launched {
                    let out = poll_until_done(&mut handle, Duration::from_secs(5));
                    assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("ok"));
                    assert!(handle.try_wait().is_err());
                }
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod kill {
        use super::*;

        #[test]
        fn terminates_running_child_and_is_idempotent() {
            let mut spawner = StdProcessRunner::new();
            let checked = sample_spec("/bin/sh", &["-c", "exec sleep 30"], "").map(|spec| {
                let launched = spawner.spawn(&spec);
                assert!(launched.is_ok());
                if let Ok(mut handle) = launched {
                    assert_eq!(handle.kill(), Ok(()));
                    assert_eq!(handle.kill(), Ok(()));
                }
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod poll_stop_status {
        use super::*;

        #[test]
        fn reports_still_running_before_kill_and_confirmed_after_kill() {
            let mut spawner = StdProcessRunner::new();
            let checked = sample_spec("/bin/sh", &["-c", "exec sleep 30"], "").map(|spec| {
                let launched = spawner.spawn(&spec);
                assert!(launched.is_ok());
                if let Ok(mut handle) = launched {
                    assert_eq!(handle.poll_stop_status(), ProcessStopStatus::StillRunning);
                    assert_eq!(handle.kill(), Ok(()));
                    assert!(handle.poll_stop_status().is_confirmed());
                }
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod poll_stop_status_after_kill_exhaustion {
        use std::io;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use symbiote_runtime::ManualClock;

        use super::*;
        use crate::{
            ChildOutputStream, ChildStdinStream, GroupKillOutcome, GroupProbeStatus,
            LeaderPollStatus, ManagedChildPort, ProcessControlPort,
        };

        struct RestrictedProcChild {
            reaps: Arc<AtomicUsize>,
            kills: Arc<AtomicUsize>,
            descendant_alive: Arc<AtomicBool>,
            reaped: bool,
        }

        impl ManagedChildPort for RestrictedProcChild {
            fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
                if self.reaped {
                    Ok(LeaderPollStatus::Reaped(ProcessExit::Signaled))
                } else {
                    Ok(LeaderPollStatus::ExitedUnreaped)
                }
            }

            fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
                self.reaps.fetch_add(1, Ordering::AcqRel);
                self.reaped = true;
                Ok(Some(ProcessExit::Signaled))
            }

            fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
                self.kills.fetch_add(1, Ordering::AcqRel);
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM"))
            }

            fn kill_direct_child(&mut self) -> io::Result<()> {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM"))
            }

            fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
                Ok(GroupProbeStatus::RestrictedVisibility)
            }

            fn probe_reaped_group_absent(&mut self) -> io::Result<bool> {
                Ok(!self.descendant_alive.load(Ordering::Acquire))
            }

            fn adopt_orphan_on_drop(&self) -> bool {
                false
            }
        }

        struct RestrictedProcControl {
            reaps: Arc<AtomicUsize>,
            kills: Arc<AtomicUsize>,
            descendant_alive: Arc<AtomicBool>,
        }

        impl ProcessControlPort for RestrictedProcControl {
            type Child = RestrictedProcChild;

            fn spawn_child(
                &mut self,
                _spec: &CommandSpec,
                _env_policy: &ChildEnvPolicy,
            ) -> io::Result<Self::Child> {
                Ok(RestrictedProcChild {
                    reaps: Arc::clone(&self.reaps),
                    kills: Arc::clone(&self.kills),
                    descendant_alive: Arc::clone(&self.descendant_alive),
                    reaped: false,
                })
            }

            fn start_stdin(
                &mut self,
                _child: &mut Self::Child,
                _stdin: &CommandStdin,
            ) -> io::Result<Option<ChildStdinStream>> {
                Ok(None)
            }

            fn start_stdout(
                &mut self,
                _child: &mut Self::Child,
            ) -> io::Result<Option<ChildOutputStream>> {
                Ok(None)
            }

            fn start_stderr(
                &mut self,
                _child: &mut Self::Child,
            ) -> io::Result<Option<ChildOutputStream>> {
                Ok(None)
            }
        }

        #[test]
        fn reaps_exited_leader_under_restricted_proc_and_confirms_once_descendants_exit() {
            let reaps = Arc::new(AtomicUsize::new(0));
            let kills = Arc::new(AtomicUsize::new(0));
            let descendant_alive = Arc::new(AtomicBool::new(true));
            let mut runner = StdProcessRunner::with_clock_and_control(
                Arc::new(ManualClock::new()),
                RestrictedProcControl {
                    reaps: Arc::clone(&reaps),
                    kills: Arc::clone(&kills),
                    descendant_alive: Arc::clone(&descendant_alive),
                },
            );
            let checked = sample_spec("cli", &[], "").map(|spec| {
                let launched = runner.spawn(&spec);
                assert!(launched.is_ok());
                if let Ok(mut handle) = launched {
                    assert!(handle.kill().is_err());
                    assert_eq!(kills.load(Ordering::Acquire), 1);
                    // Pre-exhaustion poll keeps leader unreaped for future kill retries.
                    assert_eq!(handle.poll_stop_status(), ProcessStopStatus::Inconclusive);
                    assert_eq!(reaps.load(Ordering::Acquire), 0);

                    // Post-exhaustion poll reaps the exited leader without extra kills,
                    // still reporting StillRunning while a descendant lives.
                    assert_eq!(
                        handle.poll_stop_status_after_kill_exhaustion(),
                        ProcessStopStatus::StillRunning
                    );
                    assert_eq!(reaps.load(Ordering::Acquire), 1);
                    assert_eq!(kills.load(Ordering::Acquire), 1);

                    // Once descendants exit (ESRCH), post-exhaustion poll confirms stop.
                    descendant_alive.store(false, Ordering::Release);
                    let confirmed = handle.poll_stop_status_after_kill_exhaustion();
                    assert!(confirmed.is_confirmed());
                    assert_eq!(kills.load(Ordering::Acquire), 1);
                }
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod adopt_orphan_on_drop {
        use super::*;

        #[test]
        fn forwards_child_orphan_adoption_preference() {
            let mut spawner = StdProcessRunner::new();
            let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                let launched = spawner.spawn(&spec);
                assert!(launched.is_ok());
                if let Ok(mut handle) = launched {
                    assert!(handle.adopt_orphan_on_drop());
                    drop(poll_until_done(&mut handle, Duration::from_secs(5)));
                }
            });
            assert_eq!(checked, Some(()));
        }
    }
}
