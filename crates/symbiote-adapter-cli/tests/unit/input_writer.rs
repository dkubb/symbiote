#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io;
use std::sync::Weak;

use super::{ALWAYS_FITS, RoomyPipe, Wanted, write_while_wanted};

/// What a [`ScriptedPipe`] answers when it is asked for room.
enum Answer {
    Full,
    /// The pipe is full, and then the stream is dropped.
    FullThenDropped,
    /// There is room, but another writer uses it up before the write.
    RoomGone,
    Fails(io::ErrorKind),
}

/// After its script it always has room. It takes at most `takes` bytes at once.
struct ScriptedPipe<'a> {
    answers: RefCell<VecDeque<Answer>>,
    has_room: Cell<bool>,
    room_gone: Cell<bool>,
    takes: usize,
    got: &'a RefCell<Vec<u8>>,
    wanted: &'a RefCell<Option<Wanted>>,
}

impl RoomyPipe for ScriptedPipe<'_> {
    fn has_room(&self, _wait_ms: u8) -> io::Result<bool> {
        let answer = self.answers.borrow_mut().pop_front();
        self.has_room.set(answer.is_none());
        self.room_gone.set(matches!(answer, Some(Answer::RoomGone)));
        match answer {
            None | Some(Answer::RoomGone) => Ok(true),
            Some(Answer::Full) => Ok(false),
            Some(Answer::FullThenDropped) => {
                drop(self.wanted.borrow_mut().take());
                Ok(false)
            }
            Some(Answer::Fails(kind)) => Err(kind.into()),
        }
    }
}

impl io::Write for ScriptedPipe<'_> {
    fn write(&mut self, piece: &[u8]) -> io::Result<usize> {
        // The pipe doesn't wait, so it says that it would.
        if self.room_gone.replace(false) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        // Such a write to a real pipe could wait for ever.
        assert!(self.has_room.replace(false) && piece.len() <= ALWAYS_FITS);
        let taken = &piece[..piece.len().min(self.takes)];
        self.got.borrow_mut().extend_from_slice(taken);
        Ok(taken.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn writes_everything_in_order_or_stops_with_the_reason() {
    let payload: Vec<u8> = (0..2_000_u16).map(|at| at.to_le_bytes()[0]).collect();
    for (answers, takes, expected) in [
        (vec![], usize::MAX, Ok(2_000)),
        // A write can take only a part of the piece.
        (vec![Answer::Full, Answer::Full], 300, Ok(2_000)),
        (vec![Answer::Fails(io::ErrorKind::Interrupted)], usize::MAX, Ok(2_000)),
        (vec![Answer::RoomGone, Answer::RoomGone], usize::MAX, Ok(2_000)),
        (
            vec![Answer::Fails(io::ErrorKind::BrokenPipe)],
            usize::MAX,
            Err(io::ErrorKind::BrokenPipe),
        ),
        (vec![Answer::FullThenDropped], usize::MAX, Err(io::ErrorKind::Other)),
    ] {
        let wanted = RefCell::new(Some(Wanted::default()));
        let watch = wanted.borrow().as_ref().map_or_else(Weak::new, Wanted::watch);
        let got = RefCell::new(Vec::new());
        let pipe = ScriptedPipe {
            answers: RefCell::new(answers.into()),
            has_room: Cell::new(false),
            room_gone: Cell::new(false),
            takes,
            got: &got,
            wanted: &wanted,
        };
        let written = write_while_wanted(pipe, &payload, &watch);
        let got = got.into_inner();
        assert_eq!(written.map(|()| got.len()).map_err(|error| error.kind()), expected);
        assert!(payload.starts_with(&got));
    }
}

/// Pipes of the system. Only the runner can give the thread such a pipe.
#[cfg(unix)]
mod system_pipe {
    use std::io::{Read as _, Write as _};
    use std::os::fd::AsFd as _;
    use std::time::{Duration, Instant};

    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

    use crate::ChildStdinStream;

    const LIMIT: Duration = Duration::from_secs(10);

    /// No pipe holds that much.
    const BYTES: usize = 1_024 * 1_024;

    /// Wait at most [`LIMIT`] until the reading end of a pipe says `flag`, without reading from it.
    fn says(reader: &std::io::PipeReader, flag: PollFlags) -> bool {
        let started = Instant::now();
        while started.elapsed() < LIMIT {
            let mut fds = [PollFd::new(reader.as_fd(), PollFlags::POLLIN)];
            match poll(&mut fds, PollTimeout::from(10_u8)) {
                Ok(_) if fds[0].revents().is_some_and(|revents| revents.contains(flag)) => {
                    return true;
                }
                Ok(_) => {}
                Err(_) => return false,
            }
        }
        false
    }

    /// Write pieces of the size that the thread writes, until one would wait. The pipe doesn't
    /// wait, since the thread has set it so. Return the bytes written, or `None` after the limit.
    fn fill(writer: &mut std::io::PipeWriter) -> Option<usize> {
        let started = Instant::now();
        let mut written = 0;
        while started.elapsed() < LIMIT {
            match writer.write(&[b'x'; super::super::ALWAYS_FITS]) {
                Ok(bytes) => written += bytes,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    return Some(written);
                }
                Err(_) => return None,
            }
        }
        None
    }

    /// Nobody reads, and the pipe has no room for another piece. The thread must still close its
    /// side.
    #[test]
    fn thread_ends_when_its_stream_is_dropped() {
        let checked = (|| -> Option<()> {
            let (mut reader, writer) = std::io::pipe().ok()?;
            let mut other = writer.try_clone().ok()?;
            let stream = ChildStdinStream::from_pipe(writer, vec![b'x'; BYTES]).ok()?;
            assert!(says(&reader, PollFlags::POLLIN), "the thread wrote nothing");
            let filled = fill(&mut other);
            assert!(filled.is_some(), "the pipe never got full");
            drop((other, stream));
            assert!(says(&reader, PollFlags::POLLHUP), "the thread still holds the pipe");
            let mut written = Vec::new();
            let _ = reader.read_to_end(&mut written).ok()?;
            assert!(written.len() - filled? < BYTES);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// A second writer of the same pipe can use up the room that the thread saw. Then its write
    /// must return, so the pipe must not wait.
    #[test]
    fn pipe_of_the_thread_never_waits() {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};

        let checked = (|| -> Option<()> {
            let (mut reader, writer) = std::io::pipe().ok()?;
            let other = writer.try_clone().ok()?;
            let stream = ChildStdinStream::from_pipe(writer, vec![b'x'; 1]).ok()?;
            let flags = OFlag::from_bits_truncate(fcntl(&other, FcntlArg::F_GETFL).ok()?);
            assert!(flags.contains(OFlag::O_NONBLOCK));
            drop(other);
            assert!(matches!(
                stream.into_slot(),
                crate::runner::streams::StreamSlot::Pending { rx, .. }
                    if matches!(rx.recv_timeout(std::time::Duration::from_secs(5)), Ok(Ok(())))
            ));
            let mut written = Vec::new();
            assert_eq!(reader.read_to_end(&mut written).ok(), Some(1));
            assert_eq!(written, b"x");
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}
