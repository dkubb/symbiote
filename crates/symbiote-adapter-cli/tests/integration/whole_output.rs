//! The output of a child counts as an answer only if all of it was read.

#![cfg(unix)]
#![forbid(unsafe_code)]
#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr as _;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use symbiote_adapter_cli::{
    ChildEnvPolicy, ChildOutputSender, ChildOutputStream, ChildStdinStream, CommandArgs,
    CommandSpec, CommandStdin, GroupKillOutcome, GroupProbeStatus, LeaderPollStatus,
    ManagedChildPort, ProcessControlPort, ProcessError, ProcessExit, ProcessRunner as _,
    ProcessSpawner as _, ProcessStopStatus, ProgramName, SpawnedProcess as _, StdProcessRunner,
    StdSpawnedProcess,
};
use symbiote_runtime::ManualClock;

use self::real_child::{Child, LIMIT, PROVES_NOTHING_AFTER};

#[path = "real_child.rs"]
mod real_child;

/// The time that the output gets after the exit of the leader.
const GRACE_MS: u64 = 750;

/// The time limit of a run, 300 s unless it is set.
const RUN_LIMIT_MS: u64 = 300_000;

/// The whole answer of a child.
const WHOLE: &str = "Delete nothing but the old logs";

/// The most that a reader may pass on after the time for the output was seen to be over: 1 MiB
/// that a pipe holds, and one piece of 8 KiB that the reader read but didn't pass on yet. It is
/// written here, not taken from the code, so that a wrong limit there fails.
const PIPE_HOLDS: usize = 1_056_768;

/// More output than any pipe holds.
fn more_than_a_pipe_holds() -> Vec<u8> {
    vec![b'.'; PIPE_HOLDS + 1]
}

fn spec(program: &str, args: Vec<String>) -> Option<CommandSpec> {
    Some(CommandSpec {
        program: ProgramName::from_str(program).ok()?,
        args: CommandArgs::try_new(args).ok()?,
        stdin: CommandStdin::empty(),
        working_dir: None,
    })
}

