use std::sync::atomic::AtomicUsize;

use super::super::super::super::{
    LeaderPollStatus, ManagedProcess, OutputStreamSlot, ProcessStopStatus, StreamSlots,
};
use super::*;

const OUTPUT: &str = "answer";

/// A child that the first question finds in the state `first`, and that exits with 0.
fn child_with(
    first: LeaderPollStatus,
    stdout: OutputStreamSlot,
) -> ManagedProcess<FakeManagedChild, ManualClock> {
    let child = FakeManagedChild::new(
        vec![Ok(first), Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Ok(Some(ProcessExit::SUCCESS))],
        vec![Ok(())],
        Arc::new(AtomicUsize::new(0)),
    );
    let mut managed = managed_for_test(child);
    managed.streams = StreamSlots { stdin: None, stdout: Some(stdout), stderr: None };
    managed
}

fn answer() -> OutputStreamSlot {
    OutputStreamSlot::ready_ok(OUTPUT.as_bytes().to_vec())
}

#[test]
fn counts_once_if_the_child_had_ended_by_itself() {
    for killed_first in [true, false] {
        let mut managed = child_with(LeaderPollStatus::ExitedUnreaped, answer());
        if killed_first {
            assert_eq!(managed.kill(), Ok(()));
        }
        let output = managed.poll_stop_status().into_output();
        assert_eq!(output.map(|output| output.stdout), Some(OUTPUT.to_owned()));
        let again = managed.poll_stop_status();
        assert!(matches!(again, ProcessStopStatus::ConfirmedStopped(_)));
        assert!(managed.try_wait().is_err());
    }
}

/// The port doesn't say which signal it sends, so this child may have caught it.
#[test]
fn does_not_count_if_the_child_ended_after_the_kill() {
    let mut managed = child_with(LeaderPollStatus::Running, answer());
    assert_eq!(managed.kill(), Ok(()));
    let status = managed.poll_stop_status();
    assert!(matches!(status, ProcessStopStatus::ConfirmedStopped(_)));
    assert!(managed.try_wait().is_err());
}

#[test]
fn does_not_count_after_the_time_limit() {
    let mut managed = child_with(LeaderPollStatus::ExitedUnreaped, answer());
    let _ = managed.clock.advance_millis(60_000);
    assert_eq!(managed.kill(), Ok(()));
    let status = managed.poll_stop_status();
    assert!(matches!(status, ProcessStopStatus::ConfirmedStopped(_)));
}

#[test]
fn stays_an_error_if_it_was_too_much() {
    let too_much = OutputStreamSlot::ready_ok(vec![b'a'; MAX_PROCESS_OUTPUT_BYTES + 1]);
    let mut managed = child_with(LeaderPollStatus::ExitedUnreaped, too_much);
    assert_eq!(managed.kill(), Ok(()));
    let status = managed.poll_stop_status();
    assert!(matches!(status, ProcessStopStatus::ConfirmedStopped(_)));
    let error = managed.try_wait().err().map(|error| error.to_string());
    assert!(error.is_some_and(|error| error.contains("exceeded")));
}

/// Nobody knows whether the kill that failed had reached the child.
#[test]
fn does_not_count_if_the_child_ended_after_a_kill_that_failed() {
    let (_tx, stream) = ChildOutputStream::paired();
    let child = FakeManagedChild::new(
        vec![Ok(LeaderPollStatus::Running), Ok(LeaderPollStatus::ExitedUnreaped)],
        vec![Ok(Some(ProcessExit::SUCCESS))],
        vec![Err(std::io::ErrorKind::PermissionDenied.into()), Ok(())],
        Arc::new(AtomicUsize::new(0)),
    );
    let mut managed = managed_for_test(child);
    managed.streams = StreamSlots { stdin: None, stdout: Some(stream.into_slot()), stderr: None };
    assert!(managed.kill().is_err());
    assert_eq!(managed.try_wait(), Ok(None));
    assert_eq!(managed.kill(), Ok(()));
    let status = managed.poll_stop_status();
    assert!(matches!(status, ProcessStopStatus::ConfirmedStopped(_)));
}

