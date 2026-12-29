use crate::runner::{
    BOUNDED_REAP_ATTEMPTS, MAX_POST_EXIT_GROUP_REAP_RETRIES, ManagedLifecycle,
    PostExitGroupReapState,
};

use super::*;

mod max_timeout {
    use super::*;

    #[test]
    fn returns_configured_spawner_timeout() {
        let spawner = StdProcessRunner::new().with_timeout(CliTimeoutSecs::const_new::<14>());
        assert_eq!(ProcessSpawner::max_timeout(&spawner), Some(CliTimeoutSecs::const_new::<14>()));
    }
}

mod spawn {
    use super::*;

    #[test]
    fn spawns_non_blocking_handle_that_completes() {
        let mut spawner = StdProcessRunner::new();
        let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
            let launched = spawner.spawn(&spec);
            assert!(launched.is_ok());
            if let Ok(mut handle) = launched {
                let out = poll_until_done(&mut handle, Duration::from_secs(5));
                assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("ok"));
            }
        });
        assert_eq!(checked, Some(()));
    }
}

mod spawn_with_timeout {
    use super::*;

    #[test]
    fn spawns_handle_under_explicit_timeout() {
        let mut spawner = StdProcessRunner::new();
        let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
            let launched = spawner.spawn_with_timeout(&spec, CliTimeoutSecs::const_new::<5>());
            assert!(launched.is_ok());
            if let Ok(mut handle) = launched {
                let out = poll_until_done(&mut handle, Duration::from_secs(5));
                assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("ok"));
            }
        });
        assert_eq!(checked, Some(()));
    }
}

mod spawn_with_budget {
    use super::*;

    #[test]
    fn rejects_zero_budget_and_spawns_within_budget() {
        let mut spawner = StdProcessRunner::new();
        let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
            assert!(matches!(
                spawner.spawn_with_budget(&spec, CliTimeoutSecs::const_new::<5>(), 0),
                Err(ProcessError::TimedOut { .. })
            ));
            let launched =
                spawner.spawn_with_budget(&spec, CliTimeoutSecs::const_new::<5>(), 5_000);
            assert!(launched.is_ok());
            if let Ok(mut handle) = launched {
                let out = poll_until_done(&mut handle, Duration::from_secs(5));
                assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("ok"));
            }
        });
        assert_eq!(checked, Some(()));
    }
}

mod spawn_with_stop_handle {
    use crate::ProcessFailure;

    use super::*;

    #[test]
    fn returns_process_failure_on_zero_budget_and_handle_otherwise() {
        let mut spawner = StdProcessRunner::new();
        let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
            assert!(matches!(
                spawner.spawn_with_stop_handle(
                    &spec,
                    Some(CliTimeoutSecs::const_new::<5>()),
                    Some(0),
                ),
                Err(ProcessFailure::Terminal(ProcessError::TimedOut { .. }))
            ));
            let launched = spawner.spawn_with_stop_handle(
                &spec,
                Some(CliTimeoutSecs::const_new::<5>()),
                Some(5_000),
            );
            assert!(launched.is_ok());
            if let Ok(mut handle) = launched {
                let out = poll_until_done(&mut handle, Duration::from_secs(5));
                assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("ok"));
            }
        });
        assert_eq!(checked, Some(()));
    }
}

#[test]
fn spawns_non_blocking_children_captures_streams_and_kills_running_process() {
    let mut spawner = StdProcessRunner::new();

    let setup = sample_spec("/bin/sh", &["-c", "cat"], "spawn-stdin-payload")
        .zip(sample_spec("/bin/sh", &["-c", "printf err >&2; exit 9"], ""))
        .zip(sample_spec("/bin/sh", &["-c", "exec sleep 30"], ""))
        .zip(sample_spec("symbiote-nonexistent-spawn-999999", &[], ""))
        .zip(
            ProgramName::from_str("/bin/sh")
                .ok()
                .zip(CommandArgs::try_new(vec!["-c".to_owned(), "pwd".to_owned()]).ok())
                .zip(WorkingDir::try_new(std::env::temp_dir().to_string_lossy().into_owned()).ok()),
        );

    let checked = setup.map(
        |((((echo_spec, fail_spec), sleep_spec), missing_spec), ((sh, pwd_args), dir))| {
            let echo_handle = spawner.spawn(&echo_spec);
            assert!(echo_handle.is_ok());
            if let Ok(mut handle) = echo_handle {
                assert!(format!("{handle:?}").contains("active: true"));
                let out = poll_until_done(&mut handle, Duration::from_secs(5));
                assert_eq!(
                    out,
                    Ok(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        "spawn-stdin-payload".to_owned(),
                        String::new()
                    )
                    .with_stdin_delivery(StdinDeliveryState::Delivered))
                );
                assert!(format!("{handle:?}").contains("active: false"));
                assert!(handle.try_wait().is_err());
                assert_eq!(handle.kill(), Ok(()));
            }

            let fail_handle = spawner.spawn(&fail_spec);
            assert!(fail_handle.is_ok());
            if let Ok(mut handle) = fail_handle {
                let out = poll_until_done(&mut handle, Duration::from_secs(5));
                assert_eq!(
                    out,
                    Ok(ProcessOutput::new(
                        ProcessExit::Exited(ExitCode::const_new::<9>()),
                        String::new(),
                        "err".to_owned()
                    ))
                );
            }

            let dir_spec = CommandSpec {
                program: sh,
                args: pwd_args,
                stdin: CommandStdin::empty(),
                working_dir: Some(dir),
            };
            if let Ok(mut handle) = spawner.spawn(&dir_spec) {
                let out = poll_until_done(&mut handle, Duration::from_secs(5));
                assert!(out.is_ok_and(|o| o.exit.is_success() && !o.stdout.is_empty()));
            }

            // Real OS child stays non-blocking on try_wait and terminates promptly on kill.
            let started = Instant::now();
            let sleep_handle = spawner.spawn(&sleep_spec);
            assert!(sleep_handle.is_ok());
            if let Ok(mut handle) = sleep_handle {
                assert_eq!(handle.try_wait(), Ok(None));
                assert_eq!(handle.kill(), Ok(()));
                assert!(started.elapsed() < Duration::from_secs(5));
                assert!(handle.try_wait().is_err());
            }

            // Dropping an active handle reaps the child without hanging.
            if let Ok(handle) = spawner.spawn(&sleep_spec) {
                drop(handle);
            }

            assert!(matches!(
                spawner.spawn(&missing_spec),
                Err(ProcessError::SpawnFailed { ref program, .. })
                    if program == "symbiote-nonexistent-spawn-999999"
            ));
        },
    );
    assert_eq!(checked, Some(()));
}

mod spawn_with_env_policy {
    use super::*;

    #[test]
    fn spawns_under_scoped_env_policy_without_mutating_default_policy() {
        let mut spawner = StdProcessRunner::new();
        let policy = ChildEnvPolicy::network_proxy_and_ca();
        let checked = sample_spec("/bin/sh", &["-c", "printenv PATH"], "").map(|spec| {
            let out = spawner
                .spawn_with_env_policy(&spec, &policy, Some(CliTimeoutSecs::const_new::<5>()), None)
                .ok()
                .and_then(|mut handle| poll_until_done(&mut handle, Duration::from_secs(5)).ok());
            assert!(
                out.as_ref()
                    .is_some_and(|o| { o.exit.is_success() && !o.stdout.trim().is_empty() })
            );
            assert_eq!(spawner.env_policy(), &ChildEnvPolicy::minimal());
        });
        assert_eq!(checked, Some(()));
    }
}

#[test]
fn try_wait_stays_non_blocking_while_grandchild_holds_stdout_open() {
    let mut spawner = StdProcessRunner::new();
    let spec = sample_spec("/bin/sh", &["-c", "(sleep 0.35; printf done) & exit 0"], "");
    let checked = spec.map(|grandchild_spec| {
        let child_handle = spawner.spawn(&grandchild_spec);
        assert!(child_handle.is_ok());
        if let Ok(mut handle) = child_handle {
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut max_poll = Duration::ZERO;
            let mut observed_pending = 0usize;
            let mut final_output = None;
            while Instant::now() < deadline {
                let poll_started = Instant::now();
                let polled = handle.try_wait();
                let elapsed = poll_started.elapsed();
                if elapsed > max_poll {
                    max_poll = elapsed;
                }
                match polled {
                    Ok(None) => {
                        observed_pending += 1;
                        thread::sleep(Duration::from_millis(10));
                    }
                    Ok(Some(output)) => {
                        final_output = Some(output);
                        break;
                    }
                    Err(err) => {
                        assert_eq!(
                            Err::<ProcessOutput, _>(err),
                            Ok(ProcessOutput::new(
                                ProcessExit::SUCCESS,
                                String::new(),
                                String::new()
                            ))
                        );
                        break;
                    }
                }
            }
            assert!(observed_pending >= 5, "expected multiple non-blocking polls");
            assert!(
                max_poll < Duration::from_millis(300),
                "single try_wait blocked for {max_poll:?} while grandchild held stdout"
            );
            assert_eq!(
                final_output,
                Some(ProcessOutput::new(ProcessExit::SUCCESS, "done".to_owned(), String::new()))
            );
        }

        // Calling kill() while try_wait() is draining streams after leader exit
        // succeeds cleanly because the unreaped zombie leader still pins its PGID.
        let long_spec = sample_spec("/bin/sh", &["-c", "(sleep 30; printf done) & exit 0"], "");
        assert!(long_spec.is_some());
        if let Some(long_spec) = long_spec {
            let cancel_handle = spawner.spawn(&long_spec);
            assert!(cancel_handle.is_ok());
            if let Ok(mut handle) = cancel_handle {
                thread::sleep(Duration::from_millis(50));
                assert_eq!(handle.try_wait(), Ok(None));
                let kill_started = Instant::now();
                let mut killed = handle.kill();
                assert!(kill_started.elapsed() < Duration::from_secs(10));
                // If the leader had ended by itself, the end of its output is waited for. It
                // comes soon after the grandchild is dead.
                while killed.is_err() && kill_started.elapsed() < Duration::from_secs(10) {
                    thread::sleep(Duration::from_millis(1));
                    killed = handle.kill();
                }
                assert_eq!(killed, Ok(()));
                assert!(handle.poll_stop_status().is_confirmed());
                assert!(handle.try_wait().is_err());
            }
        }
    });
    assert_eq!(checked, Some(()));
}

#[cfg(unix)]
#[test]
fn kill_terminates_isolated_process_group_descendants() {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    let unique = format!(
        "symbiote-pgid-test-{}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
        SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos())
    );
    let dir = std::env::temp_dir().join(unique);
    assert!(fs::create_dir(&dir).is_ok());

    let ready_file = dir.join("ready");
    let sentinel_file = dir.join("sentinel");
    let script = format!(
        "(printf ready > '{}'; sleep 0.35; printf leaked > '{}') & wait",
        ready_file.display(),
        sentinel_file.display()
    );

    let mut runner = StdProcessRunner::new();
    let checked = sample_spec("/bin/sh", &["-c", &script], "").map(|spec| {
        let child_handle = runner.spawn(&spec);
        assert!(child_handle.is_ok());
        if let Ok(mut handle) = child_handle {
            let ready_deadline = Instant::now() + Duration::from_secs(5);
            while !ready_file.exists() {
                assert!(
                    Instant::now() < ready_deadline,
                    "timed out waiting for descendant to start"
                );
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(handle.kill(), Ok(()));
            thread::sleep(Duration::from_millis(500));
            assert!(
                !sentinel_file.exists(),
                "descendant survived process-group kill and wrote sentinel file"
            );
        }
    });
    assert_eq!(checked, Some(()));

    // Killing a zombie leader BEFORE try_wait() reaps it still kills living
    // descendants in the pinned process group cleanly.
    let zombie_ready = dir.join("zombie-ready");
    let zombie_sentinel = dir.join("zombie-sentinel");
    let zombie_script = format!(
        "(printf ready > '{}'; sleep 0.35; printf leaked > '{}') & exit 0",
        zombie_ready.display(),
        zombie_sentinel.display()
    );
    if let Some(zombie_spec) = sample_spec("/bin/sh", &["-c", &zombie_script], "")
        && let Ok(mut zombie_handle) = runner.spawn(&zombie_spec)
    {
        let ready_deadline = Instant::now() + Duration::from_secs(5);
        while !zombie_ready.exists() {
            assert!(
                Instant::now() < ready_deadline,
                "timed out waiting for zombie-leader descendant to start"
            );
            thread::sleep(Duration::from_millis(5));
        }
        // Give the direct shell leader time to become an unreaped zombie.
        thread::sleep(Duration::from_millis(50));
        assert_eq!(zombie_handle.kill(), Ok(()));
        thread::sleep(Duration::from_millis(450));
        assert!(
            !zombie_sentinel.exists(),
            "descendant survived process-group kill on unreaped zombie leader"
        );
    }

    // Also verify kill_process_group classifies a nonexistent group ID as ESRCH.
    assert_eq!(
        super::super::super::kill_process_group(PosixPid::const_new::<999_999_999>()).ok(),
        Some(super::super::super::GroupKillOutcome::NoSuchProcessGroup)
    );

    // Killing a child that already exited before try_wait succeeds cleanly once
    // the unreaped zombie leader is reaped with zero living descendants.
    if let Some(done_spec) = sample_spec("/bin/sh", &["-c", "exit 0"], "")
        && let Ok(mut done_handle) = runner.spawn(&done_spec)
    {
        // Its exit can take longer than one kill waits for, but the kill is never refused.
        let started = Instant::now();
        let mut killed = done_handle.kill();
        while let Err(error) = &killed
            && !error.to_string().contains("not permitted")
            && started.elapsed() < Duration::from_secs(10)
        {
            killed = done_handle.kill();
        }
        assert_eq!(killed, Ok(()));
    }

    drop(fs::remove_file(&zombie_ready));
    drop(fs::remove_file(&zombie_sentinel));
    drop(fs::remove_file(&ready_file));
    drop(fs::remove_file(&sentinel_file));
    drop(fs::remove_dir(&dir));
}

/// The system keeps the child in its exit for about 600 ms, because nobody reads what it
/// wrote to a terminal that only it has open.
///
/// Returns what the kill of the product and its check for a stop said, or `None` if the
/// child was not in its exit for all of that time.
#[cfg(target_os = "macos")]
fn kill_in_the_exit() -> Option<(Result<(), std::io::ErrorKind>, GroupProbeStatus)> {
    use std::os::unix::process::CommandExt as _;

    let terminal = nix::pty::openpty(None, None).expect("terminal");
    let child = std::process::Command::new("/bin/sh")
        .args(["-c", "printf unread"])
        .stdin(std::process::Stdio::null())
        .stdout(terminal.slave)
        .process_group(0)
        .spawn()
        .expect("child");
    let pid = PosixPid::try_from_u32(child.id()).expect("pid");
    let state = || {
        let id = pid.as_u32().to_string();
        let told = std::process::Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", &id])
            .output()
            .expect("ps");
        String::from_utf8(told.stdout).expect("text")
    };
    let started = Instant::now();
    let mut seen = state();
    while !seen.contains(['E', 'Z']) && started.elapsed() < Duration::from_secs(60) {
        thread::sleep(Duration::from_millis(1));
        seen = state();
    }
    let mut managed = super::super::super::OsManagedChild { child };
    let killed = super::super::super::execute_group_kill(&mut managed);
    let stopped = managed.probe_group_stopped().expect("ps");
    let was_exiting = seen.contains('E') && state().contains('E');
    drop(terminal.master);
    assert!(managed.child.wait().is_ok());
    was_exiting.then_some((killed.map_err(|error| error.kind()), stopped))
}

#[cfg(target_os = "macos")]
#[test]
fn a_kill_of_a_child_in_its_exit_is_not_refused_and_no_stop() {
    // On a busy machine the exit can be over before the last look.
    let said = (0..50).find_map(|_| kill_in_the_exit());
    assert_eq!(said, Some((Ok(()), GroupProbeStatus::LiveMembersRemain)));
}

#[test]
fn rejects_child_output_exceeding_max_process_output_bytes() {
    let mut spawner = StdProcessRunner::new();
    // 65 * 64 KiB = 4_259_840 bytes > MAX_PROCESS_OUTPUT_BYTES (4_194_304).
    let spec = sample_spec("/bin/sh", &["-c", "dd if=/dev/zero bs=65536 count=65 2>/dev/null"], "");
    let checked = spec.map(|overflow_spec| {
        let child_handle = spawner.spawn(&overflow_spec);
        assert!(child_handle.is_ok());
        if let Ok(mut handle) = child_handle {
            let outcome = poll_until_done(&mut handle, Duration::from_secs(5));
            assert!(matches!(
                outcome,
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("byte limit")
            ));
        }
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn rejects_running_child_stdout_and_stderr_overflow_while_ignoring_sigpipe() {
    let mut spawner = StdProcessRunner::new();
    let stdout_spec = sample_spec(
        "/bin/sh",
        &["-c", "trap '' PIPE; dd if=/dev/zero bs=65536 count=65 2>/dev/null; exec sleep 30"],
        "",
    );
    let stderr_spec = sample_spec(
        "/bin/sh",
        &[
            "-c",
            "trap '' PIPE; exec 3>&2; dd if=/dev/zero bs=65536 count=65 2>/dev/null >&3; exec 3>&-; exec sleep 30",
        ],
        "",
    );
    let checked = stdout_spec.zip(stderr_spec).map(|(out_spec, err_spec)| {
        for overflow_spec in [out_spec, err_spec] {
            let started = Instant::now();
            let child_handle = spawner.spawn(&overflow_spec);
            assert!(child_handle.is_ok());
            if let Ok(mut handle) = child_handle {
                let outcome = poll_until_done(&mut handle, Duration::from_secs(5));
                assert!(started.elapsed() < Duration::from_secs(5));
                assert!(matches!(
                    outcome,
                    Err(ProcessError::IoFailed(ref detail)) if detail.contains("byte limit")
                ));
                assert!(handle.try_wait().is_err());
            }
        }
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn preserves_early_stdout_eof_buffered_before_child_exits() {
    let mut spawner = StdProcessRunner::new();
    let spec = sample_spec("/bin/sh", &["-c", "printf 'early-eof'; exec 1>&-; sleep 0.15"], "");
    let checked = spec.map(|eof_spec| {
        let child_handle = spawner.spawn(&eof_spec);
        assert!(child_handle.is_ok());
        if let Ok(mut handle) = child_handle {
            let mut saw_pending = false;
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut final_output = None;
            while Instant::now() < deadline {
                match handle.try_wait() {
                    Ok(None) => {
                        saw_pending = true;
                        thread::sleep(Duration::from_millis(10));
                    }
                    Ok(Some(output)) => {
                        final_output = Some(output);
                        break;
                    }
                    Err(err) => {
                        assert_eq!(
                            Err::<ProcessOutput, _>(err),
                            Ok(ProcessOutput::new(
                                ProcessExit::SUCCESS,
                                String::new(),
                                String::new()
                            ))
                        );
                        break;
                    }
                }
            }
            assert!(saw_pending);
            assert_eq!(
                final_output,
                Some(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    "early-eof".to_owned(),
                    String::new()
                ))
            );
        }
    });
    assert_eq!(checked, Some(()));
}

struct FakeManagedChild {
    leader_polls:
        std::collections::VecDeque<std::io::Result<super::super::super::LeaderPollStatus>>,
    try_wait_outcomes: std::collections::VecDeque<std::io::Result<Option<ProcessExit>>>,
    kill_outcomes: std::collections::VecDeque<std::io::Result<()>>,
    group_checks:
        std::collections::VecDeque<std::io::Result<super::super::super::GroupProbeStatus>>,
    reaped_group_absent_checks: std::collections::VecDeque<std::io::Result<bool>>,
    reap_calls: Arc<std::sync::atomic::AtomicUsize>,
    kill_calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl FakeManagedChild {
    fn new(
        leader_polls: Vec<std::io::Result<super::super::super::LeaderPollStatus>>,
        try_wait_outcomes: Vec<std::io::Result<Option<ProcessExit>>>,
        kill_outcomes: Vec<std::io::Result<()>>,
        reap_calls: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        Self {
            leader_polls: std::collections::VecDeque::from(leader_polls),
            try_wait_outcomes: std::collections::VecDeque::from(try_wait_outcomes),
            kill_outcomes: std::collections::VecDeque::from(kill_outcomes),
            group_checks: std::collections::VecDeque::new(),
            reaped_group_absent_checks: std::collections::VecDeque::new(),
            reap_calls,
            kill_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    fn with_group_checks(
        mut self,
        checks: Vec<std::io::Result<super::super::super::GroupProbeStatus>>,
    ) -> Self {
        self.group_checks = std::collections::VecDeque::from(checks);
        self
    }

    fn with_reaped_group_absent_checks(mut self, checks: Vec<std::io::Result<bool>>) -> Self {
        self.reaped_group_absent_checks = std::collections::VecDeque::from(checks);
        self
    }

    fn with_kill_counter(mut self, kill_calls: Arc<std::sync::atomic::AtomicUsize>) -> Self {
        self.kill_calls = kill_calls;
        self
    }
}

impl super::super::super::ManagedChildPort for FakeManagedChild {
    fn poll_leader_state(&mut self) -> std::io::Result<super::super::super::LeaderPollStatus> {
        self.leader_polls.pop_front().unwrap_or(Ok(super::super::super::LeaderPollStatus::Running))
    }

    fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
        let out = self.try_wait_outcomes.pop_front().unwrap_or(Ok(None));
        if matches!(out, Ok(Some(_))) {
            let _ = self.reap_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        out
    }

    fn kill_process_group(&mut self) -> std::io::Result<super::super::super::GroupKillOutcome> {
        Ok(super::super::super::GroupKillOutcome::Signaled)
    }

    fn kill_direct_child(&mut self) -> std::io::Result<()> {
        let _ = self.kill_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.kill_outcomes.pop_front().unwrap_or(Ok(()))
    }

    fn probe_group_stopped(&mut self) -> std::io::Result<super::super::super::GroupProbeStatus> {
        self.group_checks
            .pop_front()
            .unwrap_or(Ok(super::super::super::GroupProbeStatus::NoLiveMembers))
    }

    fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
        self.reaped_group_absent_checks.pop_front().unwrap_or(Ok(true))
    }
}

#[test]
fn failed_kill_preserves_running_state_streams_and_skips_wait_until_retry() {
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::super::{
        ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
        POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
    };

    let reap_calls = Arc::new(AtomicUsize::new(0));
    let child = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::Running)],
        vec![Ok(Some(ProcessExit::Signaled))],
        vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
        Arc::clone(&reap_calls),
    );
    let mut managed = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(child)),
        streams: StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::ready_ok(b"preserved-stdout".to_vec())),
            stderr: Some(OutputStreamSlot::ready_ok(b"preserved-stderr".to_vec())),
        },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };

    assert!(matches!(
        managed.kill(),
        Err(ProcessError::IoFailed(ref detail)) if detail.contains("EPERM")
    ));
    assert!(managed.is_active());
    assert!(managed.streams.stdout.is_some());
    assert!(managed.streams.stderr.is_some());
    assert_eq!(reap_calls.load(Ordering::Acquire), 0);
    assert_eq!(managed.try_wait(), Ok(None));

    assert_eq!(managed.kill(), Ok(()));
    assert_eq!(reap_calls.load(Ordering::Acquire), 1);
    assert!(!managed.is_active());
    assert!(managed.streams.stdout.is_none());
    assert!(managed.streams.stderr.is_none());
    assert!(managed.try_wait().is_err());
}

