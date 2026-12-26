//! The thread that writes the input of a child ends with its stream, also if nobody reads.

#![cfg(unix)]
#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr as _;
use std::collections::VecDeque;
use std::io;
use std::time::{Duration, Instant};

use symbiote_adapter_cli::{
    ChildEnvPolicy, CommandArgs, CommandSpec, CommandStdin, GroupKillOutcome, GroupProbeStatus,
    LeaderPollStatus, ManagedChildPort, OsProcessControl, ProcessControlPort as _, ProcessExit,
    ProgramName,
};

use self::real_child::{Child, LIMIT};

#[allow(dead_code, reason = "this test needs only its folder")]
#[path = "real_child.rs"]
mod real_child;

/// No pipe holds that much.
const BYTES: usize = 1_024 * 1_024;

/// A child that the test ends. Its group is killed only while its leader isn't reaped, so the
/// group id can't belong to another group then. After the reap it gets no signal any more.
struct Ended<C: ManagedChildPort> {
    child: C,
    reaped: bool,
    done: bool,
}

impl<C: ManagedChildPort> Ended<C> {
    const fn new(child: C) -> Self {
        Self { child, reaped: false, done: false }
    }

    /// Kill the group, and the child alone unless the group got the signal. Then return whether,
    /// within one limit, the child was reaped and nothing of its group is left.
    fn end(&mut self) -> bool {
        let started = Instant::now();
        let in_time = || started.elapsed() < LIMIT;
        if !self.reaped {
            if !matches!(self.child.kill_process_group(), Ok(GroupKillOutcome::Signaled)) {
                let _killed = self.child.kill_direct_child();
            }
            while !self.reaped {
                match self.child.try_wait_exit() {
                    Ok(Some(_)) => self.reaped = true,
                    Ok(None) if in_time() => std::thread::sleep(Duration::from_millis(1)),
                    Ok(None) | Err(_) => return false,
                }
            }
        }
        while in_time() {
            match self.child.probe_reaped_group_absent() {
                Ok(true) if in_time() => {
                    self.done = true;
                    return true;
                }
                Ok(false) => std::thread::sleep(Duration::from_millis(1)),
                Ok(true) | Err(_) => return false,
            }
        }
        false
    }
}

/// When an assert fails, the child is ended too, but nobody checks that. After a good end there is
/// nothing left to do.
impl<C: ManagedChildPort> Drop for Ended<C> {
    fn drop(&mut self) {
        if !self.done {
            let _ended = self.end();
        }
    }
}

/// Counts the signals, and answers the questions after the reap from a script.
#[derive(Default)]
struct Scripted {
    group_kill: Option<GroupKillOutcome>,
    group_kills: usize,
    direct_kills: usize,
    absent: VecDeque<io::Result<bool>>,
}

impl ManagedChildPort for &mut Scripted {
    fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
        Ok(LeaderPollStatus::Running)
    }

    fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
        Ok(Some(ProcessExit::SUCCESS))
    }

    fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
        self.group_kills += 1;
        Ok(self.group_kill.unwrap_or(GroupKillOutcome::Signaled))
    }

    fn kill_direct_child(&mut self) -> io::Result<()> {
        self.direct_kills += 1;
        Ok(())
    }

    fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
        Ok(GroupProbeStatus::NoLiveMembers)
    }

    fn probe_reaped_group_absent(&mut self) -> io::Result<bool> {
        self.absent.pop_front().unwrap_or(Ok(true))
    }
}

/// One signal for the group, also when the guard is dropped after the end, and also when the
/// group couldn't be seen to be gone.
#[test]
fn guard_signals_the_group_once() {
    for (absent, ends) in [(Ok(true), true), (Err(io::Error::other("no answer")), false)] {
        let mut child = Scripted { absent: VecDeque::from([absent]), ..Scripted::default() };
        let mut guard = Ended::new(&mut child);
        assert_eq!(guard.end(), ends);
        drop(guard);
        assert_eq!((child.group_kills, child.direct_kills), (1, 0));
    }
}

/// A group that may not get the signal leaves the child to be killed alone.
#[test]
fn guard_kills_the_child_when_the_group_refuses() {
    let mut child =
        Scripted { group_kill: Some(GroupKillOutcome::PermissionDenied), ..Scripted::default() };
    assert!(Ended::new(&mut child).end());
    assert_eq!((child.group_kills, child.direct_kills), (1, 1));
}

/// The child reads its input only after the stream was dropped, or not.
#[test]
fn child_gets_its_whole_input_unless_the_stream_is_dropped() {
    let checked = (|| -> Option<()> {
        for is_dropped in [false, true] {
            let folder = Child::new()?;
            let go = folder.pid_file().with_file_name("go");
            let count = folder.pid_file().with_file_name("count");
            // It reads only after it saw `go`. Without `go` it ends after about 30 s, without
            // reading and with status 3, so a stall of the test can't pass for input that was cut
            // off. The shell becomes `wc`, so no process of the group is left when it is ended.
            // A descendant that is killed with it would be given to `launchd`, and until that
            // reaps it, macOS answers a signal to the group with "not permitted". That answer
            // proves nothing, so the end would fail, and how long it lasts depends on the load.
            let script = "i=0; until [ -e \"$1\" ]; do [ $i -ge 3000 ] && exit 3; \
                          /bin/sleep 0.01; i=$((i+1)); done; exec wc -c > \"$2\"";
            let args = ["-c", script, "sh", go.to_str()?, count.to_str()?];
            let spec = CommandSpec {
                program: ProgramName::from_str("/bin/sh").ok()?,
                args: CommandArgs::try_new(args.map(str::to_owned).to_vec()).ok()?,
                stdin: CommandStdin::from_str(&"x".repeat(BYTES)).ok()?,
                working_dir: None,
            };
            let mut control = OsProcessControl::new();
            let mut child =
                Ended::new(control.spawn_child(&spec, &ChildEnvPolicy::default()).ok()?);
            let mut stream = control.start_stdin(&mut child.child, &spec.stdin).ok()?;
            assert!(stream.is_some());
            if is_dropped {
                drop(stream.take());
            }
            std::fs::write(&go, "").ok()?;
            let started = Instant::now();
            let counted = || std::fs::metadata(&count).is_ok_and(|m| m.len() > 0);
            while started.elapsed() < LIMIT && !counted() {
                std::thread::sleep(Duration::from_millis(1));
            }
            // A child that got no time, or a shell that gave up without `go`, is a timeout here,
            // not a count.
            assert!(counted(), "timed out: no count after {LIMIT:?}");
            assert!(child.end(), "the child or its group is still there");
            let read: usize = std::fs::read_to_string(&count).ok()?.trim().parse().ok()?;
            assert_eq!(read < BYTES, is_dropped, "{read} bytes were read");
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// On Unix the leader is never said to be reaped. So only the guard itself can know that it was,
/// and no signal may follow then.
#[test]
fn reaped_leader_is_never_said_to_be_reaped() {
    let checked = (|| -> Option<()> {
        let spec = CommandSpec {
            program: ProgramName::from_str("/bin/sh").ok()?,
            args: CommandArgs::try_new(vec!["-c".to_owned(), ":".to_owned()]).ok()?,
            stdin: CommandStdin::empty(),
            working_dir: None,
        };
        let mut control = OsProcessControl::new();
        let mut child = Ended::new(control.spawn_child(&spec, &ChildEnvPolicy::default()).ok()?);
        assert!(child.end(), "the child or its group is still there");
        let state = child.child.poll_leader_state();
        assert!(!matches!(state, Ok(LeaderPollStatus::Reaped(_))), "{state:?}");
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