/// It writes more than a pipe holds, and leaves a descendant that keeps the pipe open.
#[test]
fn whole_output_counts_though_a_descendant_holds_the_pipe() {
    let checked = (|| -> Option<()> {
        let mut descendant = Child::new()?;
        let script = "\"$2\" 60 & echo $! > \"$1\"; head -c 300000 /dev/zero | tr '\\0' x";
        let args = vec![
            "-c".to_owned(),
            script.to_owned(),
            "sh".to_owned(),
            descendant.pid_file().to_str()?.to_owned(),
            descendant.sleep().to_str()?.to_owned(),
        ];
        let spawned = Instant::now();
        let mut handle = StdProcessRunner::new().spawn(&spec("/bin/sh", args)?).ok()?;
        assert!(descendant.wait_for_pid());
        // From here on it holds the pipe, until the handle ends the group.
        while !descendant.sleeps() {
            assert!(spawned.elapsed() < LIMIT, "state {:?}", descendant.state());
        }
        let output = loop {
            assert!(spawned.elapsed() < LIMIT, "no end");
            match handle.try_wait() {
                Ok(Some(output)) => break output,
                polled => assert_eq!(polled, Ok(None)),
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(output.exit, ProcessExit::SUCCESS);
        assert_eq!(output.stdout.len(), 300_000);
        assert!(output.stdout.bytes().all(|byte| byte == b'x'));
        assert!(spawned.elapsed() < PROVES_NOTHING_AFTER);
        // It was ended with its group.
        let ended = Instant::now();
        // Only a process that has ended is left, if nobody reaps it.
        while !descendant.is_gone()
            && !descendant.state().is_some_and(|state| state.starts_with('Z'))
        {
            assert!(ended.elapsed() < LIMIT, "state {:?}", descendant.state());
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// The first part of "Delete nothing but the old logs".
const PART: &str = "Delete nothing";

/// A leader that has written everything and exited with 0.
struct Exited {
    /// How often a look at its group still finds a descendant.
    looks_until_gone: usize,
}

impl ManagedChildPort for Exited {
    fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
        Ok(LeaderPollStatus::ExitedUnreaped)
    }

    fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
        Ok(Some(ProcessExit::SUCCESS))
    }

    fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
        Ok(GroupKillOutcome::Signaled)
    }

    fn kill_direct_child(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
        if self.looks_until_gone == 0 {
            return Ok(GroupProbeStatus::NoLiveMembers);
        }
        self.looks_until_gone -= 1;
        Ok(GroupProbeStatus::LiveMembersRemain)
    }
}

/// Gives each stream to the one child that it starts.
struct Streams {
    looks_until_gone: usize,
    stdout: Option<ChildOutputStream>,
    stderr: Option<ChildOutputStream>,
}

impl ProcessControlPort for Streams {
    type Child = Exited;

    fn spawn_child(&mut self, _: &CommandSpec, _: &ChildEnvPolicy) -> io::Result<Exited> {
        Ok(Exited { looks_until_gone: self.looks_until_gone })
    }

    fn start_stdin(
        &mut self,
        _: &mut Exited,
        _: &CommandStdin,
    ) -> io::Result<Option<ChildStdinStream>> {
        Ok(None)
    }

    fn start_stdout(&mut self, _: &mut Exited) -> io::Result<Option<ChildOutputStream>> {
        Ok(self.stdout.take())
    }

    fn start_stderr(&mut self, _: &mut Exited) -> io::Result<Option<ChildOutputStream>> {
        Ok(self.stderr.take())
    }
}

type Ended = Result<Option<String>, ProcessError>;

fn stdout_of(end: Result<Option<symbiote_adapter_cli::ProcessOutput>, ProcessError>) -> Ended {
    end.map(|output| output.map(|output| output.stdout))
}

/// Run a child whose `stream` was read only in part. When the time for the output is over, the
/// run is polled, then `then` runs, and the run is polled again. Returns both ends.
fn end_with_starved(
    stream: &str,
    then: impl FnOnce(&ChildOutputSender, &ManualClock),
) -> Option<(Ended, Ended)> {
    // The reader has passed on one part. Then it gets no time.
    let (reader, starved) = ChildOutputStream::paired();
    assert!(reader.send_bytes(PART.as_bytes().to_vec()));
    let other = ChildOutputStream::ready(b"other".to_vec());
    let streams = if stream == "stdout" {
        Streams { looks_until_gone: 0, stdout: Some(starved), stderr: Some(other) }
    } else {
        Streams { looks_until_gone: 0, stdout: Some(other), stderr: Some(starved) }
    };
    let clock = Arc::new(ManualClock::new());
    let mut runner = StdProcessRunner::with_clock_and_control(Arc::clone(&clock), streams);
    let mut handle = runner.spawn(&spec("cli", Vec::new())?).ok()?;
    let since = Instant::now();
    let arrived = u64::try_from(PART.len() + "other".len()).ok()?;
    while handle.observed_output_bytes() < arrived {
        assert!(since.elapsed() < LIMIT, "the first part did not come");
        assert_eq!(handle.try_wait(), Ok(None));
        std::thread::sleep(Duration::from_millis(1));
    }
    let _ = clock.advance_millis(GRACE_MS - 1);
    assert_eq!(handle.try_wait(), Ok(None));
    let _ = clock.advance_millis(1);
    let first = stdout_of(handle.try_wait());
    then(&reader, &clock);
    let second = stdout_of(handle.try_wait());
    drop(reader);
    Some((first, second))
}

/// The reader had time after the time was over, and the output kept coming.
#[test]
fn part_that_a_starved_reader_has_passed_on_is_no_answer() {
    let end = end_with_starved("stdout", |reader, _| {
        assert!(reader.send_bytes(more_than_a_pipe_holds()));
    });
    let (first, second) = end.expect("a run");
    assert_eq!(first, Ok(None));
    assert!(matches!(second, Err(ProcessError::IncompleteOutput(_))), "{second:?}");
}

/// The reader got no time at all, so the run ends at its time limit.
#[test]
fn part_whose_reader_gets_no_time_ends_at_the_time_limit() {
    let end = end_with_starved("stdout", |_, clock| {
        let _ = clock.advance_millis(RUN_LIMIT_MS);
    });
    let (first, second) = end.expect("a run");
    assert_eq!(first, Ok(None));
    assert!(matches!(second, Err(ProcessError::TimedOut { .. })), "{second:?}");
}

#[test]
fn answer_counts_though_stderr_is_cut_off() {
    let end = end_with_starved("stderr", |_, _| {});
    assert_eq!(end.map(|(first, _)| first), Some(Ok(Some("other".to_owned()))));
}

type Run = StdSpawnedProcess<Arc<ManualClock>, Exited>;

/// A run whose stdout comes from `stdout`, after the exit of its leader was seen.
fn exited_with(stdout: ChildOutputStream) -> Option<(Run, Arc<ManualClock>)> {
    let streams = Streams { looks_until_gone: 0, stdout: Some(stdout), stderr: None };
    let clock = Arc::new(ManualClock::new());
    let mut runner = StdProcessRunner::with_clock_and_control(Arc::clone(&clock), streams);
    let mut handle = runner.spawn(&spec("cli", Vec::new())?).ok()?;
    assert_eq!(handle.try_wait(), Ok(None));
    Some((handle, clock))
}

/// The whole process stops after the exit was seen, while all of the answer is still in the pipe.
/// The runner gets time first, then the reader.
#[test]
fn whole_answer_that_was_not_read_before_a_pause_counts() {
    let (reader, stdout) = ChildOutputStream::paired();
    assert!(reader.send_bytes(WHOLE.as_bytes().to_vec()));
    let (mut handle, clock) = exited_with(stdout).expect("a run");
    let _ = clock.advance_millis(GRACE_MS + 50);
    assert_eq!(handle.try_wait(), Ok(None));
    assert!(reader.leader_output_was_read());
    assert_eq!(stdout_of(handle.try_wait()), Ok(Some(WHOLE.to_owned())));
}

/// The process stops after the reader passed on one part of the answer.
#[test]
fn answer_whose_rest_comes_after_a_pause_counts() {
    let (reader, stdout) = ChildOutputStream::paired();
    let (part, rest) = WHOLE.split_at(6);
    assert!(reader.send_bytes(part.as_bytes().to_vec()));
    let (mut handle, clock) = exited_with(stdout).expect("a run");
    let _ = clock.advance_millis(GRACE_MS + 50);
    assert_eq!(handle.try_wait(), Ok(None));
    assert!(reader.send_bytes(rest.as_bytes().to_vec()));
    reader.finish();
    assert_eq!(stdout_of(handle.try_wait()), Ok(Some(WHOLE.to_owned())));
}

/// The process stops again and again, and the reader passes on one word each time.
#[test]
fn answer_that_comes_over_many_pauses_counts() {
    let (reader, stdout) = ChildOutputStream::paired();
    let (mut handle, clock) = exited_with(stdout).expect("a run");
    for word in WHOLE.split_inclusive(' ') {
        let _ = clock.advance_millis(GRACE_MS + 50);
        assert_eq!(handle.try_wait(), Ok(None));
        assert!(reader.send_bytes(word.as_bytes().to_vec()));
    }
    assert!(reader.leader_output_was_read());
    assert_eq!(stdout_of(handle.try_wait()), Ok(Some(WHOLE.to_owned())));
}

/// What came before the time was over doesn't count. After it, the reader may pass on as much as a
/// pipe holds, over many polls, and the run still waits. One byte more decides.
#[test]
fn reader_may_pass_on_what_a_pipe_holds_after_the_time() {
    let (reader, stdout) = ChildOutputStream::paired();
    assert!(reader.send_bytes(vec![b'a'; 300_000]));
    let (mut handle, clock) = exited_with(stdout).expect("a run");
    let _ = clock.advance_millis(GRACE_MS + 50);
    assert_eq!(handle.try_wait(), Ok(None));
    for piece in [400_000, 400_000, PIPE_HOLDS - 800_000] {
        assert!(reader.send_bytes(vec![b'.'; piece]));
        assert_eq!(handle.try_wait(), Ok(None));
    }
    assert!(reader.send_bytes(b".".to_vec()));
    let end = handle.try_wait();
    assert!(matches!(end, Err(ProcessError::IncompleteOutput(_))), "{end:?}");
}

/// How a stream ends after the output kept coming.
#[derive(Clone, Copy, Debug)]
enum Then {
    Mark,
    End,
}

/// The output kept coming after the time, and then the reader marks or ends the stream. All of it
/// is there before the next poll, and that poll still finds the output incomplete. With a kill
/// first, nothing of the output is kept.
fn kept_coming_and_then(then: Then, killed: bool) -> Option<()> {
    let (reader, stdout) = ChildOutputStream::paired();
    let (mut handle, clock) = exited_with(stdout)?;
    let _ = clock.advance_millis(GRACE_MS + 50);
    assert_eq!(handle.try_wait(), Ok(None));
    assert!(reader.send_bytes(more_than_a_pipe_holds()));
    match then {
        Then::Mark => assert!(reader.leader_output_was_read()),
        Then::End => reader.finish(),
    }
    if killed {
        assert_eq!(handle.kill(), Ok(()));
        let status = handle.poll_stop_status();
        assert!(matches!(status, ProcessStopStatus::ConfirmedStopped(_)), "{then:?}: {status:?}");
    } else {
        let end = handle.try_wait();
        let incomplete = matches!(end, Err(ProcessError::IncompleteOutput(_)));
        assert!(incomplete, "{then:?}: {:?}", stdout_of(end).map(|out| out.map(|o| o.len())));
    }
    Some(())
}

#[test]
fn mark_after_the_output_kept_coming_comes_too_late() {
    assert_eq!(kept_coming_and_then(Then::Mark, false), Some(()));
    assert_eq!(kept_coming_and_then(Then::Mark, true), Some(()));
}

#[test]
fn end_after_the_output_kept_coming_comes_too_late() {
    assert_eq!(kept_coming_and_then(Then::End, false), Some(()));
    assert_eq!(kept_coming_and_then(Then::End, true), Some(()));
}

/// A reader that ends without the mark ends the wait at once, long before the time limit.
#[test]
fn reader_that_ends_without_the_mark_ends_the_wait() {
    let (reader, stdout) = ChildOutputStream::paired();
    assert!(reader.send_bytes(PART.as_bytes().to_vec()));
    let (mut handle, clock) = exited_with(stdout).expect("a run");
    let _ = clock.advance_millis(GRACE_MS + 50);
    assert_eq!(handle.try_wait(), Ok(None));
    drop(reader);
    let end = handle.try_wait();
    assert!(matches!(end, Err(ProcessError::IoFailed(_))), "{end:?}");
}

/// The mark speaks only for the leader. What a descendant writes after it still counts until the
/// time is over, but nobody knows whether that part is complete.
#[test]
fn output_of_a_descendant_after_the_mark_counts_until_the_time_is_over() {
    let checked = (|| -> Option<()> {
        let (sender, stdout) = ChildOutputStream::paired();
        let streams = Streams { looks_until_gone: 0, stdout: Some(stdout), stderr: None };
        let clock = Arc::new(ManualClock::new());
        let mut runner = StdProcessRunner::with_clock_and_control(Arc::clone(&clock), streams);
        let mut handle = runner.spawn(&spec("cli", Vec::new())?).ok()?;
        assert!(sender.send_bytes(b"leader".to_vec()));
        assert!(sender.leader_output_was_read());
        // The mark doesn't end the wait.
        assert_eq!(handle.try_wait(), Ok(None));
        assert!(sender.send_bytes(b", descendant".to_vec()));
        let _ = clock.advance_millis(GRACE_MS - 1);
        assert_eq!(handle.try_wait(), Ok(None));
        let _ = clock.advance_millis(1);
        let output = handle.try_wait().ok()??;
        assert_eq!(output.stdout, "leader, descendant");
        // The stream was open all the time.
        drop(sender);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

/// More looks than one attempt to end the group makes, and less than all attempts of a run make.
const LOOKS_OF_A_BUSY_MACHINE: usize = 60;

/// A leader that has ended with its whole answer, and whose killed descendant takes long to go.
fn slow_to_go() -> Streams {
    let stdout = ChildOutputStream::ready(WHOLE.as_bytes().to_vec());
    Streams { looks_until_gone: LOOKS_OF_A_BUSY_MACHINE, stdout: Some(stdout), stderr: None }
}

#[test]
fn answer_of_a_run_counts_though_its_descendant_is_slow_to_go() {
    let clock = Arc::new(ManualClock::new());
    let mut runner = StdProcessRunner::with_clock_and_control(clock, slow_to_go());
    let ran = runner.run(&spec("cli", Vec::new()).expect("a spec"));
    assert_eq!(ran.map(|output| output.stdout), Ok(WHOLE.to_owned()));
}

#[test]
fn answer_of_a_polled_run_counts_though_its_descendant_is_slow_to_go() {
    let clock = Arc::new(ManualClock::new());
    let mut runner = StdProcessRunner::with_clock_and_control(clock, slow_to_go());
    let mut handle = runner.spawn(&spec("cli", Vec::new()).expect("a spec")).expect("a run");
    let polled = (0..LOOKS_OF_A_BUSY_MACHINE)
        .map(|_| stdout_of(handle.try_wait()))
        .find(|polled| *polled != Ok(None));
    assert_eq!(polled, Some(Ok(Some(WHOLE.to_owned()))));
}

/// Known flaw: `T-BUG-GATE-ERROR-OUTPUT-MAY-BE-CUT`. Remove `should_panic` with the fix.
///
/// The gate has exited, but the stderr reader has only passed on the first line.
#[test]
#[should_panic(expected = "gate returned before the stderr reader delivered the failure")]
fn waits_for_the_gate_failure_on_stderr() {
    let (reader, stderr) = ChildOutputStream::paired();
    assert!(reader.send_bytes(b"checking\n".to_vec()));
    let streams = Streams {
        looks_until_gone: 0,
        stdout: Some(ChildOutputStream::ready(Vec::new())),
        stderr: Some(stderr),
    };
    let clock = Arc::new(ManualClock::new());
    let mut runner = StdProcessRunner::with_clock_and_control(Arc::clone(&clock), streams);
    let mut handle = runner.spawn(&spec("gate", Vec::new()).expect("command")).expect("spawn");
    assert_eq!(handle.try_wait(), Ok(None));
    let _ = clock.advance_millis(GRACE_MS);
    let polled = handle.try_wait().expect("poll");
    assert!(polled.is_none(), "gate returned before the stderr reader delivered the failure");
    assert!(reader.send_bytes(b"failed".to_vec()));
    assert!(reader.leader_output_was_read());
    let output = handle.try_wait().expect("poll").expect("complete output");
    assert_eq!(output.stderr, "checking\nfailed");
    assert_eq!(output.exit, ProcessExit::SUCCESS);
}