/// The state of a child that had ended by itself, and the sender of its output.
fn waits_for_output(
    at_ms: u64,
    killed: bool,
) -> (crate::ChildOutputSender, ManagedProcess<FakeManagedChild, ManualClock>) {
    let (tx, stream) = ChildOutputStream::paired();
    let mut managed = child_with(LeaderPollStatus::ExitedUnreaped, stream.into_slot());
    let _ = managed.clock.advance_millis(at_ms);
    if killed {
        assert!(managed.kill().is_err());
    }
    assert_eq!(managed.try_wait(), Ok(None));
    (tx, managed)
}

/// The limit is at 60 s. The exit is seen 10 ms before it.
#[test]
fn is_not_waited_for_after_the_time_limit() {
    for killed in [false, true] {
        let (tx, mut managed) = waits_for_output(59_990, killed);
        let _ = managed.clock.advance_millis(9);
        assert_eq!(managed.try_wait(), Ok(None));
        assert!(tx.send_bytes(OUTPUT.as_bytes().to_vec()));
        tx.finish();
        let output = managed.try_wait().ok().flatten();
        assert_eq!(output.map(|output| output.stdout), Some(OUTPUT.to_owned()));

        let (tx, mut managed) = waits_for_output(59_990, killed);
        let _ = managed.clock.advance_millis(10);
        // It is complete, but too late.
        assert!(tx.send_bytes(OUTPUT.as_bytes().to_vec()));
        tx.finish();
        if killed {
            assert_eq!(managed.kill(), Ok(()));
            let status = managed.poll_stop_status();
            assert!(matches!(status, ProcessStopStatus::ConfirmedStopped(_)));
        }
        assert!(matches!(managed.try_wait(), Err(ProcessError::TimedOut { .. })));
    }
}

/// A kill doesn't give the output more time than the poll before it.
#[test]
fn is_waited_for_from_the_first_sight_of_the_exit() {
    let grace_ms = super::super::super::super::POST_EXIT_STREAM_DRAIN_GRACE_MS;
    for arrives_in_time in [true, false] {
        let (tx, mut managed) = waits_for_output(5, false);
        let _ = managed.clock.advance_millis(grace_ms - 1);
        assert!(managed.kill().is_err());
        if arrives_in_time {
            assert!(tx.send_bytes(OUTPUT.as_bytes().to_vec()));
            tx.finish();
        } else {
            let _ = managed.clock.advance_millis(1);
            #[cfg(unix)]
            {
                assert_eq!(managed.try_wait(), Ok(None));
                assert!(tx.send_bytes(more_than_a_pipe_holds()));
            }
        }
        assert_eq!(managed.kill(), Ok(()));
        let output = managed.poll_stop_status().into_output();
        let expected = arrives_in_time.then(|| OUTPUT.to_owned());
        assert_eq!(output.map(|output| output.stdout), expected);
        assert!(managed.try_wait().is_err());
    }
}

/// A descendant holds the stream open. The mark says that the leader's part is here.
#[test]
fn counts_at_the_end_of_its_time_only_if_all_of_the_leader_was_read() {
    let grace_ms = super::super::super::super::POST_EXIT_STREAM_DRAIN_GRACE_MS;
    for (killed, all_read) in [(false, false), (false, true), (true, false), (true, true)] {
        let (tx, mut managed) = waits_for_output(5, killed);
        assert!(tx.send_bytes(OUTPUT.as_bytes().to_vec()));
        if all_read {
            assert!(tx.leader_output_was_read());
        }
        let _ = managed.clock.advance_millis(grace_ms - 1);
        assert_eq!(managed.try_wait(), Ok(None));
        let _ = managed.clock.advance_millis(1);
        #[cfg(unix)]
        if !all_read {
            assert_eq!(managed.try_wait(), Ok(None));
            assert!(tx.send_bytes(more_than_a_pipe_holds()));
        }
        let output = if killed {
            assert_eq!(managed.kill(), Ok(()));
            managed.poll_stop_status().into_output()
        } else {
            let end = managed.try_wait();
            let incomplete = matches!(end, Err(ProcessError::IncompleteOutput(_)));
            assert_eq!(incomplete, !all_read && cfg!(unix));
            end.ok().flatten()
        };
        // Other systems have no reader that can tell.
        let counts = all_read || !killed && !cfg!(unix);
        let expected = counts.then(|| OUTPUT.to_owned());
        assert_eq!(output.map(|output| output.stdout), expected, "{killed}");
    }
}