#[test]
fn failed_kill_allows_recovering_natural_exit_and_streams() {
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::super::{
        ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
        POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
    };

    let reap_calls = Arc::new(AtomicUsize::new(0));
    let child = FakeManagedChild::new(
        vec![
            Ok(LeaderPollStatus::Running),
            Ok(LeaderPollStatus::Running),
            Ok(LeaderPollStatus::ExitedUnreaped),
        ],
        vec![Ok(Some(ProcessExit::SUCCESS))],
        vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
        Arc::clone(&reap_calls),
    );
    let mut managed = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(child)),
        streams: StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::ready_ok(b"real-stdout".to_vec())),
            stderr: Some(OutputStreamSlot::ready_ok(b"real-stderr".to_vec())),
        },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };

    assert!(matches!(
        managed.kill(),
        Err(ProcessError::IoFailed(ref detail)) if detail.contains("EPERM")
    ));
    assert_eq!(reap_calls.load(Ordering::Acquire), 0);
    assert_eq!(managed.try_wait(), Ok(None));
    assert_eq!(
        managed.try_wait(),
        Ok(Some(ProcessOutput::new(
            ProcessExit::SUCCESS,
            "real-stdout".to_owned(),
            "real-stderr".to_owned()
        )))
    );
    assert!(!managed.is_active());
}

#[path = "std_process_runner_output_at_a_kill.rs"]
mod output_at_a_kill;

#[test]
fn kill_fails_closed_on_invalid_input_and_bounded_reap_without_blocking() {
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::super::{
        ActiveChild, ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots, kill_and_reap,
    };

    // InvalidInput from send_kill MUST NOT bypass error handling or enter blocking wait.
    let reap_calls = Arc::new(AtomicUsize::new(0));
    let child = FakeManagedChild::new(
        vec![],
        vec![],
        vec![Err(io::Error::new(io::ErrorKind::InvalidInput, "missing process group"))],
        Arc::clone(&reap_calls),
    );
    let mut managed = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(child)),
        streams: StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };

    assert!(matches!(
        managed.kill(),
        Err(ProcessError::IoFailed(ref detail)) if detail.contains("missing process group")
    ));
    assert_eq!(reap_calls.load(Ordering::Acquire), 0);
    assert!(managed.is_active());

    // Bounded reap returns an error without blocking indefinitely if the child
    // never exits after send_kill succeeds.
    let stuck_clock = Arc::new(ManualClock::new());
    let stuck_reaps = Arc::new(AtomicUsize::new(0));
    let stuck_child = FakeManagedChild::new(vec![], vec![], vec![Ok(())], Arc::clone(&stuck_reaps));
    let mut stuck_managed = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(stuck_child)),
        streams: StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: Arc::clone(&stuck_clock),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert!(matches!(
        stuck_managed.kill(),
        Err(ProcessError::IoFailed(ref detail)) if detail.contains("bounded reap window")
    ));
    assert!(stuck_managed.is_active());
    assert_eq!(stuck_reaps.load(Ordering::Acquire), 0);

    let unkillable_reaps = Arc::new(AtomicUsize::new(0));
    let mut unkillable = FakeManagedChild::new(
        vec![],
        vec![],
        vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM"))],
        Arc::clone(&unkillable_reaps),
    );
    assert!(kill_and_reap(&mut unkillable, &ManualClock::new()).is_err());
    assert_eq!(unkillable_reaps.load(Ordering::Acquire), 0);

    // Succeeding kill_and_reap on FakeManagedChild covers its Ok return path.
    let ok_reaps = Arc::new(AtomicUsize::new(0));
    let mut reapable = FakeManagedChild::new(
        vec![],
        vec![Ok(Some(ProcessExit::SUCCESS))],
        vec![Ok(())],
        Arc::clone(&ok_reaps),
    );
    assert!(kill_and_reap(&mut reapable, &ManualClock::new()).is_ok());
    assert_eq!(ok_reaps.load(Ordering::Acquire), 1);

    // Failing poll_leader_state on FakeManagedChild covers probe_leader_exit error propagation.
    let probe_err_child = FakeManagedChild::new(
        vec![Err(io::Error::other("leader-probe-failed"))],
        vec![],
        vec![],
        Arc::new(AtomicUsize::new(0)),
    );
    let mut probe_err_managed = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
            probe_err_child,
        )),
        streams: StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert!(matches!(
        probe_err_managed.try_wait(),
        Err(ProcessError::IoFailed(ref detail)) if detail.contains("leader-probe-failed")
    ));
}

/// Known flaw: `T-BUG-ONE-SLOW-PS-ENDS-TASK`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "one late answer of ps ended the wait for a worker that still runs")]
fn a_late_answer_about_the_leader_does_not_end_the_wait() {
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::super::{ActiveChild, ManagedProcess, StreamSlots};
    use crate::runner::POST_EXIT_STREAM_DRAIN_GRACE_MS;

    let kills = Arc::new(AtomicUsize::new(0));
    let late = io::Error::new(io::ErrorKind::TimedOut, "`/bin/ps` gave no answer");
    let child =
        FakeManagedChild::new(vec![Err(late)], vec![], vec![], Arc::new(AtomicUsize::new(0)))
            .with_kill_counter(Arc::clone(&kills));
    let mut worker = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(child)),
        streams: StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(3_600_000),
        timeout: CliTimeoutSecs::MAX,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    let after_no_answer = worker.try_wait();
    assert!(matches!(worker.try_wait(), Ok(None)), "the next answer says that it runs");
    assert_eq!(kills.load(Ordering::Acquire), 0);
    assert!(
        matches!(after_no_answer, Ok(None)),
        "one late answer of ps ended the wait for a worker that still runs: {after_no_answer:?}"
    );
}

#[test]
fn macos_eperm_group_parser_requires_zombie_leader_and_zero_living_members() {
    use super::super::super::{
        GroupProbeStatus, ProcStatPgid, ProcStatusZombieProbe, parse_proc_stat_pgid,
        parse_proc_status_is_waitable_zombie, parse_ps_group_has_only_zombies,
        parse_ps_group_stop_state, parse_ps_leader_is_zombie, parse_ps_linux_is_waitable_zombie,
    };

    assert_eq!(parse_ps_group_has_only_zombies("42 42 Z\n", 42), Some(true));
    assert_eq!(parse_ps_group_has_only_zombies("42 42 Z+\n43 42 Z\n", 42), Some(true));
    // Living descendant alongside zombie leader MUST NOT confirm empty group.
    assert_eq!(parse_ps_group_has_only_zombies("42 42 Z\n43 42 S\n", 42), Some(false));
    // A member that is exiting can't be signaled any more, so it doesn't count as living.
    assert_eq!(parse_ps_group_has_only_zombies("42 42 ?E\n", 42), Some(true));
    assert_eq!(parse_ps_group_has_only_zombies("42 42 Z\n43 42 ?Es\n", 42), Some(true));
    assert_eq!(parse_ps_group_has_only_zombies("42 42 ?E\n43 42 S\n", 42), Some(false));
    assert_eq!(parse_ps_group_has_only_zombies("43 42 ?E\n", 42), Some(false));
    // But it has not stopped yet.
    assert_eq!(
        parse_ps_group_stop_state("42 42 ?E\n", 42),
        Some(GroupProbeStatus::LiveMembersRemain)
    );
    // Living leader alone MUST NOT confirm empty group.
    assert_eq!(parse_ps_group_has_only_zombies("42 42 S\n", 42), Some(false));
    // Empty output or missing leader row fails closed.
    assert_eq!(parse_ps_group_has_only_zombies("", 42), Some(false));
    assert_eq!(parse_ps_group_has_only_zombies("43 42 Z\n", 42), Some(false));
    // Mismatched PGID or malformed rows return None (fail closed).
    assert_eq!(parse_ps_group_has_only_zombies("42 99 Z\n", 42), None);
    assert_eq!(parse_ps_group_has_only_zombies("bad row\n", 42), None);

    assert_eq!(parse_ps_leader_is_zombie("Z+\n"), Some(true));
    assert_eq!(parse_ps_leader_is_zombie("S\n"), Some(false));
    assert_eq!(parse_ps_leader_is_zombie(""), None);

    // Linux /proc/<pid>/status: zombie leader with live subthreads (Threads: 2)
    // MUST NOT report waitable exit (pthread_exit false positive prevention).
    assert_eq!(
        parse_proc_status_is_waitable_zombie("Name:\tworker\nState:\tZ (zombie)\nThreads:\t2\n"),
        ProcStatusZombieProbe::Alive
    );
    assert_eq!(
        parse_proc_status_is_waitable_zombie("Name:\tworker\nState:\tZ (zombie)\nThreads:\t1\n"),
        ProcStatusZombieProbe::WaitableZombie
    );
    assert_eq!(
        parse_proc_status_is_waitable_zombie("Name:\tworker\nState:\tX (dead)\nThreads:\t1\n"),
        ProcStatusZombieProbe::WaitableZombie
    );
    assert_eq!(
        parse_proc_status_is_waitable_zombie("Name:\tworker\nState:\tS (sleeping)\nThreads:\t1\n"),
        ProcStatusZombieProbe::Alive
    );
    assert_eq!(
        parse_proc_status_is_waitable_zombie("State:\tZ (zombie)\nThreads:\t0\n"),
        ProcStatusZombieProbe::Gone
    );
    assert_eq!(
        parse_proc_status_is_waitable_zombie("State:\tX (dead)\nThreads:\t0\n"),
        ProcStatusZombieProbe::Gone
    );
    assert_eq!(
        parse_proc_status_is_waitable_zombie("State:\tS (sleeping)\nThreads:\t0\n"),
        ProcStatusZombieProbe::Gone
    );
    assert_eq!(
        parse_proc_status_is_waitable_zombie("State:\tZ (zombie)\n"),
        ProcStatusZombieProbe::Malformed
    );
    assert_eq!(
        parse_proc_status_is_waitable_zombie("Threads:\t0\n"),
        ProcStatusZombieProbe::Malformed
    );
    assert_eq!(
        parse_proc_status_is_waitable_zombie("Threads:\t1\n"),
        ProcStatusZombieProbe::Malformed
    );
    assert_eq!(parse_proc_status_is_waitable_zombie("malformed"), ProcStatusZombieProbe::Malformed);

    // Linux ps fallback also requires nlwp == 1 alongside Z state.
    assert_eq!(parse_ps_linux_is_waitable_zombie("Z 2\n"), Some(false));
    assert_eq!(parse_ps_linux_is_waitable_zombie("Z+ 1\n"), Some(true));
    assert_eq!(parse_ps_linux_is_waitable_zombie("S 1\n"), Some(false));
    assert_eq!(parse_ps_linux_is_waitable_zombie("Z 0\n"), None);
    assert_eq!(parse_ps_linux_is_waitable_zombie("Z\n"), None);
    assert_eq!(parse_ps_linux_is_waitable_zombie(""), None);

    // Post-kill group member parsers reject live descendants and malformed rows.
    assert_eq!(parse_ps_group_stop_state("42 42 Z\n", 42), Some(GroupProbeStatus::NoLiveMembers));
    assert_eq!(
        parse_ps_group_stop_state("42 42 Z\n43 42 Z\n", 42),
        Some(GroupProbeStatus::NoLiveMembers)
    );
    assert_eq!(
        parse_ps_group_stop_state("42 42 Z\n43 42 S\n", 42),
        Some(GroupProbeStatus::LiveMembersRemain)
    );
    assert_eq!(parse_ps_group_stop_state("", 42), None);
    assert_eq!(parse_ps_group_stop_state("42 99 Z\n", 42), None);
    assert_eq!(parse_proc_stat_pgid(b"42 (my (cmd)) Z 1 42 42"), ProcStatPgid::Group(42));
    assert_eq!(parse_proc_stat_pgid(b"99 (12345678901234\xc3) S 1 77 99"), ProcStatPgid::Group(77));
    assert_eq!(parse_proc_stat_pgid(b"2 (kthreadd) S 0 0 0"), ProcStatPgid::Group(0));
    assert_eq!(parse_proc_stat_pgid(b"103 (other) X 0 -1 -1 0 -1 4228108\n"), ProcStatPgid::Gone);
    assert_eq!(parse_proc_stat_pgid(b"99 (ok) S 1 -2"), ProcStatPgid::Malformed);
    assert_eq!(parse_proc_stat_pgid(b"99 (bad\xff) \xff 1 77"), ProcStatPgid::Malformed);
    assert_eq!(parse_proc_stat_pgid(b"99 (ok)"), ProcStatPgid::Malformed);
    assert_eq!(parse_proc_stat_pgid(b"99 (ok) S"), ProcStatPgid::Malformed);
    assert_eq!(parse_proc_stat_pgid(b"99 (ok) S 1"), ProcStatPgid::Malformed);
    assert_eq!(parse_proc_stat_pgid(b"99 (ok) S 1 nope"), ProcStatPgid::Malformed);
    assert_eq!(parse_proc_stat_pgid(b"malformed"), ProcStatPgid::Malformed);
}

#[test]
fn proc_mountinfo_parser_rejects_restricted_hidepid_mounts() {
    use super::super::super::proc_mountinfo_has_unrestricted_visibility;

    assert!(proc_mountinfo_has_unrestricted_visibility(
        "24 22 0:21 / /proc rw,nosuid,nodev,noexec,relatime shared:12 - proc proc rw\n"
    ));
    assert!(proc_mountinfo_has_unrestricted_visibility(
        "24 22 0:21 / /proc rw,relatime - proc proc rw,hidepid=0\n"
    ));
    assert!(proc_mountinfo_has_unrestricted_visibility(
        "24 22 0:21 / /proc rw,hidepid=off - proc proc rw\n"
    ));
    for restricted in [
        "hidepid=1",
        "hidepid=2",
        "hidepid=4",
        "hidepid=noaccess",
        "hidepid=invisible",
        "hidepid=ptraceable",
        "hidepid=",
    ] {
        let super_line = format!("24 22 0:21 / /proc rw,relatime - proc proc rw,{restricted}\n");
        assert!(!proc_mountinfo_has_unrestricted_visibility(&super_line));
        let mount_line = format!("24 22 0:21 / /proc rw,{restricted} - proc proc rw\n");
        assert!(!proc_mountinfo_has_unrestricted_visibility(&mount_line));
    }
    // Stacked overmount takes precedence by parent_id regardless of row order.
    assert!(!proc_mountinfo_has_unrestricted_visibility(
        "24 22 0:21 / /proc rw - proc proc rw\n\
         25 24 0:22 / /proc rw - proc proc rw,hidepid=2\n"
    ));
    assert!(!proc_mountinfo_has_unrestricted_visibility(
        "25 24 0:22 / /proc rw - proc proc rw,hidepid=2\n\
         24 22 0:21 / /proc rw - proc proc rw\n"
    ));
    assert!(proc_mountinfo_has_unrestricted_visibility(
        "24 22 0:21 / /proc rw - proc proc rw,hidepid=2\n\
         25 24 0:22 / /proc rw - proc proc rw,hidepid=0\n"
    ));
    assert!(proc_mountinfo_has_unrestricted_visibility(
        "25 24 0:22 / /proc rw - proc proc rw,hidepid=0\n\
         24 22 0:21 / /proc rw - proc proc rw,hidepid=2\n"
    ));
    // Non-proc overmount stacked on /proc fails closed regardless of row order.
    assert!(!proc_mountinfo_has_unrestricted_visibility(
        "25 24 0:22 / /proc rw - tmpfs tmpfs rw\n\
         24 22 0:21 / /proc rw - proc proc rw\n"
    ));
    // Ambiguous stacks, duplicate mount IDs, and cycles fail closed.
    assert!(!proc_mountinfo_has_unrestricted_visibility(
        "24 22 0:21 / /proc rw - proc proc rw\n\
         25 23 0:22 / /proc rw - proc proc rw\n"
    ));
    assert!(!proc_mountinfo_has_unrestricted_visibility(
        "24 22 0:21 / /proc rw - proc proc rw\n\
         24 22 0:22 / /proc rw - proc proc rw\n"
    ));
    assert!(!proc_mountinfo_has_unrestricted_visibility(
        "24 25 0:21 / /proc rw - proc proc rw\n\
         25 24 0:22 / /proc rw - proc proc rw\n"
    ));
    assert!(!proc_mountinfo_has_unrestricted_visibility(
        "25 24 0:22 / /proc rw - proc proc rw\n\
         24 26 0:21 / /proc rw - proc proc rw\n\
         26 24 0:23 / /proc rw - proc proc rw\n"
    ));
    assert!(!proc_mountinfo_has_unrestricted_visibility(
        "25 24 0:22 / /proc rw - proc proc rw\n\
         24 22 0:21 / /proc rw - proc proc rw\n\
         30 31 0:23 / /proc rw - proc proc rw\n\
         31 30 0:24 / /proc rw - proc proc rw\n"
    ));
    // Missing, malformed, or non-proc mounts fail closed.
    assert!(!proc_mountinfo_has_unrestricted_visibility(""));
    assert!(!proc_mountinfo_has_unrestricted_visibility("no-separator\n"));
    assert!(!proc_mountinfo_has_unrestricted_visibility(" - proc proc rw\n"));
    assert!(!proc_mountinfo_has_unrestricted_visibility("24 - proc proc rw\n"));
    assert!(!proc_mountinfo_has_unrestricted_visibility("24 22 0:21 / - proc proc rw\n"));
    assert!(!proc_mountinfo_has_unrestricted_visibility("bad 22 0:21 / /proc rw - proc proc rw\n"));
    assert!(!proc_mountinfo_has_unrestricted_visibility("24 bad 0:21 / /proc rw - proc proc rw\n"));
    assert!(!proc_mountinfo_has_unrestricted_visibility("24 22 0:21 / /proc - proc proc rw\n"));
    assert!(!proc_mountinfo_has_unrestricted_visibility("24 22 0:21 / /sys rw - sysfs sysfs rw\n"));
    assert!(!proc_mountinfo_has_unrestricted_visibility("24 22 0:21 / /proc rw - \n"));
    assert!(!proc_mountinfo_has_unrestricted_visibility(
        "24 22 0:21 / /proc rw - tmpfs tmpfs rw\n"
    ));
    assert!(!proc_mountinfo_has_unrestricted_visibility("24 22 0:21 / /proc rw - proc proc\n"));
}

