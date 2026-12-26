#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io;
use std::sync::mpsc;

use super::{LeaderExit, ReadyPipe, read_bounded_stream_chunks, read_watched_stream_chunks};
use crate::runner::streams::StreamChunk;

/// What a [`ScriptedPipe`] answers when it is asked, and what happens just after that.
enum Answer {
    /// Nothing is there. Then the leader writes this and exits, and its exit is seen.
    EmptyThenLastWords(&'static str),
    Empty,
    /// The same, and then the handle is dropped.
    EmptyThenDropped,
    Fails(io::ErrorKind),
}

/// A pipe with a script for its answers while it is empty. A pipe with content is always ready.
struct ScriptedPipe<'a> {
    content: RefCell<VecDeque<io::Result<Vec<u8>>>>,
    answers: RefCell<VecDeque<Answer>>,
    leader: &'a RefCell<Option<LeaderExit>>,
    asked: Cell<usize>,
}

impl ReadyPipe for ScriptedPipe<'_> {
    fn is_ready(&self, _wait_ms: u8) -> io::Result<bool> {
        self.asked.set(self.asked.get() + 1);
        if !self.content.borrow().is_empty() {
            return Ok(true);
        }
        match self.answers.borrow_mut().pop_front() {
            Some(Answer::Empty) => {}
            Some(Answer::EmptyThenLastWords(words)) => {
                self.content.borrow_mut().push_back(Ok(words.as_bytes().to_vec()));
                if let Some(leader) = &*self.leader.borrow() {
                    leader.tell();
                }
            }
            Some(Answer::EmptyThenDropped) => drop(self.leader.borrow_mut().take()),
            Some(Answer::Fails(kind)) => return Err(kind.into()),
            // A reader that goes on for ever ends here.
            None => return Err(io::Error::other("the script is over")),
        }
        Ok(false)
    }
}

impl io::Read for ScriptedPipe<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let next = self.content.borrow_mut().pop_front();
        // A read of an empty pipe would block.
        let bytes = next.unwrap_or_else(|| Err(io::Error::other("read without output")))?;
        buf[..bytes.len()].copy_from_slice(&bytes);
        Ok(bytes.len())
    }
}

/// Run the reader and write down what it passes on.
fn passed_on(
    content: Vec<io::Result<Vec<u8>>>,
    answers: Vec<Answer>,
    exit_is_seen: bool,
) -> Vec<String> {
    let exit = LeaderExit::default();
    let watch = exit.watch();
    if exit_is_seen {
        exit.tell();
    }
    let leader = RefCell::new(Some(exit));
    let pipe = ScriptedPipe {
        content: RefCell::new(content.into()),
        answers: RefCell::new(answers.into()),
        leader: &leader,
        asked: Cell::new(0),
    };
    let (tx, rx) = mpsc::channel();
    read_watched_stream_chunks(pipe, 1_024, &tx, &watch);
    drop(tx);
    rx.iter()
        .map(|chunk| match chunk {
            StreamChunk::Data(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            StreamChunk::LeaderOutputRead(_) => "<all of the leader>".to_owned(),
            StreamChunk::CannotTell(error) => format!("<can't tell: {error}>"),
            StreamChunk::Eof => "<end>".to_owned(),
            StreamChunk::Err(error) => format!("<error: {error}>"),
        })
        .collect()
}

/// The answer "empty" from before the exit proves nothing, also if the exit is seen right after it.
#[test]
fn last_words_of_the_leader_come_before_the_mark() {
    let answers = vec![Answer::EmptyThenLastWords("last words"), Answer::EmptyThenDropped];
    assert_eq!(passed_on(vec![], answers, false), ["last words", "<all of the leader>"]);
}

#[test]
fn output_of_a_descendant_after_the_mark_is_passed_on_and_marked_only_once() {
    let answers = vec![
        Answer::Empty,
        Answer::EmptyThenLastWords("descendant"),
        Answer::Empty,
        Answer::EmptyThenDropped,
    ];
    assert_eq!(passed_on(vec![], answers, true), ["<all of the leader>", "descendant"]);
}

#[test]
fn end_of_the_pipe_is_read_and_not_taken_for_empty() {
    for exit_is_seen in [false, true] {
        let content = vec![Ok(b"answer".to_vec()), Ok(vec![])];
        assert_eq!(passed_on(content, vec![], exit_is_seen), ["answer", "<end>"]);
    }
}

#[test]
fn interrupted_question_is_asked_again() {
    for exit_is_seen in [false, true] {
        let answers = vec![
            Answer::Fails(io::ErrorKind::Interrupted),
            Answer::EmptyThenLastWords("more"),
            Answer::EmptyThenDropped,
        ];
        let passed = passed_on(vec![], answers, exit_is_seen);
        let expected: &[&str] = if exit_is_seen {
            &["<all of the leader>", "more"]
        } else {
            &["more", "<all of the leader>"]
        };
        assert_eq!(passed, expected);
    }
}

#[test]
fn failed_question_never_counts_as_empty() {
    for exit_is_seen in [false, true] {
        let answers = vec![Answer::Fails(io::ErrorKind::PermissionDenied)];
        assert_eq!(
            passed_on(vec![], answers, exit_is_seen),
            ["<can't tell: permission denied>"],
            "{exit_is_seen}"
        );
    }
}

/// Otherwise the thread would ask for ever when a descendant that got away holds the pipe.
#[test]
fn reader_ends_when_its_stream_is_dropped() {
    for exit_is_seen in [false, true] {
        let passed = passed_on(vec![], vec![Answer::EmptyThenDropped], exit_is_seen);
        let expected: &[&str] = if exit_is_seen { &["<all of the leader>"] } else { &[] };
        assert_eq!(passed, expected);
    }
}

/// Another reader of the pipe took what was there, so the read would wait. The reader waits for
/// output again, with its limit.
#[test]
fn read_that_would_wait_waits_for_output_again() {
    let taken = vec![Err(io::ErrorKind::WouldBlock.into()), Ok(b"later".to_vec())];
    assert_eq!(passed_on(taken, vec![Answer::EmptyThenDropped], false), ["later"]);
}

/// A reader of `from_reader` has no other way to wait, so a read that would wait ends its stream.
#[test]
fn read_that_would_wait_ends_a_stream_that_is_not_watched() {
    struct WouldWait;

    impl io::Read for WouldWait {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::WouldBlock.into())
        }
    }

    let (tx, rx) = mpsc::channel();
    read_bounded_stream_chunks(WouldWait, 1_024, &tx);
    drop(tx);
    let kinds: Vec<_> = rx
        .iter()
        .map(|chunk| match chunk {
            StreamChunk::Err(error) => Some(error.kind()),
            _ => None,
        })
        .collect();
    assert_eq!(kinds, [Some(io::ErrorKind::WouldBlock)]);
}