/// The exit is seen by a kill that fails until the time of the output is over, or by one
/// question. That finds nothing left, or a descendant that still runs. The reader must
/// have been told of the exit by then, or complete output would not count.
#[test]
fn counts_at_the_end_of_its_time_however_the_exit_was_seen() {
    use super::super::super::super::output_reader::{
        LeaderExit, ReadyPipe, read_watched_stream_chunks,
    };
    use super::super::super::super::streams::StreamChunk;

    /// Nothing is there, and the stream stays open.
    struct Empty;

    impl std::io::Read for Empty {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("read without output"))
        }
    }

    impl ReadyPipe for Empty {
        fn is_ready(&self, wait_ms: u8) -> std::io::Result<bool> {
            thread::sleep(Duration::from_millis(wait_ms.into()));
            Ok(false)
        }
    }

    for (killed, descendant_runs) in [(true, false), (false, false), (false, true)] {
        let exit = LeaderExit::default();
        let watch = exit.watch();
        let (read, from_reader) = std::sync::mpsc::channel();
        let reader = thread::spawn(move || {
            read_watched_stream_chunks(Empty, 1_024, &read, &watch);
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let mut managed =
            child_with(LeaderPollStatus::ExitedUnreaped, OutputStreamSlot::watched(rx, exit));
        assert!(tx.send(StreamChunk::Data(OUTPUT.as_bytes().to_vec())).is_ok());
        if let super::super::super::super::ManagedLifecycle::Active(active) = &mut managed.lifecycle
        {
            if killed {
                let failed = std::io::Error::other("no kill yet");
                active.child.kill_outcomes.push_front(Err(failed));
            }
            if descendant_runs {
                let runs = Ok(GroupProbeStatus::LiveMembersRemain);
                active.child.group_checks.push_front(runs);
            }
        }
        if killed {
            assert!(managed.kill().is_err());
        } else {
            assert!(!managed.poll_stop_status().is_confirmed());
        }
        assert_eq!(managed.is_active(), killed || descendant_runs);
        let mark = from_reader.recv_timeout(Duration::from_secs(10));
        assert!(matches!(mark, Ok(StreamChunk::LeaderOutputRead(_))));
        assert!(mark.is_ok_and(|mark| tx.send(mark).is_ok()));
        let grace_ms = super::super::super::super::POST_EXIT_STREAM_DRAIN_GRACE_MS;
        let _ = managed.clock.advance_millis(grace_ms);
        assert_eq!(managed.kill(), Ok(()));
        let output = managed.poll_stop_status().into_output();
        assert_eq!(output.map(|output| output.stdout), Some(OUTPUT.to_owned()));
        // The stream is gone, so the reader ends.
        let started = Instant::now();
        while !reader.is_finished() {
            assert!(started.elapsed() < Duration::from_secs(10), "the reader still runs");
            thread::sleep(Duration::from_millis(1));
        }
    }
}

#[test]
fn is_waited_for_by_a_poll_too() {
    let (tx, stream) = ChildOutputStream::paired();
    let mut managed = child_with(LeaderPollStatus::ExitedUnreaped, stream.into_slot());
    assert!(managed.kill().is_err());
    assert!(!managed.is_active());
    assert_eq!(managed.try_wait(), Ok(None));
    assert!(tx.send_bytes(OUTPUT.as_bytes().to_vec()));
    tx.finish();
    let output = managed.try_wait().ok().flatten();
    assert_eq!(output.map(|output| output.stdout), Some(OUTPUT.to_owned()));
}