#[test]
fn reap_after_group_kill_refuses_to_reap_while_live_group_members_or_inconclusive_probe_remain() {
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::super::{
        ActiveChild, BOUNDED_REAP_ATTEMPTS, GroupProbeStatus, LeaderPollStatus, ManagedProcess,
        POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
    };

    // Case 1: send_kill succeeds (mixed-permission group), but live descendant remains
    // throughout the bounded window -> fails without reaping leader or clearing lifecycle.
    let reaps_live = Arc::new(AtomicUsize::new(0));
    let live_child = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Ok(Some(ProcessExit::Signaled))],
        vec![Ok(())],
        Arc::clone(&reaps_live),
    )
    .with_group_checks(
        (0..BOUNDED_REAP_ATTEMPTS).map(|_| Ok(GroupProbeStatus::LiveMembersRemain)).collect(),
    );
    let mut live_managed = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(live_child)),
        streams: StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert!(matches!(
        live_managed.kill(),
        Err(ProcessError::IoFailed(ref detail)) if detail.contains("live process group members")
    ));
    assert!(live_managed.is_active());
    assert_eq!(reaps_live.load(Ordering::Acquire), 0);

    // Case 2: inconclusive group inspection fails conservatively without reaping.
    let reaps_inc = Arc::new(AtomicUsize::new(0));
    let inc_child = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Ok(Some(ProcessExit::Signaled))],
        vec![Ok(())],
        Arc::clone(&reaps_inc),
    )
    .with_group_checks(vec![Err(io::Error::other("inconclusive ps"))]);
    let mut inc_managed = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(inc_child)),
        streams: StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert!(matches!(
        inc_managed.kill(),
        Err(ProcessError::IoFailed(ref detail)) if detail.contains("inconclusive ps")
    ));
    assert!(inc_managed.is_active());
    assert_eq!(reaps_inc.load(Ordering::Acquire), 0);

    // Case 3: transient live descendant exits on second check -> reaps and clears.
    let reaps_ok = Arc::new(AtomicUsize::new(0));
    let ok_child = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Ok(Some(ProcessExit::Signaled))],
        vec![Ok(())],
        Arc::clone(&reaps_ok),
    )
    .with_group_checks(vec![
        Ok(GroupProbeStatus::LiveMembersRemain),
        Ok(GroupProbeStatus::NoLiveMembers),
    ]);
    let mut ok_managed = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(ok_child)),
        streams: StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert_eq!(ok_managed.kill(), Ok(()));
    assert!(!ok_managed.is_active());
    assert_eq!(reaps_ok.load(Ordering::Acquire), 1);
}

fn managed_for_test(
    child: FakeManagedChild,
) -> super::super::super::ManagedProcess<FakeManagedChild, ManualClock> {
    super::super::super::ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(
            super::super::super::ActiveChild::running(child),
        ),
        streams: super::super::super::StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: super::super::super::POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    }
}

#[test]
fn restricted_proc_visibility_reaps_exited_leader_and_awaits_group_absence() {
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::super::{
        BOUNDED_REAP_ATTEMPTS, GroupProbeStatus, LeaderPollStatus, ProcessStopStatus,
    };

    // Case 1: Descendant-free child (e.g. /bin/true under Linux hidepid=2) reaps
    // immediately and confirms ESRCH via kill(-pgid, 0).
    let reaps_true = Arc::new(AtomicUsize::new(0));
    let true_child = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Ok(Some(ProcessExit::SUCCESS))],
        vec![Ok(())],
        Arc::clone(&reaps_true),
    )
    .with_group_checks(vec![Ok(GroupProbeStatus::RestrictedVisibility)])
    .with_reaped_group_absent_checks(vec![Ok(true)]);
    let mut true_managed = managed_for_test(true_child);
    assert_eq!(
        true_managed.try_wait(),
        Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new())))
    );
    assert!(!true_managed.is_active());
    assert_eq!(reaps_true.load(Ordering::Acquire), 1);

    // Case 2: Hidden live descendant remains after leader reap -> kill() preserves
    // LeaderReapedAwaitingGroup without re-killing or double-reaping, and later
    // poll_stop_status() confirms stop once ESRCH arrives.
    let reaps_desc = Arc::new(AtomicUsize::new(0));
    let kills_desc = Arc::new(AtomicUsize::new(0));
    let mut absent_checks: Vec<io::Result<bool>> =
        (0..BOUNDED_REAP_ATTEMPTS).map(|_| Ok(false)).collect();
    absent_checks.push(Ok(false));
    absent_checks.push(Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")));
    absent_checks.push(Ok(true));
    let desc_child = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Ok(Some(ProcessExit::Signaled))],
        vec![Ok(())],
        Arc::clone(&reaps_desc),
    )
    .with_kill_counter(Arc::clone(&kills_desc))
    .with_group_checks(vec![Ok(GroupProbeStatus::RestrictedVisibility)])
    .with_reaped_group_absent_checks(absent_checks);
    let mut desc_managed = managed_for_test(desc_child);
    assert!(desc_managed.kill().is_err());
    assert!(desc_managed.is_active());
    assert_eq!(reaps_desc.load(Ordering::Acquire), 1);
    assert_eq!(kills_desc.load(Ordering::Acquire), 1);

    assert_eq!(desc_managed.poll_stop_status(), ProcessStopStatus::StillRunning);
    assert_eq!(desc_managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert!(desc_managed.poll_stop_status().is_confirmed());
    assert!(!desc_managed.is_active());
    assert_eq!(reaps_desc.load(Ordering::Acquire), 1);
    assert_eq!(kills_desc.load(Ordering::Acquire), 1);

    // Case 3: reap_after_group_kill retries pending try_wait_exit and surfaces errors.
    let retry_child = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Ok(None), Ok(Some(ProcessExit::SUCCESS))],
        vec![Ok(())],
        Arc::new(AtomicUsize::new(0)),
    )
    .with_group_checks(vec![
        Ok(GroupProbeStatus::RestrictedVisibility),
        Ok(GroupProbeStatus::RestrictedVisibility),
    ])
    .with_reaped_group_absent_checks(vec![Err(io::Error::other("eperm")), Ok(true)]);
    let mut retry_managed = managed_for_test(retry_child);
    assert!(retry_managed.kill().is_err());
    assert!(retry_managed.is_active());
    assert_eq!(retry_managed.kill(), Ok(()));

    let wait_err_child = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Err(io::Error::other("waitpid failed"))],
        vec![Ok(())],
        Arc::new(AtomicUsize::new(0)),
    )
    .with_group_checks(vec![Ok(GroupProbeStatus::RestrictedVisibility)]);
    let mut wait_err_managed = managed_for_test(wait_err_child);
    assert!(matches!(
        wait_err_managed.kill(),
        Err(ProcessError::IoFailed(ref detail)) if detail.contains("waitpid failed")
    ));
}

#[test]
fn restricted_proc_failed_kill_preserves_leader_for_confirm_managed_abort_retry() {
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::super::{
        GroupProbeStatus, LeaderPollStatus, ProcessStopStatus, confirm_managed_abort,
    };

    // First kill fails with WouldBlock while leader has exited under restricted
    // /proc visibility and a descendant remains alive. confirm_managed_abort must
    // NOT reap the leader during poll_stop_status; it must retry send_kill() on
    // the pinned PGID and only reap once group signaling succeeds.
    let reaps = Arc::new(AtomicUsize::new(0));
    let kills = Arc::new(AtomicUsize::new(0));
    let child = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::ExitedUnreaped), Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Ok(Some(ProcessExit::Signaled))],
        vec![Err(io::Error::new(io::ErrorKind::WouldBlock, "EAGAIN")), Ok(())],
        Arc::clone(&reaps),
    )
    .with_kill_counter(Arc::clone(&kills))
    .with_group_checks(vec![
        Ok(GroupProbeStatus::RestrictedVisibility),
        Ok(GroupProbeStatus::RestrictedVisibility),
    ])
    .with_reaped_group_absent_checks(vec![Ok(false), Ok(true)]);
    let mut managed = managed_for_test(child);

    assert_eq!(confirm_managed_abort(&mut managed, None), Ok(()));
    assert!(!managed.is_active());
    assert_eq!(kills.load(Ordering::Acquire), 2);
    assert_eq!(reaps.load(Ordering::Acquire), 1);

    // Direct poll_stop_status before any successful kill must also preserve the
    // leader unreaped so a later kill() still signals the pinned PGID.
    let reaps_direct = Arc::new(AtomicUsize::new(0));
    let kills_direct = Arc::new(AtomicUsize::new(0));
    let direct_child = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::ExitedUnreaped), Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Ok(Some(ProcessExit::Signaled))],
        vec![Err(io::Error::new(io::ErrorKind::WouldBlock, "EAGAIN")), Ok(())],
        Arc::clone(&reaps_direct),
    )
    .with_kill_counter(Arc::clone(&kills_direct))
    .with_group_checks(vec![
        Ok(GroupProbeStatus::RestrictedVisibility),
        Ok(GroupProbeStatus::RestrictedVisibility),
    ])
    .with_reaped_group_absent_checks(vec![Ok(true)]);
    let mut direct_managed = managed_for_test(direct_child);
    assert!(direct_managed.kill().is_err());
    assert_eq!(direct_managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert_eq!(reaps_direct.load(Ordering::Acquire), 0);
    assert_eq!(direct_managed.kill(), Ok(()));
    assert_eq!(kills_direct.load(Ordering::Acquire), 2);
    assert_eq!(reaps_direct.load(Ordering::Acquire), 1);

    // When all MAX_SYNC_CLEANUP_RETRIES + 1 kill attempts fail under restricted
    // /proc while the leader already exited and descendants are gone, the final
    // post-exhaustion probe reaps the leader and confirms termination cleanly.
    let reaps_exhausted = Arc::new(AtomicUsize::new(0));
    let kills_exhausted = Arc::new(AtomicUsize::new(0));
    let total_attempts = super::super::super::MAX_SYNC_CLEANUP_RETRIES + 1;
    let exhausted_child = FakeManagedChild::new(
        (0..total_attempts + 2).map(|_| Ok(LeaderPollStatus::ExitedUnreaped)).collect(),
        vec![Ok(Some(ProcessExit::Signaled))],
        (0..total_attempts)
            .map(|_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")))
            .collect(),
        Arc::clone(&reaps_exhausted),
    )
    .with_kill_counter(Arc::clone(&kills_exhausted))
    .with_group_checks(
        (0..total_attempts + 2).map(|_| Ok(GroupProbeStatus::RestrictedVisibility)).collect(),
    )
    .with_reaped_group_absent_checks(vec![Ok(true)]);
    let mut exhausted_managed = managed_for_test(exhausted_child);
    assert_eq!(confirm_managed_abort(&mut exhausted_managed, None), Ok(()));
    assert!(!exhausted_managed.is_active());
    assert_eq!(kills_exhausted.load(Ordering::Acquire), total_attempts);
    assert_eq!(reaps_exhausted.load(Ordering::Acquire), 1);
}

#[test]
fn restricted_proc_visibility_poll_stop_status_tracks_reaped_leader_state() {
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::super::{
        BOUNDED_REAP_ATTEMPTS, ChildReapState, ConfirmedTermination, GroupProbeStatus,
        LeaderPollStatus, ProcessStopStatus,
    };

    // Once send_kill() succeeded while the leader was still unreaped
    // (GroupKillSentUnreaped), poll_stop_status can reap the exited leader and
    // confirm ESRCH without re-signaling a potentially reused PGID.
    let reaps_poll = Arc::new(AtomicUsize::new(0));
    let kills_poll = Arc::new(AtomicUsize::new(0));
    let poll_ok_child = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Ok(Some(ProcessExit::SUCCESS))],
        vec![],
        Arc::clone(&reaps_poll),
    )
    .with_kill_counter(Arc::clone(&kills_poll))
    .with_group_checks(vec![Ok(GroupProbeStatus::RestrictedVisibility)])
    .with_reaped_group_absent_checks(vec![Ok(true)]);
    let mut poll_ok_managed = managed_for_test(poll_ok_child);
    if let ManagedLifecycle::Active(active) = &mut poll_ok_managed.lifecycle {
        active.reap_state = ChildReapState::GroupKillSentUnreaped;
    }
    assert!(poll_ok_managed.poll_stop_status().is_confirmed());
    assert_eq!(reaps_poll.load(Ordering::Acquire), 1);
    assert_eq!(kills_poll.load(Ordering::Acquire), 0);

    // Exercise Running -> RunningAfterGroupKill via kill() when leader stays
    // unreaped through the bounded reap window, then poll_stop_status transitions
    // through Ok(None), Err, and Ok(Some) -> LeaderReapedAwaitingGroup.
    let kills_pending = Arc::new(AtomicUsize::new(0));
    let group_checks: Vec<io::Result<GroupProbeStatus>> = (0..BOUNDED_REAP_ATTEMPTS + 3)
        .map(|_| Ok(GroupProbeStatus::RestrictedVisibility))
        .collect();
    let mut wait_outcomes: Vec<io::Result<Option<ProcessExit>>> =
        (0..BOUNDED_REAP_ATTEMPTS).map(|_| Ok(None)).collect();
    wait_outcomes.push(Ok(None));
    wait_outcomes.push(Err(io::Error::other("wait err")));
    wait_outcomes.push(Ok(Some(ProcessExit::SUCCESS)));
    let poll_pending_child = FakeManagedChild::new(
        vec![
            Ok(LeaderPollStatus::Running),
            Ok(LeaderPollStatus::ExitedUnreaped),
            Ok(LeaderPollStatus::ExitedUnreaped),
            Ok(LeaderPollStatus::ExitedUnreaped),
        ],
        wait_outcomes,
        vec![Ok(())],
        Arc::new(AtomicUsize::new(0)),
    )
    .with_kill_counter(Arc::clone(&kills_pending))
    .with_group_checks(group_checks)
    .with_reaped_group_absent_checks(vec![Ok(false), Err(io::Error::other("eperm")), Ok(true)]);
    let mut poll_pending_managed = managed_for_test(poll_pending_child);
    assert!(poll_pending_managed.kill().is_err());
    assert_eq!(kills_pending.load(Ordering::Acquire), 1);
    assert_eq!(poll_pending_managed.poll_stop_status(), ProcessStopStatus::StillRunning);
    assert_eq!(poll_pending_managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert_eq!(poll_pending_managed.poll_stop_status(), ProcessStopStatus::StillRunning);
    assert_eq!(poll_pending_managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
    let confirmed = poll_pending_managed.poll_stop_status().termination();
    assert_eq!(
        confirmed.map(ConfirmedTermination::basis),
        Some(TerminationProofBasis::LeaderReapedGroupAbsent)
    );

    // After reaping in poll_stop_status under RunningAfterGroupKill, a subsequent
    // kill() checks confirm_reaped_group_absent() WITHOUT calling send_kill() again.
    let kills_eperm = Arc::new(AtomicUsize::new(0));
    let poll_eperm_child = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Ok(Some(ProcessExit::SUCCESS))],
        vec![],
        Arc::new(AtomicUsize::new(0)),
    )
    .with_kill_counter(Arc::clone(&kills_eperm))
    .with_group_checks(vec![Ok(GroupProbeStatus::RestrictedVisibility)])
    .with_reaped_group_absent_checks(vec![Err(io::Error::other("eperm")), Ok(true)]);
    let mut poll_eperm_managed = managed_for_test(poll_eperm_child);
    if let ManagedLifecycle::Active(active) = &mut poll_eperm_managed.lifecycle {
        active.reap_state = ChildReapState::GroupKillSentUnreaped;
    }
    assert_eq!(poll_eperm_managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert_eq!(poll_eperm_managed.kill(), Ok(()));
    assert_eq!(kills_eperm.load(Ordering::Acquire), 0);
}

#[test]
fn abort_or_adopt_on_drop_retains_ownership_until_child_is_reaped() {
    use std::io;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    use super::super::super::{
        ActiveChild, GroupKillOutcome, GroupProbeStatus, LeaderPollStatus, ManagedChildPort,
        ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
    };

    struct SignalingChild {
        allow_reap: Arc<AtomicBool>,
        kill_calls: Arc<AtomicUsize>,
        reaped_tx: Option<mpsc::SyncSender<()>>,
    }

    impl ManagedChildPort for SignalingChild {
        fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
            Ok(LeaderPollStatus::Running)
        }

        fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
            if self.allow_reap.load(Ordering::Acquire) {
                if let Some(tx) = self.reaped_tx.take() {
                    let _ = tx.send(());
                }
                Ok(Some(ProcessExit::Signaled))
            } else {
                Ok(None)
            }
        }

        fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
            Ok(GroupKillOutcome::Signaled)
        }

        fn kill_direct_child(&mut self) -> io::Result<()> {
            let _ = self.kill_calls.fetch_add(1, Ordering::AcqRel);
            if self.allow_reap.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM"))
            }
        }

        fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
            Ok(GroupProbeStatus::NoLiveMembers)
        }
    }

    let allow_reap = Arc::new(AtomicBool::new(false));
    let kill_calls = Arc::new(AtomicUsize::new(0));
    let (reaped_tx, reaped_rx) = mpsc::sync_channel::<()>(1);
    let mut managed = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
            SignalingChild {
                allow_reap: Arc::clone(&allow_reap),
                kill_calls: Arc::clone(&kill_calls),
                reaped_tx: Some(reaped_tx),
            },
        )),
        streams: StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };

    // Initial drop kill fails; orphan reaper takes ownership instead of dropping child.
    managed.abort_or_adopt_on_drop();
    assert!(!managed.is_active());
    assert!(kill_calls.load(Ordering::Acquire) >= 1);

    // Release child later: orphan reaper keeps polling and reaps it cleanly.
    allow_reap.store(true, Ordering::Release);
    assert_eq!(reaped_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
    assert!(kill_calls.load(Ordering::Acquire) >= 2);
}

#[test]
fn cancel_during_post_exit_drain_kills_group_before_reaping_leader() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    use super::super::super::{
        ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
        POST_EXIT_STREAM_DRAIN_GRACE_MS, ProcessStopStatus, StreamChunk, StreamSlots,
    };

    let (_tx, rx) = mpsc::channel::<StreamChunk>();
    let reap_calls = Arc::new(AtomicUsize::new(0));
    let child = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Ok(Some(ProcessExit::SUCCESS))],
        vec![Ok(())],
        Arc::clone(&reap_calls),
    );
    let mut managed = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(child)),
        streams: StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::pending(rx)),
            stderr: None,
        },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };

    // Leader exits as unreaped zombie while descendant holds stdout open:
    // enters Draining without reaping leader.
    assert_eq!(managed.try_wait(), Ok(None));
    assert!(managed.is_active());
    assert_eq!(reap_calls.load(Ordering::Acquire), 0);

    // Cancellation during Draining kills the process group while PGID is
    // still pinned and reaps the leader cleanly.
    assert!(managed.kill().is_err());
    assert_eq!(reap_calls.load(Ordering::Acquire), 1);
    assert!(!managed.is_active());

    // The end of the output never comes, so it is given up after its time.
    assert_eq!(managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
    let _ = managed.clock.advance_millis(POST_EXIT_STREAM_DRAIN_GRACE_MS - 1);
    assert!(managed.kill().is_err());
    let _ = managed.clock.advance_millis(1);
    assert_eq!(managed.kill(), Ok(()));
    assert!(matches!(managed.poll_stop_status(), ProcessStopStatus::ConfirmedStopped(_)));
}

#[test]
fn stream_error_retains_running_child_when_cleanup_kill_fails() {
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::super::{
        ActiveChild, ManagedProcess, OutputStreamSlot, POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
    };

    let reap_calls = Arc::new(AtomicUsize::new(0));
    let child = FakeManagedChild::new(
        vec![],
        vec![Ok(Some(ProcessExit::Signaled))],
        vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
        Arc::clone(&reap_calls),
    );
    let mut managed = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(child)),
        streams: StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::ready_err(
                "process output stream exceeded byte limit".to_owned(),
            )),
            stderr: None,
        },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };

    // Stream overflow triggers cleanup kill, which fails -> handle MUST stay active.
    assert!(matches!(
        managed.try_wait(),
        Err(ProcessError::IoFailed(ref detail)) if detail.contains("byte limit")
    ));
    assert!(managed.is_active());
    assert_eq!(reap_calls.load(Ordering::Acquire), 0);

    // Retrying kill() succeeds, reaps child, and clears active state.
    assert_eq!(managed.kill(), Ok(()));
    assert_eq!(reap_calls.load(Ordering::Acquire), 1);
    assert!(!managed.is_active());
}

#[test]
fn stdin_non_broken_pipe_error_fails_and_pending_stdin_fails_at_drain_deadline() {
    use std::io;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    use super::super::super::{
        ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
        POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlot, StreamSlots,
    };

    // Genuine non-BrokenPipe stdin error fails closed immediately.
    let child_err = FakeManagedChild::new(
        vec![],
        vec![Ok(Some(ProcessExit::SUCCESS))],
        vec![Ok(())],
        Arc::new(AtomicUsize::new(0)),
    );
    let mut managed_err = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(child_err)),
        streams: StreamSlots {
            stdin: Some(StreamSlot::Ready(Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "stdin EACCES",
            )))),
            stdout: Some(OutputStreamSlot::ready_ok(b"ok".to_vec())),
            stderr: None,
        },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert!(matches!(
        managed_err.try_wait(),
        Err(ProcessError::IoFailed(ref detail)) if detail.contains("stdin EACCES")
    ));
    assert!(!managed_err.is_active());

    // Pending stdin held open past post-exit drain deadline fails closed instead of
    // discarding the incomplete write and returning success.
    let (_tx, rx) = mpsc::sync_channel::<io::Result<()>>(1);
    let child_pending = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Ok(Some(ProcessExit::SUCCESS))],
        vec![Ok(())],
        Arc::new(AtomicUsize::new(0)),
    );
    let mut managed_pending = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
            child_pending,
        )),
        streams: StreamSlots {
            stdin: Some(StreamSlot::Pending { rx, _wanted: None }),
            stdout: Some(OutputStreamSlot::ready_ok(b"ok".to_vec())),
            stderr: None,
        },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: 0,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert!(matches!(
        managed_pending.try_wait(),
        Err(ProcessError::IoFailed(ref detail))
            if detail.contains("stdin write did not complete")
    ));
    assert!(!managed_pending.is_active());
}