#[test]
fn too_much_output_and_a_failed_read_end_the_stream() {
    let too_much = vec![Ok(vec![b'a'; 1_025])];
    let passed = passed_on(too_much, vec![], false);
    assert_eq!(passed, ["<error: process output stream exceeded 1024 byte limit>"]);
    let broken = vec![Err(io::ErrorKind::Interrupted.into()), Err(io::Error::other("broken"))];
    assert_eq!(passed_on(broken, vec![], false), ["<error: broken>"]);
}

#[cfg(unix)]
mod system_pipe {
    use std::io::Write as _;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn is_ready_with_output_and_at_its_end_but_not_while_it_is_empty() {
        let made = io::pipe();
        assert!(made.is_ok());
        if let Ok((reader, mut writer)) = made {
            let ready = || reader.is_ready(0).map_err(|error| error.to_string());
            assert_eq!(ready(), Ok(false));
            assert!(writer.write_all(b"a").is_ok());
            assert_eq!(ready(), Ok(true));
            let mut byte = [0];
            assert!(io::Read::read_exact(&mut &reader, &mut byte).is_ok());
            assert_eq!(ready(), Ok(false));
            drop(writer);
            // A child that another test starts just now holds a copy of the writer until its `exec`.
            let started = Instant::now();
            while ready() == Ok(false) {
                assert!(started.elapsed() < Duration::from_secs(10), "the end doesn't show");
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(ready(), Ok(true));
        }
    }

    /// A second reader of the same pipe can take the output that `poll` saw. Then the read of the
    /// thread must return, so the pipe must not wait.
    #[test]
    fn pipe_of_the_reader_never_waits() {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};

        let checked = (|| -> Option<()> {
            let (reader, writer) = io::pipe().ok()?;
            let other = reader.try_clone().ok()?;
            let stream = crate::ChildOutputStream::from_pipe(reader).ok()?;
            let flags = OFlag::from_bits_truncate(fcntl(&other, FcntlArg::F_GETFL).ok()?);
            assert!(flags.contains(OFlag::O_NONBLOCK));
            drop((other, writer));
            let mut slot = stream.into_slot();
            let started = Instant::now();
            while slot.poll("stdout") == Ok(false) {
                assert!(started.elapsed() < Duration::from_secs(5), "reader stream did not finish");
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(slot.poll("stdout"), Ok(true));
            assert_eq!(slot.into_bytes(), b"");
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// The writer stands for a descendant that left the group: nobody ends it, and it holds the
    /// pipe without a word. So only the reader itself can find out that nobody listens.
    #[test]
    fn reader_thread_ends_though_the_pipe_stays_open() {
        let made = io::pipe();
        assert!(made.is_ok());
        if let Ok((reader, mut writer)) = made {
            let exit = LeaderExit::default();
            let watch = exit.watch();
            let (tx, rx) = mpsc::channel();
            let thread = std::thread::spawn(move || {
                read_watched_stream_chunks(reader, 1_024, &tx, &watch);
            });
            assert!(writer.write_all(b"a").is_ok());
            let limit = Duration::from_secs(10);
            assert!(matches!(rx.recv_timeout(limit), Ok(StreamChunk::Data(_))));
            // Time to begin the wait for more output.
            std::thread::sleep(Duration::from_millis(50));
            drop(exit);
            let started = Instant::now();
            while !thread.is_finished() {
                assert!(started.elapsed() < limit, "the reader still runs");
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(thread.join().is_ok());
            drop(writer);
        }
    }
}