#[test]
fn stream_error_unwedges_once_group_termination_is_confirmed() {
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::super::{
        ActiveChild, ManagedProcess, OutputStreamSlot, POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
    };

    let reap_calls = Arc::new(AtomicUsize::new(0));
    let child = FakeManagedChild::new(
        vec![],
        vec![Ok(Some(ProcessExit::SUCCESS))],
        vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
        Arc::clone(&reap_calls),
    );
    let mut managed = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(child)),
        streams: StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::ready_err(
                "process output stream exceeded byte limit".to_owned(),
            )),
            stderr: None,
        },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };

    // First try_wait fails stream + EPERM kill -> handle stays active without reaping.
    assert!(managed.try_wait().is_err());
    assert!(managed.is_active());
    assert_eq!(reap_calls.load(Ordering::Acquire), 0);

    // Once group termination is confirmed, next try_wait reaps and clears active state.
    assert!(managed.try_wait().is_err());
    assert!(!managed.is_active());
    assert_eq!(managed.kill(), Ok(()));
    assert_eq!(reap_calls.load(Ordering::Acquire), 1);
}

#[test]
fn kill_preserves_running_child_when_reap_wait_fails() {
    use std::io;

    use super::super::super::{
        ActiveChild, GroupKillOutcome, LeaderPollStatus, ManagedChildPort, ManagedProcess,
        POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
    };

    struct ReapFailsOnce {
        reap_failed: bool,
    }
    impl ManagedChildPort for ReapFailsOnce {
        fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
            Ok(LeaderPollStatus::Running)
        }
        fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
            if !self.reap_failed {
                self.reap_failed = true;
                return Err(io::Error::other("wait failed"));
            }
            Ok(Some(ProcessExit::Signaled))
        }
        fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
            Ok(GroupKillOutcome::Signaled)
        }
        fn kill_direct_child(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
            Ok(GroupProbeStatus::NoLiveMembers)
        }
    }

    let mut managed = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
            ReapFailsOnce { reap_failed: false },
        )),
        streams: StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert!(matches!(
        managed.kill(),
        Err(ProcessError::IoFailed(ref detail)) if detail.contains("wait failed")
    ));
    assert!(managed.is_active());
    assert_eq!(managed.kill(), Ok(()));
    assert!(!managed.is_active());
}

#[test]
fn manual_clock_enforces_exact_wall_clock_deadline_without_sleeping() {
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::super::{
        ActiveChild, LeaderPollStatus, ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
    };

    let clock = Arc::new(ManualClock::new());
    let reap_calls = Arc::new(AtomicUsize::new(0));
    let timeout = CliTimeoutSecs::const_new::<2>();
    let child = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::Running), Ok(LeaderPollStatus::Running)],
        vec![Ok(Some(ProcessExit::Signaled))],
        vec![Ok(())],
        Arc::clone(&reap_calls),
    );
    let mut managed = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(child)),
        streams: StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: Arc::clone(&clock),
        deadline: clock.now().saturating_add_millis(timeout.as_millis()),
        timeout,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };

    assert_eq!(clock.advance_millis(1_999), MonotonicInstant::from_millis(1_999));
    assert_eq!(managed.try_wait(), Ok(None));
    assert!(managed.is_active());
    assert_eq!(reap_calls.load(Ordering::Acquire), 0);

    assert_eq!(clock.advance_millis(1), MonotonicInstant::from_millis(2_000));
    assert_eq!(managed.try_wait(), Err(ProcessError::TimedOut { timeout }));
    assert!(!managed.is_active());
    assert_eq!(reap_calls.load(Ordering::Acquire), 1);

    // When timeout cleanup kill fails, try_wait propagates the termination
    // error (never TimedOut while still active) and preserves the handle so
    // callers never discard a failed group kill.
    let clock2 = Arc::new(ManualClock::new());
    let reap_calls2 = Arc::new(AtomicUsize::new(0));
    let child2 = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::Running)],
        vec![Ok(Some(ProcessExit::Signaled))],
        vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
        Arc::clone(&reap_calls2),
    );
    let mut managed2 = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(child2)),
        streams: StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: Arc::clone(&clock2),
        deadline: clock2.now().saturating_add_millis(timeout.as_millis()),
        timeout,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert_eq!(
        clock2.advance_millis(timeout.as_millis()),
        MonotonicInstant::from_millis(timeout.as_millis())
    );
    assert!(matches!(
        managed2.try_wait(),
        Err(ProcessError::IoFailed(ref detail)) if detail.contains("EPERM")
    ));
    assert!(managed2.is_active());
    assert_eq!(managed2.kill(), Ok(()));
    assert!(!managed2.is_active());
    assert_eq!(reap_calls2.load(Ordering::Acquire), 1);
}

#[test]
fn hard_deadline_overrides_late_completion_and_post_exit_draining() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    use super::super::super::{
        ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
        POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamChunk, StreamSlots,
    };

    // Case 1: leader exited late with ready stdout, polled at/after deadline -> TimedOut.
    let timeout = CliTimeoutSecs::const_new::<2>();
    let clock = Arc::new(ManualClock::new());
    let reaps = Arc::new(AtomicUsize::new(0));
    let child = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Ok(Some(ProcessExit::SUCCESS))],
        vec![Ok(())],
        Arc::clone(&reaps),
    );
    let mut managed = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(child)),
        streams: StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::ready_ok(b"late-success".to_vec())),
            stderr: None,
        },
        clock: Arc::clone(&clock),
        deadline: clock.now().saturating_add_millis(timeout.as_millis()),
        timeout,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert_eq!(clock.advance_millis(2_500), MonotonicInstant::from_millis(2_500));
    assert_eq!(managed.try_wait(), Err(ProcessError::TimedOut { timeout }));
    assert!(!managed.is_active());
    assert_eq!(reaps.load(Ordering::Acquire), 1);

    // Case 2: leader exits before deadline and enters post-exit drain, then
    // hard deadline expires before post_exit_grace_ms -> TimedOut even if
    // stream completes on the late poll.
    let (tx, rx) = mpsc::channel::<StreamChunk>();
    let clock2 = Arc::new(ManualClock::new());
    let reaps2 = Arc::new(AtomicUsize::new(0));
    let child2 = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Ok(Some(ProcessExit::SUCCESS))],
        vec![Ok(())],
        Arc::clone(&reaps2),
    );
    let mut draining = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(child2)),
        streams: StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::pending(rx)),
            stderr: None,
        },
        clock: Arc::clone(&clock2),
        deadline: clock2.now().saturating_add_millis(timeout.as_millis()),
        timeout,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert_eq!(clock2.advance_millis(1_800), MonotonicInstant::from_millis(1_800));
    assert_eq!(draining.try_wait(), Ok(None));
    assert!(draining.is_active());

    // Send EOF after deadline passes (still within 750ms grace from 1800ms).
    assert!(tx.send(StreamChunk::Data(b"late-drain".to_vec())).is_ok());
    assert!(tx.send(StreamChunk::Eof).is_ok());
    assert_eq!(clock2.advance_millis(200), MonotonicInstant::from_millis(2_000));
    assert_eq!(draining.try_wait(), Err(ProcessError::TimedOut { timeout }));
    assert!(!draining.is_active());
    assert_eq!(reaps2.load(Ordering::Acquire), 1);

    // Case 3: poll starts 1ms before deadline, bounded reap sleeps across deadline
    // (1,999 ms -> 2,004 ms) -> classifies as TimedOut while preserving reaped state.
    let clock3 = Arc::new(ManualClock::new());
    let reaps3 = Arc::new(AtomicUsize::new(0));
    let child3 = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Ok(None), Ok(None), Ok(None), Ok(None), Ok(None), Ok(Some(ProcessExit::SUCCESS))],
        vec![Ok(())],
        Arc::clone(&reaps3),
    );
    let mut crossing = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(child3)),
        streams: StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::ready_ok(b"crossed-deadline".to_vec())),
            stderr: None,
        },
        clock: Arc::clone(&clock3),
        deadline: clock3.now().saturating_add_millis(timeout.as_millis()),
        timeout,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert_eq!(clock3.advance_millis(1_999), MonotonicInstant::from_millis(1_999));
    assert_eq!(crossing.try_wait(), Err(ProcessError::TimedOut { timeout }));
    assert_eq!(clock3.now(), MonotonicInstant::from_millis(2_004));
    assert!(!crossing.is_active());
    assert_eq!(reaps3.load(Ordering::Acquire), 1);
}

#[test]
fn poll_stop_status_confirms_exit_without_issuing_kills_even_past_deadline() {
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::super::{
        ActiveChild, GroupKillOutcome, GroupProbeStatus, LeaderPollStatus, ManagedChildPort,
        ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS, ProcessStopStatus, StreamSlots,
    };

    struct CountingKillChild {
        leader_polls: std::collections::VecDeque<io::Result<LeaderPollStatus>>,
        group_checks: std::collections::VecDeque<io::Result<GroupProbeStatus>>,
        try_wait_outcomes: std::collections::VecDeque<io::Result<Option<ProcessExit>>>,
        kill_calls: Arc<AtomicUsize>,
    }
    impl ManagedChildPort for CountingKillChild {
        fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
            self.leader_polls.pop_front().unwrap_or(Ok(LeaderPollStatus::Running))
        }
        fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
            self.try_wait_outcomes.pop_front().unwrap_or(Ok(None))
        }
        fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
            Ok(GroupKillOutcome::Signaled)
        }
        fn kill_direct_child(&mut self) -> io::Result<()> {
            let _ = self.kill_calls.fetch_add(1, Ordering::AcqRel);
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM"))
        }
        fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
            self.group_checks.pop_front().unwrap_or(Ok(GroupProbeStatus::NoLiveMembers))
        }
    }

    let timeout = CliTimeoutSecs::const_new::<2>();
    let clock = Arc::new(ManualClock::new());
    let kill_calls = Arc::new(AtomicUsize::new(0));
    let child = CountingKillChild {
        leader_polls: std::collections::VecDeque::from([
            Ok(LeaderPollStatus::Running),
            Err(io::Error::other("probe failed")),
            Ok(LeaderPollStatus::ExitedUnreaped),
            Ok(LeaderPollStatus::ExitedUnreaped),
        ]),
        group_checks: std::collections::VecDeque::from([
            Ok(GroupProbeStatus::LiveMembersRemain),
            Ok(GroupProbeStatus::NoLiveMembers),
        ]),
        try_wait_outcomes: std::collections::VecDeque::from([Ok(Some(ProcessExit::Signaled))]),
        kill_calls: Arc::clone(&kill_calls),
    };
    let mut managed = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(child)),
        streams: StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: Arc::clone(&clock),
        deadline: clock.now().saturating_add_millis(timeout.as_millis()),
        timeout,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };

    // Advance past runner deadline: poll_stop_status MUST NOT issue kill().
    assert_eq!(clock.advance_millis(5_000), MonotonicInstant::from_millis(5_000));
    assert_eq!(managed.poll_stop_status(), ProcessStopStatus::StillRunning);
    assert_eq!(managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert_eq!(managed.poll_stop_status(), ProcessStopStatus::StillRunning);
    assert!(managed.poll_stop_status().is_confirmed());
    assert!(!managed.is_active());
    assert_eq!(kill_calls.load(Ordering::Acquire), 0);
    // Subsequent polls continue reporting ConfirmedStopped (never "already completed").
    assert!(managed.poll_stop_status().is_confirmed());
}

#[test]
fn sync_drive_preserves_managed_ownership_and_escalates_cleanup_retries() {
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::super::{
        ActiveChild, LeaderPollStatus, MAX_SYNC_CLEANUP_RETRIES, ManagedProcess,
        POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots, drive_managed_to_completion,
    };

    // Case 1: Two consecutive EPERM kills on timeout followed by success ->
    // retains ownership across the error boundary, retries cleanup, reaps child,
    // and returns TimedOut (never dropping unconfirmed handle).
    let timeout = CliTimeoutSecs::const_new::<2>();
    let clock1 = Arc::new(ManualClock::new());
    let reaps1 = Arc::new(AtomicUsize::new(0));
    let child1 = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::Running)],
        vec![Ok(Some(ProcessExit::Signaled))],
        vec![
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM-1")),
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM-2")),
            Ok(()),
        ],
        Arc::clone(&reaps1),
    );
    let mut managed1 = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(child1)),
        streams: StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: Arc::clone(&clock1),
        deadline: clock1.now().saturating_add_millis(timeout.as_millis()),
        timeout,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert_eq!(clock1.advance_millis(2_000), MonotonicInstant::from_millis(2_000));
    assert_eq!(
        drive_managed_to_completion(&mut managed1, None),
        Err(ProcessError::TimedOut { timeout })
    );
    assert!(!managed1.is_active());
    assert_eq!(reaps1.load(Ordering::Acquire), 1);

    // Case 2: Persistent EPERM across all cleanup retries -> reports explicit
    // unconfirmed termination while keeping lifecycle active.
    let clock2 = Arc::new(ManualClock::new());
    let reaps2 = Arc::new(AtomicUsize::new(0));
    let child2 = FakeManagedChild::new(
        (0..MAX_SYNC_CLEANUP_RETRIES + 4).map(|_| Ok(LeaderPollStatus::Running)).collect(),
        vec![],
        (0..=MAX_SYNC_CLEANUP_RETRIES + 2)
            .map(|_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")))
            .collect(),
        Arc::clone(&reaps2),
    );
    let mut managed2 = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(child2)),
        streams: StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: Arc::clone(&clock2),
        deadline: clock2.now().saturating_add_millis(timeout.as_millis()),
        timeout,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert_eq!(clock2.advance_millis(2_000), MonotonicInstant::from_millis(2_000));
    assert!(matches!(
        drive_managed_to_completion(&mut managed2, None),
        Err(ProcessError::UnconfirmedTermination(ref detail))
            if detail.contains("cleanup retries exhausted")
    ));
    assert!(managed2.is_active());
    assert_eq!(reaps2.load(Ordering::Acquire), 0);
}

#[test]
fn sync_drive_cancel_and_stream_init_cleanup_escalate_retries_without_swallowing() {
    use std::io;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::super::super::{
        ActiveChild, LeaderPollStatus, MAX_SYNC_CLEANUP_RETRIES, ManagedProcess,
        POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots, cleanup_managed_on_init_error,
        drive_managed_to_completion,
    };

    let timeout = CliTimeoutSecs::const_new::<2>();
    // Case 1: Cancellation path with transient EPERM retries until confirmed stopped.
    let clock3 = Arc::new(ManualClock::new());
    let reaps3 = Arc::new(AtomicUsize::new(0));
    let child3 = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::Running)],
        vec![Ok(Some(ProcessExit::Signaled))],
        vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM-cancel")), Ok(())],
        Arc::clone(&reaps3),
    );
    let mut managed3 = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(child3)),
        streams: StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: Arc::clone(&clock3),
        deadline: clock3.now().saturating_add_millis(timeout.as_millis()),
        timeout,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    let cancelled = AtomicBool::new(true);
    assert_eq!(drive_managed_to_completion(&mut managed3, Some(&cancelled)), Ok(None));
    assert!(!managed3.is_active());
    assert_eq!(reaps3.load(Ordering::Acquire), 1);

    // Case 4: Stream init cleanup retries and retains active managed ownership on failure.
    let init_err = io::Error::other("pipe thread spawn failed");
    let reaps4 = Arc::new(AtomicUsize::new(0));
    let init_child = FakeManagedChild::new(
        vec![],
        vec![Ok(Some(ProcessExit::Signaled))],
        vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
        Arc::clone(&reaps4),
    );
    let mut managed4 = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(init_child)),
        streams: StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(2_000),
        timeout,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert_eq!(
        cleanup_managed_on_init_error(&mut managed4, &init_err),
        ProcessError::IoFailed("pipe thread spawn failed".to_owned())
    );
    assert!(!managed4.is_active());
    assert_eq!(reaps4.load(Ordering::Acquire), 1);

    let reaps5 = Arc::new(AtomicUsize::new(0));
    let stuck_init_child = FakeManagedChild::new(
        (0..MAX_SYNC_CLEANUP_RETRIES + 4).map(|_| Ok(LeaderPollStatus::Running)).collect(),
        vec![],
        (0..=MAX_SYNC_CLEANUP_RETRIES + 1)
            .map(|_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")))
            .collect(),
        Arc::clone(&reaps5),
    );
    let mut managed5 = ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::running(
            stuck_init_child,
        )),
        streams: StreamSlots { stdin: None, stdout: None, stderr: None },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(2_000),
        timeout,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert!(matches!(
        cleanup_managed_on_init_error(&mut managed5, &init_err),
        ProcessError::UnconfirmedTermination(ref detail)
            if detail.contains("pipe thread spawn failed")
    ));
    assert!(managed5.is_active());
    assert_eq!(reaps5.load(Ordering::Acquire), 0);
}

#[test]
fn run_cancellable_with_timeout_preserves_custom_run_cancellable_override() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Clone, Default)]
    struct CustomCancellableRunner {
        run_calls: Arc<AtomicUsize>,
        cancellable_calls: Arc<AtomicUsize>,
    }

    impl ProcessRunner for CustomCancellableRunner {
        fn run(&mut self, _: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            let _ = self.run_calls.fetch_add(1, Ordering::AcqRel);
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ran".to_owned(), String::new()))
        }

        fn run_cancellable(
            &mut self,
            _: &CommandSpec,
            cancelled: &AtomicBool,
        ) -> Result<Option<ProcessOutput>, ProcessError> {
            let _ = self.cancellable_calls.fetch_add(1, Ordering::AcqRel);
            // Simulate cancellation discovered after waiting for an internal resource.
            cancelled.store(true, Ordering::Release);
            if cancelled.load(Ordering::Acquire) {
                return Ok(None);
            }
            Ok(None)
        }
    }

    let checked = sample_spec("/bin/sh", &["-c", "echo ok"], "").map(|spec| {
        let mut custom = CustomCancellableRunner::default();
        let flag = AtomicBool::new(false);
        assert_eq!(
            custom.run_cancellable_with_timeout(&spec, CliTimeoutSecs::const_new::<5>(), &flag,),
            Ok(None)
        );
        assert_eq!(custom.cancellable_calls.load(Ordering::Acquire), 1);
        assert_eq!(custom.run_calls.load(Ordering::Acquire), 0);

        // StdProcessRunner::run_cancellable_with_timeout still enforces timeout and cancel.
        let mut std_runner = StdProcessRunner::new();
        let cancelled = AtomicBool::new(true);
        assert_eq!(
            std_runner.run_cancellable_with_timeout(
                &spec,
                CliTimeoutSecs::const_new::<1>(),
                &cancelled,
            ),
            Ok(None)
        );
        let live = AtomicBool::new(false);
        let out =
            std_runner.run_cancellable_with_timeout(&spec, CliTimeoutSecs::const_new::<5>(), &live);
        assert_eq!(
            out,
            Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "ok\n".to_owned(), String::new())))
        );
    });
    assert_eq!(checked, Some(()));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PidProbeOutcome {
    Alive,
    ConfirmedAbsent,
    Inconclusive,
}

fn classify_kill_zero_probe(success: bool, stderr: &str) -> PidProbeOutcome {
    if success {
        PidProbeOutcome::Alive
    } else if stderr.contains("No such process") {
        PidProbeOutcome::ConfirmedAbsent
    } else {
        PidProbeOutcome::Inconclusive
    }
}

fn parse_descendant_marker_pid(pid_text: &str) -> Option<u32> {
    pid_text.trim().parse::<u32>().ok().filter(|&pid| pid > 0)
}

fn assert_descendant_marker_dead(marker: &std::path::Path, context: &str) {
    use std::fs;
    use std::process::{Command, Stdio};

    let pid_text = fs::read_to_string(marker);
    assert!(
        pid_text.is_ok(),
        "missing descendant PID marker {} ({context}): {pid_text:?}",
        marker.display()
    );
    let parsed = pid_text.ok().and_then(|raw| parse_descendant_marker_pid(&raw));
    assert!(parsed.is_some(), "malformed descendant PID marker {} ({context})", marker.display());
    if let Some(descendant_pid) = parsed {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut last_outcome = PidProbeOutcome::Alive;
        while Instant::now() < deadline {
            let output = Command::new("/bin/kill")
                .env_clear()
                .args(["-0", &descendant_pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output();
            last_outcome = match output {
                Ok(out) => {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    classify_kill_zero_probe(out.status.success(), &stderr)
                }
                Err(_) => PidProbeOutcome::Inconclusive,
            };
            if last_outcome == PidProbeOutcome::ConfirmedAbsent {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            last_outcome,
            PidProbeOutcome::ConfirmedAbsent,
            "descendant PID {descendant_pid} was not confirmed absent ({context})"
        );
    }
}

#[test]
fn kills_hung_child_and_descendant_group_when_wall_clock_timeout_expires() {
    use std::fs;

    // Validate strict probe classification: EPERM and empty stderr are inconclusive,
    // never mistaken for confirmed absence.
    assert_eq!(classify_kill_zero_probe(true, ""), PidProbeOutcome::Alive);
    assert_eq!(
        classify_kill_zero_probe(false, "kill: 123: No such process\n"),
        PidProbeOutcome::ConfirmedAbsent
    );
    assert_eq!(
        classify_kill_zero_probe(false, "kill: 123: Operation not permitted\n"),
        PidProbeOutcome::Inconclusive
    );
    assert_eq!(classify_kill_zero_probe(false, ""), PidProbeOutcome::Inconclusive);
    assert_eq!(parse_descendant_marker_pid("42\n"), Some(42));
    assert_eq!(parse_descendant_marker_pid("0\n"), None);
    assert_eq!(parse_descendant_marker_pid(""), None);
    assert_eq!(parse_descendant_marker_pid("not-a-pid"), None);

    let timeout = CliTimeoutSecs::const_new::<1>();
    let mut runner = StdProcessRunner::new().with_timeout(timeout);
    let marker_file = std::env::temp_dir()
        .join(format!("symbiote-timeout-descendant-pid-{}", std::process::id()));
    drop(fs::remove_file(&marker_file));

    let script = format!("sleep 30 & echo $! > '{}'; wait", marker_file.display());
    let checked = sample_spec("/bin/sh", &["-c", &script], "").map(|spec| {
        let started = Instant::now();
        let run_out = runner.run(&spec);
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "StdProcessRunner::run hung past wall-clock timeout"
        );
        assert_eq!(run_out, Err(ProcessError::TimedOut { timeout }));
        assert_descendant_marker_dead(&marker_file, "wall-clock timeout run");

        // Also verify spawn_with_timeout enforces the tighter per-call timeout.
        drop(fs::remove_file(&marker_file));
        let mut long_runner = StdProcessRunner::new();
        let spawned = long_runner.spawn_with_timeout(&spec, timeout);
        assert!(spawned.is_ok());
        if let Ok(mut handle) = spawned {
            let poll_started = Instant::now();
            let wait_out = poll_until_done(&mut handle, Duration::from_secs(6));
            assert!(poll_started.elapsed() < Duration::from_secs(6));
            assert_eq!(wait_out, Err(ProcessError::TimedOut { timeout }));
            assert_descendant_marker_dead(&marker_file, "wall-clock timeout spawn_with_timeout");
        }
    });
    drop(fs::remove_file(&marker_file));
    assert_eq!(checked, Some(()));
}

#[test]
fn does_not_hang_when_background_descendant_holds_stdout_and_stderr_open() {
    use std::fs;

    let mut runner = StdProcessRunner::new();
    let marker_file =
        std::env::temp_dir().join(format!("symbiote-drain-descendant-pid-{}", std::process::id()));
    drop(fs::remove_file(&marker_file));
    let script = format!("echo ok; sleep 30 & echo $! > '{}'", marker_file.display());
    let checked = sample_spec("/bin/sh", &["-c", &script], "").map(|spec| {
        let run_started = Instant::now();
        let run_out = runner.run(&spec);
        assert!(
            run_started.elapsed() < Duration::from_secs(5),
            "StdProcessRunner::run hung waiting for background pipe holder"
        );
        assert_eq!(
            run_out,
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok\n".to_owned(), String::new()))
        );
        assert_descendant_marker_dead(&marker_file, "completion drain run");

        drop(fs::remove_file(&marker_file));
        let spawn_started = Instant::now();
        let spawned = runner.spawn(&spec);
        assert!(spawned.is_ok());
        if let Ok(mut handle) = spawned {
            let wait_out = poll_until_done(&mut handle, Duration::from_secs(5));
            assert!(
                spawn_started.elapsed() < Duration::from_secs(5),
                "StdSpawnedProcess::try_wait hung waiting for background pipe holder"
            );
            assert_eq!(
                wait_out,
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok\n".to_owned(), String::new()))
            );
            assert_descendant_marker_dead(&marker_file, "completion drain spawn");
        }
    });
    drop(fs::remove_file(&marker_file));
    assert_eq!(checked, Some(()));
}

#[test]
fn stream_reader_handles_interrupts_errors_disconnects_and_dropped_receiver() {
    use std::io;
    use std::sync::mpsc;

    use super::super::super::{OutputStreamSlot, StreamChunk, read_bounded_stream_chunks};

    struct ScriptedReader {
        steps: std::collections::VecDeque<io::Result<Vec<u8>>>,
    }
    impl io::Read for ScriptedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.steps.pop_front() {
                Some(Ok(bytes)) => {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    Ok(n)
                }
                Some(Err(err)) => Err(err),
                None => Ok(0),
            }
        }
    }

    // Interrupted read retries and captures subsequent bytes until EOF.
    let (tx, rx) = mpsc::channel::<StreamChunk>();
    let reader = ScriptedReader {
        steps: std::collections::VecDeque::from([
            Err(io::Error::new(io::ErrorKind::Interrupted, "EINTR")),
            Ok(b"hi".to_vec()),
        ]),
    };
    read_bounded_stream_chunks(reader, 16, &tx);
    let mut slot = OutputStreamSlot::pending(rx);
    assert_eq!(slot.poll("stdout"), Ok(true));
    assert_eq!(slot.into_bytes(), b"hi");

    // Non-interrupted I/O error surfaces through OutputStreamSlot::poll.
    let (tx_err, rx_err) = mpsc::channel::<StreamChunk>();
    let err_reader = ScriptedReader {
        steps: std::collections::VecDeque::from([Err(io::Error::other("read boom"))]),
    };
    read_bounded_stream_chunks(err_reader, 16, &tx_err);
    let mut err_slot = OutputStreamSlot::pending(rx_err);
    assert!(matches!(
        err_slot.poll("stderr"),
        Err(ProcessError::IoFailed(ref detail)) if detail.contains("read boom")
    ));

    // An error of the question whether there is more names the stream, and it stays.
    let (tx_unknown, rx_unknown) = mpsc::channel::<StreamChunk>();
    assert!(tx_unknown.send(StreamChunk::CannotTell(io::Error::other("poll boom"))).is_ok());
    let mut unknown_slot = OutputStreamSlot::pending(rx_unknown);
    for _ in 0..2 {
        let incomplete = ProcessError::IncompleteOutput("stdout: poll boom".to_owned());
        assert_eq!(unknown_slot.poll("stdout"), Err(incomplete));
    }

    // Dropping receiver causes reader to exit cleanly without panicking.
    let (tx_drop, rx_drop) = mpsc::channel::<StreamChunk>();
    drop(rx_drop);
    let drop_reader =
        ScriptedReader { steps: std::collections::VecDeque::from([Ok(b"ignored".to_vec())]) };
    read_bounded_stream_chunks(drop_reader, 16, &tx_drop);

    // Disconnected sender without Eof reports stream thread disconnected.
    let (tx_disc, rx_disc) = mpsc::channel::<StreamChunk>();
    drop(tx_disc);
    let mut disc_slot = OutputStreamSlot::pending(rx_disc);
    assert!(matches!(
        disc_slot.poll("stdout"),
        Err(ProcessError::IoFailed(ref detail)) if detail.contains("disconnected")
    ));
}

#[test]
fn execute_group_kill_handles_esrch_and_permission_denied_branches() {
    use std::io;

    use super::super::super::{GroupKillOutcome, execute_group_kill};

    struct ScriptedKillChild {
        group_outcome: io::Result<GroupKillOutcome>,
        direct_outcome: io::Result<()>,
        zombie_probe: io::Result<bool>,
        direct_kills: usize,
        zombie_probes: usize,
    }

    impl ManagedChildPort for ScriptedKillChild {
        fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
            Ok(LeaderPollStatus::Running)
        }
        fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
            Ok(Some(ProcessExit::Signaled))
        }
        fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
            match &self.group_outcome {
                Ok(outcome) => Ok(*outcome),
                Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
            }
        }
        fn kill_direct_child(&mut self) -> io::Result<()> {
            self.direct_kills += 1;
            match &self.direct_outcome {
                Ok(()) => Ok(()),
                Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
            }
        }
        fn probe_group_has_only_zombies(&mut self) -> io::Result<bool> {
            self.zombie_probes += 1;
            match &self.zombie_probe {
                Ok(val) => Ok(*val),
                Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
            }
        }
        fn adopt_orphan_on_drop(&self) -> bool {
            false
        }
    }

    // ESRCH must still invoke direct child kill.
    let mut esrch_child = ScriptedKillChild {
        group_outcome: Ok(GroupKillOutcome::NoSuchProcessGroup),
        direct_outcome: Ok(()),
        zombie_probe: Ok(false),
        direct_kills: 0,
        zombie_probes: 0,
    };
    assert!(execute_group_kill(&mut esrch_child).is_ok());
    assert_eq!(esrch_child.direct_kills, 1);
    assert_eq!(esrch_child.zombie_probes, 0);

    // EPERM with zombie-only probe returning Ok(true) succeeds without direct kill.
    let mut zombie_eperm = ScriptedKillChild {
        group_outcome: Ok(GroupKillOutcome::PermissionDenied),
        direct_outcome: Ok(()),
        zombie_probe: Ok(true),
        direct_kills: 0,
        zombie_probes: 0,
    };
    assert!(execute_group_kill(&mut zombie_eperm).is_ok());
    assert_eq!(zombie_eperm.direct_kills, 0);
    assert_eq!(zombie_eperm.zombie_probes, 1);

    // EPERM with live members (Ok(false)) or probe error fails closed.
    let mut live_eperm = ScriptedKillChild {
        group_outcome: Ok(GroupKillOutcome::PermissionDenied),
        direct_outcome: Ok(()),
        zombie_probe: Ok(false),
        direct_kills: 0,
        zombie_probes: 0,
    };
    assert_eq!(
        execute_group_kill(&mut live_eperm).err().map(|err| err.kind()),
        Some(io::ErrorKind::PermissionDenied)
    );

    let mut err_eperm = ScriptedKillChild {
        group_outcome: Ok(GroupKillOutcome::PermissionDenied),
        direct_outcome: Ok(()),
        zombie_probe: Err(io::Error::other("ps unavailable")),
        direct_kills: 0,
        zombie_probes: 0,
    };
    assert_eq!(
        execute_group_kill(&mut err_eperm).err().map(|err| err.kind()),
        Some(io::ErrorKind::PermissionDenied)
    );
}

/// Without that, a group that can't be seen would not count as stopped when it is gone.
#[test]
fn leader_reaped_by_a_poll_after_our_kill_keeps_that_the_kill_was_sent() {
    use super::super::super::{GroupProbeStatus, ManagedLifecycle, StreamSlots};

    let (_tx, stdout) = ChildOutputStream::paired();
    let child =
        FakeManagedChild::new(vec![], vec![], vec![], Arc::default()).with_group_checks(vec![
            Err(std::io::Error::other("no answer")),
            Ok(GroupProbeStatus::RestrictedVisibility),
        ]);
    let mut managed = managed_for_test(child);
    managed.streams = StreamSlots { stdin: None, stdout: Some(stdout.into_slot()), stderr: None };
    assert!(managed.kill().is_err());
    if let ManagedLifecycle::Active(active) = &mut managed.lifecycle {
        active.child.leader_polls = [Ok(LeaderPollStatus::Reaped(ProcessExit::Signaled))].into();
    }
    assert_eq!(managed.try_wait(), Ok(None));
    assert!(managed.poll_stop_status().is_confirmed());
}

#[test]
fn time_for_the_output_counts_from_the_first_sight_of_the_exit() {
    use super::super::super::{GroupProbeStatus, POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots};

    for in_between in ["nothing", "a failed kill", "a stop probe"] {
        let (tx, stdout) = ChildOutputStream::paired();
        assert!(tx.leader_output_was_read());
        let refused = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let child = FakeManagedChild::new(
            vec![Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))],
            vec![],
            if in_between == "a failed kill" { vec![Err(refused)] } else { vec![] },
            Arc::default(),
        )
        .with_group_checks(if in_between == "a stop probe" {
            vec![Ok(GroupProbeStatus::LiveMembersRemain)]
        } else {
            vec![]
        });
        let mut managed = managed_for_test(child);
        managed.streams =
            StreamSlots { stdin: None, stdout: Some(stdout.into_slot()), stderr: None };
        assert_eq!(managed.try_wait(), Ok(None));
        let _ = managed.clock.advance_millis(400);
        match in_between {
            "a failed kill" => assert!(managed.kill().is_err()),
            "a stop probe" => assert!(!managed.poll_stop_status().is_confirmed()),
            _ => {}
        }
        let _ = managed.clock.advance_millis(POST_EXIT_STREAM_DRAIN_GRACE_MS - 401);
        assert_eq!(managed.try_wait(), Ok(None), "{in_between}");
        let _ = managed.clock.advance_millis(1);
        assert!(matches!(managed.try_wait(), Ok(Some(_))), "{in_between}");
    }
}

#[test]
fn reaped_leader_state_completes_and_confirms_without_extra_reap() {
    use std::sync::atomic::AtomicUsize;

    use super::super::super::{
        ActiveChild, ChildReapState, ManagedLifecycle, ManagedProcess, OutputStreamSlot,
        POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
    };

    // 1. LeaderPollStatus::Reaped completes via try_wait with no extra reap call.
    let reap_calls = Arc::new(AtomicUsize::new(0));
    let child = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))],
        vec![],
        vec![],
        Arc::clone(&reap_calls),
    );
    let mut managed = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(child)),
        streams: StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::ready_ok(b"reaped-ok".to_vec())),
            stderr: Some(OutputStreamSlot::ready_ok(Vec::new())),
        },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert_eq!(
        managed.try_wait(),
        Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "reaped-ok".to_owned(), String::new())))
    );
    assert_eq!(reap_calls.load(std::sync::atomic::Ordering::Acquire), 0);

    // 2. poll_stop_status recognizes LeaderPollStatus::Reaped immediately.
    let child_poll = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::Reaped(ProcessExit::Signaled))],
        vec![],
        vec![],
        Arc::clone(&reap_calls),
    );
    let mut managed_poll = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(child_poll)),
        streams: StreamSlots::empty(),
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert!(managed_poll.poll_stop_status().is_confirmed());

    // 3. FullyReaped draining state confirms on both kill() and poll_stop_status().
    let child_fully = FakeManagedChild::new(vec![], vec![], vec![], Arc::clone(&reap_calls));
    let mut managed_fully_kill = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild {
            child: child_fully,
            exited_at: Some(MonotonicInstant::ZERO),
            reap_state: ChildReapState::FullyReaped(ProcessExit::SUCCESS),
            leader_end: crate::runner::lifecycle::LeaderEnd::Unknown,
            kill_refused: false,
            post_exit_group_reap: PostExitGroupReapState::Idle,
        }),
        streams: StreamSlots::empty(),
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert_eq!(managed_fully_kill.kill(), Ok(()));

    let child_fully_poll = FakeManagedChild::new(vec![], vec![], vec![], Arc::clone(&reap_calls));
    let mut managed_fully_poll = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild {
            child: child_fully_poll,
            exited_at: Some(MonotonicInstant::ZERO),
            reap_state: ChildReapState::FullyReaped(ProcessExit::SUCCESS),
            leader_end: crate::runner::lifecycle::LeaderEnd::Unknown,
            kill_refused: false,
            post_exit_group_reap: PostExitGroupReapState::Idle,
        }),
        streams: StreamSlots::empty(),
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert!(managed_fully_poll.poll_stop_status().is_confirmed());
}

struct GroupCheckedReapedChild {
    polls: std::collections::VecDeque<std::io::Result<LeaderPollStatus>>,
    probes: std::collections::VecDeque<std::io::Result<GroupProbeStatus>>,
    absent: std::collections::VecDeque<std::io::Result<bool>>,
    group_kills: Arc<std::sync::atomic::AtomicUsize>,
}

impl ManagedChildPort for GroupCheckedReapedChild {
    fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
        self.polls.pop_front().unwrap_or(Ok(LeaderPollStatus::Running))
    }
    fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
        Err(std::io::Error::other("leader was already reaped"))
    }
    fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
        let _ = self.group_kills.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Ok(GroupKillOutcome::Signaled)
    }
    fn kill_direct_child(&mut self) -> std::io::Result<()> {
        Ok(())
    }
    fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
        self.probes.pop_front().unwrap_or(Ok(GroupProbeStatus::LiveMembersRemain))
    }
    fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
        self.absent.pop_front().unwrap_or(Ok(false))
    }
    fn adopt_orphan_on_drop(&self) -> bool {
        false
    }
}

const fn after_group_kill(
    child: GroupCheckedReapedChild,
) -> super::super::super::ActiveChild<GroupCheckedReapedChild> {
    super::super::super::ActiveChild {
        child,
        reap_state: super::super::super::ChildReapState::GroupKillSentUnreaped,
        leader_end: crate::runner::lifecycle::LeaderEnd::Unknown,
        exited_at: None,
        kill_refused: false,
        post_exit_group_reap: PostExitGroupReapState::Idle,
    }
}

fn make_reaped_managed(
    active: super::super::super::ActiveChild<GroupCheckedReapedChild>,
    streams: super::super::super::StreamSlots,
) -> super::super::super::ManagedProcess<GroupCheckedReapedChild, ManualClock> {
    super::super::super::ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(active),
        streams,
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: super::super::super::POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    }
}

#[test]
fn leader_poll_reaped_requires_explicit_group_termination_confirmation() {
    use std::collections::VecDeque;
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    use super::super::super::{ActiveChild, OutputStreamSlot, StreamSlots};

    // 1. poll_stop_status must NOT confirm LeaderPollStatus::Reaped while live members remain,
    //    or under RestrictedVisibility without prior group kill, or on probe error.
    let kills_1 = Arc::new(AtomicUsize::new(0));
    let mut managed_1 = make_reaped_managed(
        ActiveChild::running(GroupCheckedReapedChild {
            polls: VecDeque::from([Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))]),
            probes: VecDeque::from([
                Ok(GroupProbeStatus::LiveMembersRemain),
                Ok(GroupProbeStatus::RestrictedVisibility),
                Err(io::Error::other("probe glitch")),
                Ok(GroupProbeStatus::NoLiveMembers),
            ]),
            absent: VecDeque::new(),
            group_kills: Arc::clone(&kills_1),
        }),
        StreamSlots::empty(),
    );
    assert_eq!(managed_1.poll_stop_status(), ProcessStopStatus::StillRunning);
    assert_eq!(managed_1.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert_eq!(managed_1.poll_stop_status(), ProcessStopStatus::Inconclusive);
    let confirmed_1 = managed_1.poll_stop_status();
    assert_eq!(
        confirmed_1.termination().map(ConfirmedTermination::basis),
        Some(TerminationProofBasis::LeaderAndGroupReaped)
    );
    assert_eq!(kills_1.load(AtomicOrdering::Acquire), 0);

    // 2. GroupKillSentUnreaped + LeaderPollStatus::Reaped honors RestrictedVisibility -> probe_reaped_group_absent.
    let kills_2 = Arc::new(AtomicUsize::new(0));
    let mut managed_2 = make_reaped_managed(
        after_group_kill(GroupCheckedReapedChild {
            polls: VecDeque::from([Ok(LeaderPollStatus::Reaped(ProcessExit::Signaled))]),
            probes: VecDeque::from([
                Ok(GroupProbeStatus::LiveMembersRemain),
                Ok(GroupProbeStatus::RestrictedVisibility),
            ]),
            absent: VecDeque::from([Ok(false), Err(io::Error::other("absent glitch")), Ok(true)]),
            group_kills: Arc::clone(&kills_2),
        }),
        StreamSlots::empty(),
    );
    assert_eq!(managed_2.poll_stop_status(), ProcessStopStatus::StillRunning);
    assert_eq!(managed_2.poll_stop_status(), ProcessStopStatus::StillRunning);
    assert_eq!(managed_2.poll_stop_status(), ProcessStopStatus::Inconclusive);
    let confirmed_2 = managed_2.poll_stop_status();
    assert_eq!(
        confirmed_2.termination().map(ConfirmedTermination::basis),
        Some(TerminationProofBasis::LeaderReapedGroupAbsent)
    );

    // 3. try_wait on LeaderPollStatus::Reaped sends group kill and refuses completion while members remain.
    let kills_3 = Arc::new(AtomicUsize::new(0));
    let mut managed_3 = make_reaped_managed(
        ActiveChild::running(GroupCheckedReapedChild {
            polls: VecDeque::from([Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))]),
            probes: VecDeque::from([
                Ok(GroupProbeStatus::LiveMembersRemain),
                Ok(GroupProbeStatus::RestrictedVisibility),
            ]),
            absent: VecDeque::from([Ok(false), Ok(true)]),
            group_kills: Arc::clone(&kills_3),
        }),
        StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::ready_ok(b"done".to_vec())),
            stderr: Some(OutputStreamSlot::ready_ok(Vec::new())),
        },
    );
    assert_eq!(
        managed_3.try_wait(),
        Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "done", "")))
    );
    assert_eq!(kills_3.load(AtomicOrdering::Acquire), 1);
}

#[test]
fn leader_poll_reaped_confirms_slow_descendants_within_bound_and_fails_on_exhaustion() {
    use std::collections::VecDeque;
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    use super::super::super::{ActiveChild, ChildReapState, OutputStreamSlot, StreamSlots};

    // Slow-exiting group members confirm on a later poll while preserving output.
    let kills_4_slow = Arc::new(AtomicUsize::new(0));
    let mut slow_probes: VecDeque<io::Result<GroupProbeStatus>> =
        (0..BOUNDED_REAP_ATTEMPTS + 5).map(|_| Ok(GroupProbeStatus::LiveMembersRemain)).collect();
    slow_probes.push_back(Ok(GroupProbeStatus::NoLiveMembers));
    let mut managed_4_slow = make_reaped_managed(
        after_group_kill(GroupCheckedReapedChild {
            polls: VecDeque::from([Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))]),
            probes: slow_probes,
            absent: VecDeque::new(),
            group_kills: Arc::clone(&kills_4_slow),
        }),
        StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::ready_ok(b"preserved-answer".to_vec())),
            stderr: Some(OutputStreamSlot::ready_ok(Vec::new())),
        },
    );
    assert_eq!(managed_4_slow.try_wait(), Ok(None));
    assert!(managed_4_slow.is_active());
    assert!(managed_4_slow.is_awaiting_post_exit_confirmation());
    assert_eq!(kills_4_slow.load(AtomicOrdering::Acquire), 1);
    assert_eq!(
        managed_4_slow.try_wait(),
        Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "preserved-answer", "")))
    );
    assert_eq!(kills_4_slow.load(AtomicOrdering::Acquire), 2);
    assert!(!managed_4_slow.is_active());

    // Live members across all bounded post-exit confirmation attempts fail
    // try_wait with UnconfirmedTermination instead of releasing output.
    let kills_5 = Arc::new(AtomicUsize::new(0));
    let mut managed_5 = make_reaped_managed(
        after_group_kill(GroupCheckedReapedChild {
            polls: VecDeque::from([Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))]),
            probes: VecDeque::new(),
            absent: VecDeque::new(),
            group_kills: Arc::clone(&kills_5),
        }),
        StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::ready_ok(b"never-released".to_vec())),
            stderr: Some(OutputStreamSlot::ready_ok(Vec::new())),
        },
    );
    for _ in 0..usize::from(MAX_POST_EXIT_GROUP_REAP_RETRIES) {
        assert_eq!(managed_5.try_wait(), Ok(None));
        assert!(managed_5.is_active());
        assert!(managed_5.is_awaiting_post_exit_confirmation());
    }
    assert!(matches!(managed_5.try_wait(), Err(ProcessError::UnconfirmedTermination(_))));
    assert!(matches!(managed_5.try_wait(), Err(ProcessError::UnconfirmedTermination(_))));
    assert_eq!(
        kills_5.load(AtomicOrdering::Acquire),
        usize::from(MAX_POST_EXIT_GROUP_REAP_RETRIES) + 2
    );
    assert!(matches!(
        managed_5.lifecycle,
        ManagedLifecycle::Active(ActiveChild {
            reap_state: ChildReapState::LeaderReapedAfterGroupKill(ProcessExit::SUCCESS),
            post_exit_group_reap: PostExitGroupReapState::Exhausted,
            ..
        })
    ));
}

#[test]
fn non_adopting_child_drop_transitions_to_orphan_adopted_without_spawning_thread() {
    use std::io;

    use super::super::super::{
        ActiveChild, ManagedLifecycle, ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
    };

    struct NonAdoptingUnkillableChild;

    impl ManagedChildPort for NonAdoptingUnkillableChild {
        fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
            Ok(LeaderPollStatus::Running)
        }
        fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
            Ok(None)
        }
        fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
            Err(io::Error::other("simulated permanent kill failure"))
        }
        fn kill_direct_child(&mut self) -> io::Result<()> {
            Err(io::Error::other("simulated permanent kill failure"))
        }
        fn adopt_orphan_on_drop(&self) -> bool {
            false
        }
    }

    let mut managed_drop = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(NonAdoptingUnkillableChild)),
        streams: StreamSlots::empty(),
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    managed_drop.abort_or_adopt_on_drop();
    assert!(!managed_drop.is_active());
    assert_eq!(managed_drop.poll_stop_status(), ProcessStopStatus::Inconclusive);
}

struct MatrixChildState {
    clock: std::sync::Arc<symbiote_runtime::ManualClock>,
    leader_polls:
        std::collections::VecDeque<(u64, std::io::Result<super::super::super::LeaderPollStatus>)>,
    on_leader_poll: std::collections::VecDeque<Option<Box<dyn FnOnce() + Send>>>,
    wait_exits: std::collections::VecDeque<(u64, std::io::Result<Option<ProcessExit>>)>,
    group_kills: std::collections::VecDeque<std::io::Result<GroupKillOutcome>>,
    direct_kills: std::collections::VecDeque<std::io::Result<()>>,
    group_probes: std::collections::VecDeque<std::io::Result<GroupProbeStatus>>,
    absent_probes: std::collections::VecDeque<std::io::Result<bool>>,
    finalize_results: std::collections::VecDeque<std::io::Result<()>>,
    adopt_on_drop: bool,
}

impl MatrixChildState {
    fn new(clock: std::sync::Arc<symbiote_runtime::ManualClock>) -> Self {
        Self {
            clock,
            leader_polls: std::collections::VecDeque::new(),
            on_leader_poll: std::collections::VecDeque::new(),
            wait_exits: std::collections::VecDeque::new(),
            group_kills: std::collections::VecDeque::new(),
            direct_kills: std::collections::VecDeque::new(),
            group_probes: std::collections::VecDeque::new(),
            absent_probes: std::collections::VecDeque::new(),
            finalize_results: std::collections::VecDeque::new(),
            adopt_on_drop: false,
        }
    }
}

struct MatrixManagedChild(std::sync::Arc<std::sync::Mutex<MatrixChildState>>);

impl ManagedChildPort for MatrixManagedChild {
    fn poll_leader_state(&mut self) -> std::io::Result<super::super::super::LeaderPollStatus> {
        let (hook, step) = self.0.lock().map_or((None, None), |mut s| {
            let hook = s.on_leader_poll.pop_front().flatten();
            let next = s.leader_polls.pop_front().map(|(adv, res)| {
                if adv > 0 {
                    let _ = s.clock.advance_millis(adv);
                }
                res
            });
            (hook, next)
        });
        if let Some(run_hook) = hook {
            run_hook();
        }
        step.unwrap_or(Ok(super::super::super::LeaderPollStatus::Running))
    }

    fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
        let step = self.0.lock().ok().and_then(|mut s| {
            let next = s.wait_exits.pop_front();
            next.map(|(adv, res)| {
                if adv > 0 {
                    let _ = s.clock.advance_millis(adv);
                }
                res
            })
        });
        step.unwrap_or(Ok(Some(ProcessExit::SUCCESS)))
    }

    fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
        let step = self.0.lock().ok().and_then(|mut s| s.group_kills.pop_front());
        step.unwrap_or(Ok(GroupKillOutcome::Signaled))
    }

    fn kill_direct_child(&mut self) -> std::io::Result<()> {
        let step = self.0.lock().ok().and_then(|mut s| s.direct_kills.pop_front());
        step.unwrap_or(Ok(()))
    }

    fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
        let step = self.0.lock().ok().and_then(|mut s| s.group_probes.pop_front());
        step.unwrap_or(Ok(GroupProbeStatus::NoLiveMembers))
    }

    fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
        let step = self.0.lock().ok().and_then(|mut s| s.absent_probes.pop_front());
        step.unwrap_or(Ok(true))
    }

    fn adopt_orphan_on_drop(&self) -> bool {
        self.0.lock().is_ok_and(|s| s.adopt_on_drop)
    }

    fn finalize_containment(&mut self) -> std::io::Result<()> {
        let step = self.0.lock().ok().and_then(|mut s| s.finalize_results.pop_front());
        step.unwrap_or(Ok(()))
    }
}

struct MatrixSpawnStep {
    child: std::io::Result<MatrixManagedChild>,
    stdin: std::io::Result<Option<ChildStdinStream>>,
    stdout: std::io::Result<Option<ChildOutputStream>>,
    stderr: std::io::Result<Option<ChildOutputStream>>,
}

struct MatrixProcessControl {
    steps: std::collections::VecDeque<MatrixSpawnStep>,
    current: Option<MatrixSpawnStep>,
}

impl ProcessControlPort for MatrixProcessControl {
    type Child = MatrixManagedChild;

    fn spawn_child(
        &mut self,
        _spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
    ) -> std::io::Result<Self::Child> {
        self.current = self.steps.pop_front();
        match self.current.as_mut() {
            Some(step) => {
                core::mem::replace(&mut step.child, Err(std::io::Error::other("consumed")))
            }
            None => Err(std::io::Error::other("no scripted spawn")),
        }
    }

    fn start_stdin(
        &mut self,
        _child: &mut Self::Child,
        _stdin: &CommandStdin,
    ) -> std::io::Result<Option<ChildStdinStream>> {
        match self.current.as_mut() {
            Some(step) => core::mem::replace(&mut step.stdin, Ok(None)),
            None => Ok(None),
        }
    }

    fn start_stdout(
        &mut self,
        _child: &mut Self::Child,
    ) -> std::io::Result<Option<ChildOutputStream>> {
        match self.current.as_mut() {
            Some(step) => core::mem::replace(&mut step.stdout, Ok(None)),
            None => Ok(None),
        }
    }

    fn start_stderr(
        &mut self,
        _child: &mut Self::Child,
    ) -> std::io::Result<Option<ChildOutputStream>> {
        match self.current.take() {
            Some(step) => step.stderr,
            None => Ok(None),
        }
    }
}

fn make_managed(
    child: MatrixManagedChild,
    streams: super::super::super::StreamSlots,
    clock: std::sync::Arc<symbiote_runtime::ManualClock>,
    deadline_ms: u64,
) -> super::super::super::ManagedProcess<
    MatrixManagedChild,
    std::sync::Arc<symbiote_runtime::ManualClock>,
> {
    use symbiote_runtime::ClockPort as _;

    let now = clock.now();
    super::super::super::ManagedProcess {
        lifecycle: super::super::super::ManagedLifecycle::Active(
            super::super::super::ActiveChild::running(child),
        ),
        streams,
        clock,
        deadline: now.saturating_add_millis(deadline_ms),
        timeout: CliTimeoutSecs::const_new::<2>(),
        post_exit_grace_ms: 100,
        leader_probe_interval_ms: 25,
        last_leader_probe: None,
    }
}

fn push_ok_matrix_child(
    runner: &mut StdProcessRunner<
        std::sync::Arc<symbiote_runtime::ManualClock>,
        MatrixProcessControl,
    >,
    clock: &std::sync::Arc<symbiote_runtime::ManualClock>,
) {
    let mut st = MatrixChildState::new(std::sync::Arc::clone(clock));
    st.leader_polls.push_back((0, Ok(super::super::super::LeaderPollStatus::ExitedUnreaped)));
    runner.control_mut().steps.push_back(MatrixSpawnStep {
        child: Ok(MatrixManagedChild(std::sync::Arc::new(std::sync::Mutex::new(st)))),
        stdin: Ok(Some(ChildStdinStream::ready(Ok(())))),
        stdout: Ok(Some(ChildOutputStream::ready(b"ok".to_vec()))),
        stderr: Ok(Some(ChildOutputStream::ready(Vec::new()))),
    });
}

#[test]
fn covers_std_runner_run_and_spawn_env_policy_matrix() {
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use symbiote_runtime::ManualClock;

    use super::super::super::{LeaderPollStatus, ProcessFailure};

    let checked = sample_spec("matrix-cli", &[], "hi").map(|spec| {
        let clock = Arc::new(ManualClock::new());
        let control = MatrixProcessControl { steps: VecDeque::new(), current: None };
        let mut runner = StdProcessRunner::with_clock_control_and_timeout(
            Arc::clone(&clock),
            control,
            CliTimeoutSecs::const_new::<5>(),
        );
        assert_eq!(ProcessSpawner::max_timeout(&runner), Some(CliTimeoutSecs::const_new::<5>()));

        push_ok_matrix_child(&mut runner, &clock);
        assert!(runner.run(&spec).is_ok());
        push_ok_matrix_child(&mut runner, &clock);
        assert!(matches!(runner.run_cancellable(&spec, &AtomicBool::new(false)), Ok(Some(_))));
        push_ok_matrix_child(&mut runner, &clock);
        assert!(matches!(
            runner.run_cancellable_with_timeout(
                &spec,
                CliTimeoutSecs::const_new::<2>(),
                &AtomicBool::new(false),
            ),
            Ok(Some(_))
        ));
        push_ok_matrix_child(&mut runner, &clock);
        assert!(matches!(
            runner.run_cancellable_with_timeout(
                &spec,
                CliTimeoutSecs::const_new::<10>(),
                &AtomicBool::new(false),
            ),
            Ok(Some(_))
        ));

        assert!(matches!(
            runner.run_with_env_policy(&spec, &ChildEnvPolicy::minimal(), None, Some(0), None,),
            Err(ProcessFailure::Terminal(ProcessError::TimedOut { .. }))
        ));
        assert!(matches!(
            runner.run_with_env_policy(
                &spec,
                &ChildEnvPolicy::minimal(),
                None,
                None,
                Some(&AtomicBool::new(true)),
            ),
            Ok(None)
        ));
        assert!(matches!(
            runner.run_with_env_policy(&spec, &ChildEnvPolicy::minimal(), None, None, None),
            Err(ProcessFailure::Terminal(ProcessError::SpawnFailed { .. }))
        ));

        let mut st_late_confirm = MatrixChildState::new(Arc::clone(&clock));
        st_late_confirm.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
        st_late_confirm.wait_exits.push_back((6_000, Ok(Some(ProcessExit::SUCCESS))));
        runner.control_mut().steps.push_back(MatrixSpawnStep {
            child: Ok(MatrixManagedChild(Arc::new(Mutex::new(st_late_confirm)))),
            stdin: Ok(None),
            stdout: Ok(None),
            stderr: Ok(None),
        });
        assert!(matches!(
            runner.run_with_env_policy(&spec, &ChildEnvPolicy::minimal(), None, Some(500), None,),
            Err(ProcessFailure::Terminal(ProcessError::TimedOut { .. }))
        ));
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn covers_std_runner_init_errors() {
    use std::collections::VecDeque;
    use std::io;
    use std::sync::{Arc, Mutex};

    use symbiote_runtime::ManualClock;

    use super::super::super::{LeaderPollStatus, ProcessFailure};

    let checked = sample_spec("matrix-cli-init", &[], "hi").map(|spec| {
        let clock = Arc::new(ManualClock::new());
        let control = MatrixProcessControl { steps: VecDeque::new(), current: None };
        let mut runner = StdProcessRunner::with_clock_control_and_timeout(
            Arc::clone(&clock),
            control,
            CliTimeoutSecs::const_new::<5>(),
        );

        assert!(matches!(
            runner.spawn_with_env_policy(&spec, &ChildEnvPolicy::minimal(), None, Some(0)),
            Err(ProcessFailure::Terminal(ProcessError::TimedOut { .. }))
        ));
        assert!(matches!(
            runner.spawn_with_env_policy(&spec, &ChildEnvPolicy::minimal(), None, Some(500),),
            Err(ProcessFailure::Terminal(ProcessError::SpawnFailed { .. }))
        ));

        let st_stdin = MatrixChildState::new(Arc::clone(&clock));
        runner.control_mut().steps.push_back(MatrixSpawnStep {
            child: Ok(MatrixManagedChild(Arc::new(Mutex::new(st_stdin)))),
            stdin: Err(io::Error::other("stdin-init-fail")),
            stdout: Ok(None),
            stderr: Ok(None),
        });
        assert!(matches!(
            runner.spawn_with_env_policy(&spec, &ChildEnvPolicy::minimal(), None, Some(500),),
            Err(ProcessFailure::Terminal(ProcessError::IoFailed(_)))
        ));

        let mut st_stdout = MatrixChildState::new(Arc::clone(&clock));
        for _ in 0..40 {
            st_stdout.group_kills.push_back(Err(io::Error::other("eperm")));
            st_stdout.leader_polls.push_back((0, Ok(LeaderPollStatus::Running)));
        }
        runner.control_mut().steps.push_back(MatrixSpawnStep {
            child: Ok(MatrixManagedChild(Arc::new(Mutex::new(st_stdout)))),
            stdin: Ok(None),
            stdout: Err(io::Error::other("stdout-init-fail")),
            stderr: Ok(None),
        });
        assert!(matches!(
            runner.spawn_with_env_policy(&spec, &ChildEnvPolicy::minimal(), None, Some(500),),
            Err(ProcessFailure::Unconfirmed { stop_handle: Some(_), .. })
        ));

        let st_stderr = MatrixChildState::new(Arc::clone(&clock));
        runner.control_mut().steps.push_back(MatrixSpawnStep {
            child: Ok(MatrixManagedChild(Arc::new(Mutex::new(st_stderr)))),
            stdin: Ok(None),
            stdout: Ok(None),
            stderr: Err(io::Error::other("stderr-init-fail")),
        });
        assert!(matches!(
            runner.spawn_with_env_policy(&spec, &ChildEnvPolicy::minimal(), None, Some(500),),
            Err(ProcessFailure::Terminal(ProcessError::IoFailed(_)))
        ));
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn covers_std_runner_active_failure_and_drop_adoption() {
    use std::collections::VecDeque;
    use std::io;
    use std::sync::{Arc, Mutex};

    use symbiote_runtime::{ManualClock, MonotonicInstant, SystemClock};

    use super::super::super::{
        ActiveChild, LeaderPollStatus, ManagedLifecycle, ManagedProcess, ProcessFailure,
        StreamSlots,
    };

    let checked = sample_spec("matrix-cli-drop", &[], "hi").map(|spec| {
        let clock = Arc::new(ManualClock::new());
        let control = MatrixProcessControl { steps: VecDeque::new(), current: None };
        let mut runner = StdProcessRunner::with_clock_control_and_timeout(
            Arc::clone(&clock),
            control,
            CliTimeoutSecs::const_new::<5>(),
        );

        let mut st_unconf = MatrixChildState::new(Arc::clone(&clock));
        for _ in 0..40 {
            st_unconf.group_kills.push_back(Err(io::Error::other("eperm")));
            st_unconf.leader_polls.push_back((0, Ok(LeaderPollStatus::Running)));
        }
        runner.control_mut().steps.push_back(MatrixSpawnStep {
            child: Ok(MatrixManagedChild(Arc::new(Mutex::new(st_unconf)))),
            stdin: Ok(None),
            stdout: Ok(Some(ChildOutputStream::ready_error("broken-pipe"))),
            stderr: Ok(None),
        });
        assert!(matches!(
            runner.run_with_env_policy(&spec, &ChildEnvPolicy::minimal(), None, Some(500), None,),
            Err(ProcessFailure::Unconfirmed { stop_handle: Some(_), .. })
        ));

        push_ok_matrix_child(&mut runner, &clock);
        if let Ok(mut h) = runner.spawn(&spec) {
            assert!(matches!(h.try_wait(), Ok(Some(_))));
            drop(h);
        }
        let st_drop_ok = MatrixChildState::new(Arc::clone(&clock));
        runner.control_mut().steps.push_back(MatrixSpawnStep {
            child: Ok(MatrixManagedChild(Arc::new(Mutex::new(st_drop_ok)))),
            stdin: Ok(None),
            stdout: Ok(None),
            stderr: Ok(None),
        });
        if let Ok(h) = runner.spawn(&spec) {
            drop(h);
        }
        let mut st_adopt = MatrixChildState::new(Arc::clone(&clock));
        st_adopt.adopt_on_drop = true;
        st_adopt.group_kills.push_back(Err(io::Error::other("eperm-once")));
        st_adopt.group_kills.push_back(Err(io::Error::other("eperm-twice")));
        st_adopt.leader_polls.push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
        runner.control_mut().steps.push_back(MatrixSpawnStep {
            child: Ok(MatrixManagedChild(Arc::new(Mutex::new(st_adopt)))),
            stdin: Ok(None),
            stdout: Ok(None),
            stderr: Ok(None),
        });
        if let Ok(h) = runner.spawn(&spec) {
            drop(h);
        }
        let mut sys_state = MatrixChildState::new(Arc::clone(&clock));
        sys_state.group_kills.push_back(Err(std::io::Error::other("no kill yet")));
        let mut sys_managed = ManagedProcess {
            lifecycle: ManagedLifecycle::Active(ActiveChild::running(MatrixManagedChild(
                Arc::new(Mutex::new(sys_state)),
            ))),
            streams: StreamSlots::empty(),
            clock: SystemClock::new(),
            deadline: MonotonicInstant::ZERO,
            timeout: CliTimeoutSecs::const_new::<1>(),
            post_exit_grace_ms: 100,
            leader_probe_interval_ms: 25,
            last_leader_probe: None,
        };
        // Neither a kill that fails nor a status that can't be known is a stop.
        assert!(!crate::Orphan::try_confirm_stopped(&mut sys_managed, crate::FailedTries::Few));
        assert!(crate::Orphan::try_confirm_stopped(&mut sys_managed, crate::FailedTries::Few));
    });
    assert_eq!(checked, Some(()));
}

/// The system shows the group only as long as its leader isn't reaped, and no kill gets
/// through. Then only the question for exhausted kills finds out that nothing runs.
#[test]
fn orphan_with_restricted_visibility_is_confirmed_after_many_tries() {
    use std::sync::{Arc, Mutex};

    use symbiote_runtime::{MonotonicInstant, SystemClock};

    use super::super::super::{
        ActiveChild, LeaderPollStatus, ManagedLifecycle, ManagedProcess, StreamSlots,
    };
    use crate::FailedTries;

    let clock = Arc::new(symbiote_runtime::ManualClock::new());
    let mut state = MatrixChildState::new(Arc::clone(&clock));
    for _ in 0..2 {
        state.group_kills.push_back(Err(std::io::ErrorKind::PermissionDenied.into()));
        state.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
        state.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
    }
    let mut orphan = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(MatrixManagedChild(Arc::new(
            Mutex::new(state),
        )))),
        streams: StreamSlots::empty(),
        clock: SystemClock::new(),
        deadline: MonotonicInstant::ZERO,
        timeout: CliTimeoutSecs::const_new::<1>(),
        post_exit_grace_ms: 100,
        leader_probe_interval_ms: 25,
        last_leader_probe: None,
    };
    assert!(!crate::Orphan::try_confirm_stopped(&mut orphan, FailedTries::Few));
    assert!(crate::Orphan::try_confirm_stopped(&mut orphan, FailedTries::Many));
}

/// Kills fail for a while, and not because they are refused. The leader must not be reaped
/// then, or no kill could reach the descendant that is left once they get through.
#[test]
fn orphan_whose_kills_fail_is_killed_again_when_they_work() {
    use std::sync::{Arc, Mutex};

    use symbiote_runtime::{MonotonicInstant, SystemClock};

    use super::super::super::{
        ActiveChild, LeaderPollStatus, ManagedLifecycle, ManagedProcess, StreamSlots,
    };
    use crate::FailedTries;

    const FAILED_TRIES: usize = 3;
    let clock = Arc::new(symbiote_runtime::ManualClock::new());
    let mut state = MatrixChildState::new(Arc::clone(&clock));
    for _ in 0..FAILED_TRIES {
        state.group_kills.push_back(Err(std::io::ErrorKind::TimedOut.into()));
        state.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
        state.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
    }
    // The descendant lives until a kill gets through.
    state.absent_probes.push_back(Ok(false));
    let child = Arc::new(Mutex::new(state));
    let mut orphan = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(MatrixManagedChild(Arc::clone(
            &child,
        )))),
        streams: StreamSlots::empty(),
        clock: SystemClock::new(),
        deadline: MonotonicInstant::ZERO,
        timeout: CliTimeoutSecs::const_new::<1>(),
        post_exit_grace_ms: 100,
        leader_probe_interval_ms: 25,
        last_leader_probe: None,
    };
    for _ in 0..FAILED_TRIES {
        assert!(!crate::Orphan::try_confirm_stopped(&mut orphan, FailedTries::Many));
    }
    // Now the kill gets through, and it must be sent.
    let marked = child.lock().map(|mut state| {
        state.group_kills.push_back(Ok(GroupKillOutcome::Signaled));
    });
    assert!(marked.is_ok());
    assert!(crate::Orphan::try_confirm_stopped(&mut orphan, FailedTries::Many));
    assert_eq!(child.lock().map(|state| state.group_kills.len()).ok(), Some(0));
}

/// A later time would give the output more than its own.
#[test]
fn first_sight_of_the_exit_stays() {
    use std::sync::{Arc, Mutex};

    use symbiote_runtime::{ManualClock, MonotonicInstant};

    use super::super::super::{LeaderPollStatus, ManagedLifecycle, StreamSlots};

    let clock = Arc::new(ManualClock::new());
    let mut state = MatrixChildState::new(Arc::clone(&clock));
    for _ in 0..2 {
        state.leader_polls.push_back((5, Ok(LeaderPollStatus::ExitedUnreaped)));
    }
    let child = MatrixManagedChild(Arc::new(Mutex::new(state)));
    let mut managed = make_managed(child, StreamSlots::empty(), Arc::clone(&clock), 500);
    let mut seen = Vec::new();
    if let ManagedLifecycle::Active(active) = &mut managed.lifecycle {
        for _ in 0..2 {
            seen.push(active.poll_leader_exit(&clock).ok().flatten());
        }
    }
    assert_eq!(seen, [Some(MonotonicInstant::from_millis(5)); 2]);
}

/// The same child, whose output comes after it was killed, and whose exit is seen too late.
#[test]
fn output_is_taken_after_a_kill_but_not_after_the_time_limit() {
    use std::sync::{Arc, Mutex};

    use symbiote_runtime::ManualClock;

    use super::super::super::{LeaderPollStatus, StreamSlots};

    let start = |exit_after_ms: u64| {
        let clock = Arc::new(ManualClock::new());
        let mut state = MatrixChildState::new(Arc::clone(&clock));
        state.leader_polls.push_back((exit_after_ms, Ok(LeaderPollStatus::ExitedUnreaped)));
        let (tx, stream) = ChildOutputStream::paired();
        let streams = StreamSlots { stdin: None, stdout: Some(stream.into_slot()), stderr: None };
        let child = MatrixManagedChild(Arc::new(Mutex::new(state)));
        (tx, make_managed(child, streams, clock, 500))
    };

    let (tx, mut managed) = start(0);
    assert_eq!(managed.try_wait(), Ok(None));
    assert!(managed.kill().is_err());
    assert_eq!(managed.try_wait(), Ok(None));
    assert!(tx.send_bytes(b"answer".to_vec()));
    tx.finish();
    let output = managed.try_wait().ok().flatten();
    assert_eq!(output.map(|output| output.stdout), Some("answer".to_owned()));
    assert!(matches!(managed.try_wait(), Err(ProcessError::IoFailed(_))));

    let (_tx, mut managed) = start(500);
    assert!(matches!(managed.try_wait(), Err(ProcessError::TimedOut { .. })));

    #[cfg_attr(not(unix), allow(unused_variables))]
    let (tx, mut managed) = start(0);
    assert_eq!(managed.try_wait(), Ok(None));
    let _ = managed.clock.advance_millis(100);
    #[cfg(unix)]
    {
        assert_eq!(managed.try_wait(), Ok(None));
        assert!(tx.send_bytes(more_than_a_pipe_holds()));
    }
    let incomplete = matches!(managed.try_wait(), Err(ProcessError::IncompleteOutput(_)));
    assert_eq!(incomplete, cfg!(unix));
}

#[test]
fn covers_managed_try_wait_stream_leader_and_post_exit_paths() {
    use std::io;
    use std::sync::{Arc, Mutex};

    use symbiote_runtime::ManualClock;

    use super::super::super::{LeaderPollStatus, StreamSlots};

    let clock = Arc::new(ManualClock::new());
    let st_expired = Arc::new(Mutex::new(MatrixChildState::new(Arc::clone(&clock))));
    let mut m_expired =
        make_managed(MatrixManagedChild(st_expired), StreamSlots::empty(), Arc::clone(&clock), 10);
    let _ = clock.advance_millis(20);
    assert!(matches!(m_expired.try_wait(), Err(ProcessError::TimedOut { .. })));
    assert!(matches!(m_expired.try_wait(), Err(ProcessError::IoFailed(_))));
    assert_eq!(m_expired.kill(), Ok(()));

    let mut m_stream_ok = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(MatrixChildState::new(Arc::clone(&clock))))),
        StreamSlots {
            stdin: None,
            stdout: Some(ChildOutputStream::ready_error("entry-err").into_slot()),
            stderr: None,
        },
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(m_stream_ok.try_wait(), Err(ProcessError::IoFailed(_))));

    let mut st_stream_err = MatrixChildState::new(Arc::clone(&clock));
    st_stream_err.group_kills.push_back(Err(io::Error::other("abort-fail")));
    let mut m_stream_err = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_stream_err))),
        StreamSlots {
            stdin: None,
            stdout: Some(ChildOutputStream::ready_error("entry-err-2").into_slot()),
            stderr: None,
        },
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(m_stream_err.try_wait(), Err(ProcessError::IoFailed(_))));

    let mut st_poll_err = MatrixChildState::new(Arc::clone(&clock));
    st_poll_err.leader_polls.push_back((0, Err(io::Error::other("ps-fail"))));
    let mut m_poll_err = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_poll_err))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(m_poll_err.try_wait(), Err(ProcessError::IoFailed(_))));

    let (_tx_run, out_run) = ChildOutputStream::paired();
    let mut st_run = MatrixChildState::new(Arc::clone(&clock));
    st_run.leader_polls.push_back((0, Ok(LeaderPollStatus::Running)));
    st_run.leader_polls.push_back((500, Ok(LeaderPollStatus::Running)));
    let mut m_run = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_run))),
        StreamSlots { stdin: None, stdout: Some(out_run.into_slot()), stderr: None },
        Arc::clone(&clock),
        400,
    );
    assert_eq!(m_run.try_wait(), Ok(None));
    assert_eq!(m_run.try_wait(), Ok(None));
    let _ = clock.advance_millis(30);
    assert!(matches!(m_run.try_wait(), Err(ProcessError::TimedOut { .. })));

    let (tx_ragk, out_ragk) = ChildOutputStream::paired();
    let mut st_ragk = MatrixChildState::new(Arc::clone(&clock));
    st_ragk.group_kills.push_back(Ok(GroupKillOutcome::Signaled));
    st_ragk.group_probes.push_back(Err(io::Error::other("probe-fail-1")));
    st_ragk.group_kills.push_back(Ok(GroupKillOutcome::Signaled));
    st_ragk.group_probes.push_back(Err(io::Error::other("probe-fail-2")));
    st_ragk.leader_polls.push_back((500, Ok(LeaderPollStatus::ExitedUnreaped)));
    let mut m_ragk = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_ragk))),
        StreamSlots { stdin: None, stdout: Some(out_ragk.into_slot()), stderr: None },
        Arc::clone(&clock),
        400,
    );
    assert!(m_ragk.kill().is_err());
    assert!(m_ragk.kill().is_err());
    tx_ragk.finish();
    assert!(matches!(m_ragk.try_wait(), Err(ProcessError::TimedOut { .. })));
}

#[test]
fn covers_managed_post_exit_repoll_and_draining() {
    use std::io;
    use std::sync::{Arc, Mutex, mpsc};

    use symbiote_runtime::ManualClock;

    use super::super::super::{LeaderPollStatus, StreamSlots};

    let clock = Arc::new(ManualClock::new());
    let (tx_ok, out_ok) = ChildOutputStream::paired();
    let mut st_ok = MatrixChildState::new(Arc::clone(&clock));
    st_ok.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    st_ok.on_leader_poll.push_back(Some(Box::new(move || tx_ok.finish())));
    let mut m_ok = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_ok))),
        StreamSlots { stdin: None, stdout: Some(out_ok.into_slot()), stderr: None },
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(m_ok.try_wait(), Ok(Some(_))));

    let (tx_fail, out_fail) = ChildOutputStream::paired();
    let mut st_fail = MatrixChildState::new(Arc::clone(&clock));
    st_fail.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    st_fail.on_leader_poll.push_back(Some(Box::new(move || {
        tx_fail.fail(io::Error::other("post-exit-fail"));
    })));
    let mut m_fail = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_fail))),
        StreamSlots { stdin: None, stdout: Some(out_fail.into_slot()), stderr: None },
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(m_fail.try_wait(), Err(ProcessError::IoFailed(_))));

    let (tx_abort, out_abort) = ChildOutputStream::paired();
    let mut st_abort = MatrixChildState::new(Arc::clone(&clock));
    st_abort.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    st_abort.on_leader_poll.push_back(Some(Box::new(move || {
        tx_abort.fail(io::Error::other("post-exit-fail-2"));
    })));
    st_abort.group_kills.push_back(Err(io::Error::other("abort-err-post-exit")));
    let mut m_abort = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_abort))),
        StreamSlots { stdin: None, stdout: Some(out_abort.into_slot()), stderr: None },
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(m_abort.try_wait(), Err(ProcessError::IoFailed(_))));

    #[cfg_attr(not(unix), allow(unused_variables))]
    let (tx_dr, out_dr) = ChildOutputStream::paired();
    let mut st_dr = MatrixChildState::new(Arc::clone(&clock));
    st_dr.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    st_dr.group_kills.push_back(Err(io::Error::other("kill-while-draining")));
    st_dr.group_kills.push_back(Err(io::Error::other("reap-err-in-try-wait")));
    let mut m_dr = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_dr))),
        StreamSlots { stdin: None, stdout: Some(out_dr.into_slot()), stderr: None },
        Arc::clone(&clock),
        500,
    );
    assert_eq!(m_dr.try_wait(), Ok(None));
    assert_eq!(m_dr.try_wait(), Ok(None));
    assert!(m_dr.kill().is_err());
    let _ = clock.advance_millis(150);
    #[cfg(unix)]
    {
        assert_eq!(m_dr.try_wait(), Ok(None));
        assert!(tx_dr.send_bytes(more_than_a_pipe_holds()));
    }
    assert!(matches!(m_dr.try_wait(), Err(ProcessError::IoFailed(_))));

    let (_stdin_tx, stdin_rx) = mpsc::sync_channel::<io::Result<()>>(1);
    let mut st_stdin_pend = MatrixChildState::new(Arc::clone(&clock));
    st_stdin_pend.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    let mut m_stdin_pend = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_stdin_pend))),
        StreamSlots {
            stdin: Some(ChildStdinStream::pending(stdin_rx).into_slot()),
            stdout: None,
            stderr: None,
        },
        Arc::clone(&clock),
        500,
    );
    assert_eq!(m_stdin_pend.try_wait(), Ok(None));
    let _ = clock.advance_millis(150);
    assert!(matches!(m_stdin_pend.try_wait(), Err(ProcessError::IoFailed(_))));
}

#[test]
fn covers_managed_reaped_finalization_and_late_reap() {
    use std::io;
    use std::sync::{Arc, Mutex};

    use symbiote_runtime::ManualClock;

    use super::super::super::{LeaderPollStatus, StreamSlots};

    let clock = Arc::new(ManualClock::new());
    let mut st_reaped_ok = MatrixChildState::new(Arc::clone(&clock));
    st_reaped_ok.leader_polls.push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
    let mut m_reaped_ok = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_reaped_ok))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(m_reaped_ok.try_wait(), Ok(Some(_))));

    let mut st_reaped_err = MatrixChildState::new(Arc::clone(&clock));
    st_reaped_err.leader_polls.push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
    st_reaped_err.finalize_results.push_back(Err(io::Error::other("rmdir-ebusy")));
    st_reaped_err.finalize_results.push_back(Err(io::Error::other("rmdir-ebusy-2")));
    let mut m_reaped_err = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_reaped_err))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(m_reaped_err.try_wait(), Err(ProcessError::IoFailed(_))));
    assert!(matches!(m_reaped_err.kill(), Err(ProcessError::IoFailed(_))));

    let mut st_late_reap = MatrixChildState::new(Arc::clone(&clock));
    st_late_reap.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    st_late_reap.wait_exits.push_back((600, Ok(Some(ProcessExit::SUCCESS))));
    let mut m_late_reap = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_late_reap))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(m_late_reap.try_wait(), Err(ProcessError::TimedOut { .. })));
}

#[test]
fn covers_managed_reap_after_group_kill_matrix() {
    use std::io;
    use std::sync::{Arc, Mutex};

    use symbiote_runtime::ManualClock;

    use super::super::super::StreamSlots;

    let clock = Arc::new(ManualClock::new());
    let mut st_rv_fin = MatrixChildState::new(Arc::clone(&clock));
    st_rv_fin.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
    st_rv_fin.wait_exits.push_back((0, Ok(Some(ProcessExit::SUCCESS))));
    st_rv_fin.absent_probes.push_back(Ok(true));
    st_rv_fin.finalize_results.push_back(Err(io::Error::other("fin-fail")));
    let mut m_rv_fin = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_rv_fin))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(m_rv_fin.kill(), Err(ProcessError::IoFailed(_))));

    let mut st_nl_fin = MatrixChildState::new(Arc::clone(&clock));
    st_nl_fin.group_probes.push_back(Ok(GroupProbeStatus::NoLiveMembers));
    st_nl_fin.wait_exits.push_back((0, Ok(Some(ProcessExit::SUCCESS))));
    st_nl_fin.finalize_results.push_back(Err(io::Error::other("fin-nl-fail")));
    let mut m_nl_fin = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_nl_fin))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(m_nl_fin.kill(), Err(ProcessError::IoFailed(_))));

    let mut st_wait_err = MatrixChildState::new(Arc::clone(&clock));
    st_wait_err.group_probes.push_back(Ok(GroupProbeStatus::NoLiveMembers));
    st_wait_err.wait_exits.push_back((0, Err(io::Error::other("wait-fail"))));
    let mut m_wait_err = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_wait_err))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(m_wait_err.kill(), Err(ProcessError::IoFailed(_))));

    let mut st_reap_window = MatrixChildState::new(Arc::clone(&clock));
    st_reap_window.group_probes.push_back(Ok(GroupProbeStatus::NoLiveMembers));
    for _ in 0..55 {
        st_reap_window.wait_exits.push_back((0, Ok(None)));
    }
    let mut m_reap_window = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_reap_window))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(m_reap_window.kill(), Err(ProcessError::IoFailed(_))));

    let mut st_live_exh = MatrixChildState::new(Arc::clone(&clock));
    for _ in 0..55 {
        st_live_exh.group_probes.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
    }
    let mut m_live_exh = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_live_exh))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(m_live_exh.kill(), Err(ProcessError::IoFailed(_))));

    let mut st_rv_wait = MatrixChildState::new(Arc::clone(&clock));
    st_rv_wait.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
    st_rv_wait.wait_exits.push_back((0, Ok(None)));
    st_rv_wait.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
    st_rv_wait.wait_exits.push_back((0, Err(io::Error::other("rv-wait-err"))));
    let mut m_rv_wait = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_rv_wait))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(m_rv_wait.kill(), Err(ProcessError::IoFailed(_))));

    let mut st_abs_ok = MatrixChildState::new(Arc::clone(&clock));
    st_abs_ok.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
    st_abs_ok.wait_exits.push_back((0, Ok(Some(ProcessExit::SUCCESS))));
    st_abs_ok.absent_probes.push_back(Ok(false));
    st_abs_ok.absent_probes.push_back(Ok(true));
    let mut m_abs_ok = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_abs_ok))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert_eq!(m_abs_ok.kill(), Ok(()));

    let mut st_abs_err = MatrixChildState::new(Arc::clone(&clock));
    st_abs_err.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
    st_abs_err.wait_exits.push_back((0, Ok(Some(ProcessExit::SUCCESS))));
    st_abs_err.absent_probes.push_back(Err(io::Error::other("abs-err")));
    let mut m_abs_err = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_abs_err))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(m_abs_err.kill(), Err(ProcessError::IoFailed(_))));
}

#[test]
fn covers_managed_poll_stop_status_basic_and_orphan() {
    use std::io;
    use std::sync::{Arc, Mutex};

    use symbiote_runtime::ManualClock;

    use super::super::super::{LeaderPollStatus, ManagedLifecycle, ProcessStopStatus, StreamSlots};

    let clock = Arc::new(ManualClock::new());
    let mut st_basic = MatrixChildState::new(Arc::clone(&clock));
    st_basic.leader_polls.push_back((0, Err(io::Error::other("poll-err"))));
    st_basic.leader_polls.push_back((0, Ok(LeaderPollStatus::Running)));
    st_basic.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    st_basic.group_probes.push_back(Err(io::Error::other("gp-err")));
    st_basic.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    st_basic.group_probes.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
    st_basic.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    st_basic.group_probes.push_back(Ok(GroupProbeStatus::NoLiveMembers));
    st_basic.wait_exits.push_back((0, Ok(None)));
    st_basic.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    st_basic.group_probes.push_back(Ok(GroupProbeStatus::NoLiveMembers));
    st_basic.wait_exits.push_back((0, Err(io::Error::other("wait-err"))));
    st_basic.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    st_basic.group_probes.push_back(Ok(GroupProbeStatus::NoLiveMembers));
    st_basic.wait_exits.push_back((0, Ok(Some(ProcessExit::SUCCESS))));
    let mut m_basic = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_basic))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert_eq!(m_basic.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert_eq!(m_basic.poll_stop_status(), ProcessStopStatus::StillRunning);
    assert_eq!(m_basic.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert_eq!(m_basic.poll_stop_status(), ProcessStopStatus::StillRunning);
    assert_eq!(m_basic.poll_stop_status(), ProcessStopStatus::StillRunning);
    assert_eq!(m_basic.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert!(m_basic.poll_stop_status().is_confirmed());
    assert!(m_basic.poll_stop_status().is_confirmed());
    m_basic.lifecycle = ManagedLifecycle::OrphanAdopted;
    assert_eq!(m_basic.poll_stop_status(), ProcessStopStatus::Inconclusive);
}

#[test]
fn covers_managed_poll_stop_status_restricted_and_finalization() {
    use std::io;
    use std::sync::{Arc, Mutex};

    use symbiote_runtime::ManualClock;

    use super::super::super::{LeaderPollStatus, ProcessStopStatus, StreamSlots};

    let clock = Arc::new(ManualClock::new());
    let mut st_rv = MatrixChildState::new(Arc::clone(&clock));
    st_rv.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    st_rv.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    st_rv.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
    st_rv.group_kills.push_back(Ok(GroupKillOutcome::Signaled));
    st_rv.group_probes.push_back(Err(io::Error::other("enter-ragk")));
    st_rv.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    st_rv.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
    st_rv.wait_exits.push_back((0, Ok(None)));
    st_rv.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    st_rv.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
    st_rv.wait_exits.push_back((0, Err(io::Error::other("wait-rv"))));
    st_rv.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    st_rv.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
    st_rv.wait_exits.push_back((0, Ok(Some(ProcessExit::SUCCESS))));
    st_rv.absent_probes.push_back(Ok(false));
    st_rv.absent_probes.push_back(Ok(false));
    st_rv.absent_probes.push_back(Err(io::Error::other("abs-err")));
    st_rv.absent_probes.push_back(Ok(true));
    let mut m_rv = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_rv))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert_eq!(m_rv.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert!(m_rv.kill().is_err());
    assert_eq!(m_rv.poll_stop_status(), ProcessStopStatus::StillRunning);
    assert_eq!(m_rv.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert_eq!(m_rv.poll_stop_status(), ProcessStopStatus::StillRunning);
    assert_eq!(m_rv.poll_stop_status(), ProcessStopStatus::StillRunning);
    assert_eq!(m_rv.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert!(m_rv.poll_stop_status().is_confirmed());

    let mut st_dr_fin = MatrixChildState::new(Arc::clone(&clock));
    st_dr_fin.leader_polls.push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
    st_dr_fin.finalize_results.push_back(Err(io::Error::other("fin-pending")));
    st_dr_fin.finalize_results.push_back(Ok(()));
    let mut m_dr_fin = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_dr_fin))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert_eq!(m_dr_fin.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert!(m_dr_fin.poll_stop_status().is_confirmed());

    for immediate in [Ok(true), Err(io::Error::other("imm-err"))] {
        let mut st_imm = MatrixChildState::new(Arc::clone(&clock));
        st_imm.leader_polls.push_back((0, Ok(LeaderPollStatus::Running)));
        st_imm.group_kills.push_back(Ok(GroupKillOutcome::Signaled));
        st_imm.group_probes.push_back(Err(io::Error::other("enter-ragk")));
        st_imm.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
        st_imm.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
        st_imm.wait_exits.push_back((0, Ok(Some(ProcessExit::SUCCESS))));
        st_imm.absent_probes.push_back(immediate);
        let mut m_imm = make_managed(
            MatrixManagedChild(Arc::new(Mutex::new(st_imm))),
            StreamSlots::empty(),
            Arc::clone(&clock),
            500,
        );
        assert!(m_imm.kill().is_err());
        drop(m_imm.poll_stop_status());
    }
}

fn make_managed_after_group_kill(
    state: MatrixChildState,
    clock: std::sync::Arc<symbiote_runtime::ManualClock>,
) -> super::super::super::ManagedProcess<
    MatrixManagedChild,
    std::sync::Arc<symbiote_runtime::ManualClock>,
> {
    use std::sync::{Arc, Mutex};

    use super::super::super::{ChildReapState, ManagedLifecycle, StreamSlots};

    let mut managed = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(state))),
        StreamSlots::empty(),
        clock,
        500,
    );
    if let ManagedLifecycle::Active(active) = &mut managed.lifecycle {
        active.reap_state = ChildReapState::GroupKillSentUnreaped;
    }
    managed
}

#[test]
fn covers_managed_reaped_leader_poll_stop_status_matrix() {
    use std::io;
    use std::sync::{Arc, Mutex};

    use symbiote_runtime::ManualClock;

    use super::super::super::{
        ConfirmedTermination, LeaderPollStatus, ProcessStopStatus, StreamSlots,
        TerminationProofBasis,
    };

    let clock = Arc::new(ManualClock::new());

    // 1. Running -> LeaderPollStatus::Reaped -> LeaderReapedUnkilled probe matrix.
    let mut st_unkilled = MatrixChildState::new(Arc::clone(&clock));
    st_unkilled.leader_polls.push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
    st_unkilled.group_probes.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
    st_unkilled.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
    st_unkilled.group_probes.push_back(Err(io::Error::other("unkilled-probe-err")));
    st_unkilled.group_probes.push_back(Ok(GroupProbeStatus::NoLiveMembers));
    let mut m_unkilled = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_unkilled))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert_eq!(m_unkilled.poll_stop_status(), ProcessStopStatus::StillRunning);
    assert_eq!(m_unkilled.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert_eq!(m_unkilled.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert_eq!(
        m_unkilled.poll_stop_status().termination().map(ConfirmedTermination::basis),
        Some(TerminationProofBasis::LeaderAndGroupReaped)
    );

    // 2. RunningAfterGroupKill -> LeaderPollStatus::Reaped -> LeaderReapedAfterGroupKill
    //    probe matrix including probe error, RestrictedVisibility -> absent false,
    //    and kill() entry from LeaderReapedAwaitingGroup.
    let mut st_after_kill = MatrixChildState::new(Arc::clone(&clock));
    st_after_kill.leader_polls.push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::Signaled))));
    st_after_kill.group_probes.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
    st_after_kill.group_probes.push_back(Err(io::Error::other("after-kill-probe-err")));
    st_after_kill.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
    st_after_kill.absent_probes.push_back(Ok(false));
    st_after_kill.absent_probes.push_back(Ok(true));
    let mut m_after_kill = make_managed_after_group_kill(st_after_kill, Arc::clone(&clock));
    assert_eq!(m_after_kill.poll_stop_status(), ProcessStopStatus::StillRunning);
    assert_eq!(m_after_kill.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert_eq!(m_after_kill.poll_stop_status(), ProcessStopStatus::StillRunning);
    assert_eq!(m_after_kill.kill(), Ok(()));

    // 3. RunningAfterGroupKill + RestrictedVisibility immediate Ok(true) and Err(_).
    for (absent_res, expect_confirmed) in
        [(Ok(true), true), (Err(io::Error::other("absent-imm-err")), false)]
    {
        let mut st_imm = MatrixChildState::new(Arc::clone(&clock));
        st_imm.leader_polls.push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
        st_imm.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
        st_imm.absent_probes.push_back(absent_res);
        let mut m_imm = make_managed_after_group_kill(st_imm, Arc::clone(&clock));
        let status = m_imm.poll_stop_status();
        assert_eq!(status.is_confirmed(), expect_confirmed);
    }
}

#[test]
fn covers_managed_reaped_leader_try_wait_and_kill_matrix() {
    use std::io;
    use std::sync::{Arc, Mutex};

    use symbiote_runtime::ManualClock;

    use super::super::super::{
        ActiveChild, ChildReapState, LeaderPollStatus, ManagedLifecycle, ProcessStopStatus,
        StreamSlots,
    };

    let clock = Arc::new(ManualClock::new());

    // 1. RunningAfterGroupKill in try_wait: Running restores RunningAfterGroupKill,
    //    Reaped enters LeaderReapedAfterGroupKill, retries LiveMembersRemain,
    //    then transitions via RestrictedVisibility -> absent Ok(true).
    let mut st_ragk_reaped = MatrixChildState::new(Arc::clone(&clock));
    st_ragk_reaped.leader_polls.push_back((0, Ok(LeaderPollStatus::Running)));
    st_ragk_reaped.leader_polls.push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
    st_ragk_reaped.group_probes.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
    st_ragk_reaped.group_probes.push_back(Ok(GroupProbeStatus::RestrictedVisibility));
    st_ragk_reaped.absent_probes.push_back(Ok(true));
    let mut m_ragk_reaped = make_managed_after_group_kill(st_ragk_reaped, Arc::clone(&clock));
    assert_eq!(m_ragk_reaped.try_wait(), Ok(None));
    let _ = clock.advance_millis(30);
    assert!(matches!(m_ragk_reaped.try_wait(), Ok(Some(_))));

    // 2. reap_after_group_kill on LeaderReapedUnkilled: execute_group_kill Err and
    //    probe_group_stopped Err branches.
    let mut st_reap_errs = MatrixChildState::new(Arc::clone(&clock));
    st_reap_errs.leader_polls.push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
    st_reap_errs.group_kills.push_back(Err(io::Error::other("reaped-group-kill-err")));
    st_reap_errs.group_kills.push_back(Ok(GroupKillOutcome::Signaled));
    st_reap_errs.group_probes.push_back(Err(io::Error::other("reaped-group-probe-err")));
    let mut m_reap_errs = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_reap_errs))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(m_reap_errs.try_wait(), Err(ProcessError::IoFailed(_))));
    assert!(matches!(m_reap_errs.try_wait(), Err(ProcessError::IoFailed(_))));

    // 3. FullyReaped in try_wait (finalize Err then Ok) and try_abort_active (finalize Ok).
    let mut st_full_tw = MatrixChildState::new(Arc::clone(&clock));
    st_full_tw.leader_polls.push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
    st_full_tw.finalize_results.push_back(Err(io::Error::other("fin-poll-err")));
    st_full_tw.finalize_results.push_back(Err(io::Error::other("fin-try-wait-err")));
    st_full_tw.finalize_results.push_back(Ok(()));
    let mut m_full_tw = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_full_tw))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert_eq!(m_full_tw.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert!(matches!(
        m_full_tw.lifecycle,
        ManagedLifecycle::Active(ActiveChild {
            reap_state: ChildReapState::FullyReaped(ProcessExit::SUCCESS),
            ..
        })
    ));
    assert!(matches!(m_full_tw.try_wait(), Err(ProcessError::IoFailed(_))));
    assert!(matches!(m_full_tw.try_wait(), Ok(Some(_))));

    let mut st_full_kill = MatrixChildState::new(Arc::clone(&clock));
    st_full_kill.leader_polls.push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
    st_full_kill.finalize_results.push_back(Err(io::Error::other("fin-poll-err-2")));
    st_full_kill.finalize_results.push_back(Ok(()));
    let mut m_full_kill = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_full_kill))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert_eq!(m_full_kill.poll_stop_status(), ProcessStopStatus::Inconclusive);
    assert_eq!(m_full_kill.kill(), Ok(()));

    // 4. Post-exit group stop confirmation returning Ok(None) across polls then confirming.
    let mut st_post_exit = MatrixChildState::new(Arc::clone(&clock));
    st_post_exit.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    for _ in 0..BOUNDED_REAP_ATTEMPTS {
        st_post_exit.group_probes.push_back(Ok(GroupProbeStatus::LiveMembersRemain));
    }
    st_post_exit.group_probes.push_back(Ok(GroupProbeStatus::NoLiveMembers));
    let mut m_post_exit = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_post_exit))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        50_000,
    );
    assert_eq!(m_post_exit.try_wait(), Ok(None));
    assert!(m_post_exit.is_awaiting_post_exit_confirmation());
    assert!(matches!(m_post_exit.try_wait(), Ok(Some(_))));
}

#[test]
fn covers_confirm_managed_abort_and_drive_managed_to_completion_matrix() {
    use std::io;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use symbiote_runtime::ManualClock;

    use super::super::super::{
        LeaderPollStatus, ManagedLifecycle, StreamSlots, confirm_managed_abort,
        drive_managed_to_completion,
    };

    let clock = Arc::new(ManualClock::new());
    let mut m_inactive = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(MatrixChildState::new(Arc::clone(&clock))))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    m_inactive.lifecycle = ManagedLifecycle::OrphanAdopted;
    assert_eq!(confirm_managed_abort(&mut m_inactive, None), Ok(()));

    let mut st_confirm_poll = MatrixChildState::new(Arc::clone(&clock));
    st_confirm_poll.group_kills.push_back(Err(io::Error::other("eperm")));
    st_confirm_poll.leader_polls.push_back((0, Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))));
    let mut m_confirm_poll = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_confirm_poll))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert_eq!(confirm_managed_abort(&mut m_confirm_poll, None), Ok(()));

    let mut st_yield = MatrixChildState::new(Arc::clone(&clock));
    for _ in 0..10 {
        st_yield.leader_polls.push_back((0, Ok(LeaderPollStatus::Running)));
    }
    st_yield.leader_polls.push_back((0, Ok(LeaderPollStatus::ExitedUnreaped)));
    let mut m_yield = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_yield))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(drive_managed_to_completion(&mut m_yield, None), Ok(Some(_))));

    let mut st_io = MatrixChildState::new(Arc::clone(&clock));
    st_io.leader_polls.push_back((0, Err(io::Error::other("poll-io"))));
    let mut m_io = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_io))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(drive_managed_to_completion(&mut m_io, None), Err(ProcessError::IoFailed(_))));

    let mut st_timeout = MatrixChildState::new(Arc::clone(&clock));
    st_timeout.leader_polls.push_back((600, Err(io::Error::other("poll-io-late"))));
    let mut m_timeout = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_timeout))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(
        drive_managed_to_completion(&mut m_timeout, None),
        Err(ProcessError::TimedOut { .. })
    ));
    assert!(matches!(
        drive_managed_to_completion(&mut m_timeout, None),
        Err(ProcessError::IoFailed(_))
    ));

    let mut m_cancel_ok = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(MatrixChildState::new(Arc::clone(&clock))))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert_eq!(
        drive_managed_to_completion(&mut m_cancel_ok, Some(&AtomicBool::new(true))),
        Ok(None)
    );

    let mut st_cancel_err = MatrixChildState::new(Arc::clone(&clock));
    for _ in 0..25 {
        st_cancel_err.group_kills.push_back(Err(io::Error::other("eperm")));
        st_cancel_err.leader_polls.push_back((0, Ok(LeaderPollStatus::Running)));
    }
    let mut m_cancel_err = make_managed(
        MatrixManagedChild(Arc::new(Mutex::new(st_cancel_err))),
        StreamSlots::empty(),
        Arc::clone(&clock),
        500,
    );
    assert!(matches!(
        drive_managed_to_completion(&mut m_cancel_err, Some(&AtomicBool::new(true))),
        Err(ProcessError::UnconfirmedTermination(_))
    ));
}

#[test]
fn post_exit_reap_separates_leader_not_reaped_failed_kill_exhaustion_and_stream_overflow() {
    use std::io;
    use std::sync::atomic::AtomicUsize;

    use symbiote_runtime::ManualClock;

    use super::super::super::{
        ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
        POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
    };

    // 1. Group confirmed empty, but leader never reaps -> immediate LeaderNotReaped IoFailed.
    let mut managed_unreaped_leader = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(FakeManagedChild::new(
            vec![Ok(LeaderPollStatus::ExitedUnreaped)],
            vec![],
            vec![Ok(())],
            Arc::new(AtomicUsize::new(0)),
        ))),
        streams: StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::ready_ok(b"answer".to_vec())),
            stderr: None,
        },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert!(matches!(
        managed_unreaped_leader.try_wait(),
        Err(ProcessError::IoFailed(ref detail)) if detail.contains("bounded reap window")
    ));

    // 2. Refused group kill after natural leader exit -> immediate IoFailed, not Confirming.
    let mut managed_refused = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(FakeManagedChild::new(
            vec![Ok(LeaderPollStatus::ExitedUnreaped)],
            vec![Ok(Some(ProcessExit::SUCCESS))],
            vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "refused"))],
            Arc::new(AtomicUsize::new(0)),
        ))),
        streams: StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::ready_ok(b"answer".to_vec())),
            stderr: None,
        },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert!(matches!(
        managed_refused.try_wait(),
        Err(ProcessError::IoFailed(ref detail)) if detail.contains("refused")
    ));
    assert!(
        managed_refused
            .lifecycle
            .as_active()
            .is_some_and(|a| !a.post_exit_group_reap.is_confirming())
    );
}

#[test]
fn sync_drive_handles_post_exit_exhaustion_and_stream_overflow_cleanly() {
    use std::io;
    use std::sync::atomic::AtomicUsize;

    use symbiote_runtime::ManualClock;

    use super::super::super::{
        ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
        POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots, drive_managed_to_completion_uncancellable,
    };

    // Synchronous drive_managed_to_completion_uncancellable returns UnconfirmedTermination
    // when bounded post-exit confirmation exhausts before deadline, keeping handle active.
    let mut managed_exhausted = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(
            FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Ok(Some(ProcessExit::SUCCESS))],
                vec![],
                Arc::new(AtomicUsize::new(0)),
            )
            .with_group_checks(
                (0..BOUNDED_REAP_ATTEMPTS * 20)
                    .map(|_| Ok(GroupProbeStatus::LiveMembersRemain))
                    .collect(),
            ),
        )),
        streams: StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::ready_ok(b"never-released".to_vec())),
            stderr: None,
        },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(600_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert!(matches!(
        drive_managed_to_completion_uncancellable(&mut managed_exhausted),
        Err(ProcessError::UnconfirmedTermination(_))
    ));
    assert!(managed_exhausted.is_active());
    assert!(!managed_exhausted.is_awaiting_post_exit_confirmation());

    // 4. Stream output limit error with slow descendant on first abort returns exact byte-limit
    //    error (never bogus "cleanup failed") once follow-up cleanup ends the group.
    let mut overflow_checks: Vec<io::Result<GroupProbeStatus>> =
        (0..BOUNDED_REAP_ATTEMPTS + 5).map(|_| Ok(GroupProbeStatus::LiveMembersRemain)).collect();
    overflow_checks.push(Ok(GroupProbeStatus::NoLiveMembers));
    let mut managed_overflow = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(
            FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::Running)],
                vec![Ok(Some(ProcessExit::Signaled))],
                vec![Ok(()), Ok(())],
                Arc::new(AtomicUsize::new(0)),
            )
            .with_group_checks(overflow_checks),
        )),
        streams: StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::ready_err(
                "process output stream exceeded 4194304 byte limit".to_owned(),
            )),
            stderr: None,
        },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert_eq!(
        drive_managed_to_completion_uncancellable(&mut managed_overflow),
        Err(ProcessError::IoFailed("process output stream exceeded 4194304 byte limit".to_owned()))
    );
    assert!(!managed_overflow.is_active());
}

#[test]
fn post_exit_exhaustion_discards_output_and_attempt_49_group_stop_grants_reap_window() {
    use std::io;
    use std::sync::atomic::AtomicUsize;

    use symbiote_runtime::ManualClock;

    use super::super::super::{
        ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
        POST_EXIT_STREAM_DRAIN_GRACE_MS, ProcessStopStatus, StreamSlots,
        drive_managed_to_completion_uncancellable,
    };

    // Once post-exit confirmation exhausts and fails closed, a later stop confirmation
    // MUST return ConfirmedStopped (never ConfirmedWithOutput resurrecting discarded output).
    let mut exhausted_then_stops_checks: Vec<io::Result<GroupProbeStatus>> =
        (0..BOUNDED_REAP_ATTEMPTS * 17).map(|_| Ok(GroupProbeStatus::LiveMembersRemain)).collect();
    exhausted_then_stops_checks.push(Ok(GroupProbeStatus::NoLiveMembers));
    let mut managed_exhausted_then_stops = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(
            FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped), Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Ok(Some(ProcessExit::SUCCESS))],
                vec![],
                Arc::new(AtomicUsize::new(0)),
            )
            .with_group_checks(exhausted_then_stops_checks),
        )),
        streams: StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::ready_ok(b"never-resurrected".to_vec())),
            stderr: None,
        },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(600_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert!(matches!(
        drive_managed_to_completion_uncancellable(&mut managed_exhausted_then_stops),
        Err(ProcessError::UnconfirmedTermination(_))
    ));
    assert!(!managed_exhausted_then_stops.is_awaiting_post_exit_confirmation());
    assert!(matches!(
        managed_exhausted_then_stops.poll_stop_status(),
        ProcessStopStatus::ConfirmedStopped(_)
    ));

    // Group stop confirmed on the very last probe attempt (attempt 49) still grants
    // leader reaping its own bounded window so a delayed waitpid preserves the answer.
    let mut late_group_checks: Vec<io::Result<GroupProbeStatus>> =
        (0..BOUNDED_REAP_ATTEMPTS - 1).map(|_| Ok(GroupProbeStatus::LiveMembersRemain)).collect();
    late_group_checks.push(Ok(GroupProbeStatus::NoLiveMembers));
    let mut managed_late_reap = ManagedProcess {
        lifecycle: ManagedLifecycle::Active(ActiveChild::running(
            FakeManagedChild::new(
                vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                vec![Ok(None), Ok(None), Ok(Some(ProcessExit::SUCCESS))],
                vec![Ok(())],
                Arc::new(AtomicUsize::new(0)),
            )
            .with_group_checks(late_group_checks),
        )),
        streams: StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::ready_ok(b"preserved-after-attempt-49".to_vec())),
            stderr: None,
        },
        clock: ManualClock::new(),
        deadline: MonotonicInstant::from_millis(60_000),
        timeout: CliTimeoutSecs::DEFAULT,
        post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
        leader_probe_interval_ms: 0,
        last_leader_probe: None,
    };
    assert_eq!(
        managed_late_reap.try_wait(),
        Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "preserved-after-attempt-49", "")))
    );
}
