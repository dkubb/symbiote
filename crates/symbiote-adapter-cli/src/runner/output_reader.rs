//! The thread that reads one output stream of a child.
//!
//! An open stream doesn't say that more output of the leader will come: a descendant can hold it
//! for ever. So after the exit of the leader the thread asks whether the pipe is empty. The leader
//! can't write any more, so an empty pipe means that all of its output has been read.

use core::sync::atomic::{AtomicBool, Ordering};
use std::io;
use std::sync::Arc;
#[cfg(any(unix, test))]
use std::sync::Weak;
use std::sync::mpsc;

use super::streams::{StreamChunk, output_limit_exceeded_detail};

#[cfg(any(unix, test))]
/// How long the thread waits for output before it looks at the leader again.
const LOOK_AT_LEADER_EVERY_MS: u8 = 10;

#[cfg(any(unix, test))]
/// A pipe that can say whether a read would return at once.
pub(super) trait ReadyPipe: io::Read {
    /// Wait for at most `wait_ms` until a read returns at once, also with the end or an error.
    fn is_ready(&self, wait_ms: u8) -> io::Result<bool>;
}

/// Let each read or write of `pipe` return at once, also when another end of the same pipe has
/// taken what `poll` saw. For a pipe that is owned, as here, neither call can fail.
#[cfg(unix)]
pub(super) fn never_wait(pipe: &impl std::os::fd::AsFd) -> io::Result<()> {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};

    fcntl(pipe, FcntlArg::F_GETFL)
        .and_then(|flags| {
            let flags = OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK;
            fcntl(pipe, FcntlArg::F_SETFL(flags))
        })
        .map(drop)
        .map_err(io::Error::from)
}

#[cfg(unix)]
impl ReadyPipe for io::PipeReader {
    fn is_ready(&self, wait_ms: u8) -> io::Result<bool> {
        use std::os::fd::AsFd as _;

        use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

        // A closed or broken pipe is counted too. The read then tells which it is.
        poll(&mut [PollFd::new(self.as_fd(), PollFlags::POLLIN)], PollTimeout::from(wait_ms))
            .map(|ready| ready > 0)
            .map_err(io::Error::from)
    }
}

/// Is kept with the stream. The thread ends soon after it is dropped.
#[derive(Debug, Default)]
pub(super) struct LeaderExit(Arc<AtomicBool>);

impl LeaderExit {
    /// Tell the thread that the leader was seen to have exited.
    pub(super) fn tell(&self) {
        self.0.store(true, Ordering::Release);
    }

    #[cfg(any(unix, test))]
    pub(super) fn watch(&self) -> LeaderWatch {
        LeaderWatch(Arc::downgrade(&self.0))
    }
}

#[cfg(any(unix, test))]
/// The side of the thread.
#[derive(Debug)]
pub(super) struct LeaderWatch(Weak<AtomicBool>);

#[cfg(any(unix, test))]
/// What the thread knows about the leader.
enum Leader {
    /// Nobody wants the output any more.
    Unwatched,
    MayRun,
    Exited(ExitSeen),
}

#[cfg(any(unix, test))]
/// The exit of the leader was seen. Only a question to the pipe that comes after this proves
/// anything, so it needs this value.
struct ExitSeen(());

/// Everything that the leader wrote has been read.
#[derive(Debug)]
pub(super) struct LeaderOutputRead(());

impl LeaderOutputRead {
    /// For a [`super::streams::ChildOutputSender`], which sends what its test or simulator decides.
    pub(super) const fn scripted() -> Self {
        Self(())
    }
}

#[cfg(any(unix, test))]
/// What the thread does next.
enum Next {
    Read,
    LookAgain,
    Tell(LeaderOutputRead),
}

#[cfg(any(unix, test))]
impl LeaderWatch {
    fn look(&self) -> Leader {
        self.0.upgrade().map_or(Leader::Unwatched, |exited| {
            if exited.load(Ordering::Acquire) {
                Leader::Exited(ExitSeen(()))
            } else {
                Leader::MayRun
            }
        })
    }
}

#[cfg(any(unix, test))]
impl ExitSeen {
    /// Ask the pipe, now that the leader can't write any more.
    fn ask(self, pipe: &impl ReadyPipe) -> io::Result<Next> {
        let Self(()) = self;
        Ok(if pipe.is_ready(0)? { Next::Read } else { Next::Tell(LeaderOutputRead(())) })
    }
}

#[cfg(any(unix, test))]
fn wait_for_output(pipe: &impl ReadyPipe) -> io::Result<Next> {
    Ok(if pipe.is_ready(LOOK_AT_LEADER_EVERY_MS)? { Next::Read } else { Next::LookAgain })
}

#[cfg(any(unix, test))]
/// Read until the end, and tell once when all output of the leader has been read.
///
/// A descendant may still write after that. Its output is passed on too.
pub(super) fn read_watched_stream_chunks<P: ReadyPipe>(
    mut pipe: P,
    max_bytes: usize,
    tx: &dyn super::output_queue::ChunkSender,
    leader: &LeaderWatch,
) {
    let mut total = 0;
    let mut told = false;
    loop {
        let next = match leader.look() {
            Leader::Unwatched => return,
            Leader::Exited(seen) if !told => seen.ask(&pipe),
            Leader::Exited(_) | Leader::MayRun => wait_for_output(&pipe),
        };
        match next {
            Ok(Next::Read) => {
                if !pass_on_next_read(&mut WaitsAgain(&mut pipe), &mut total, max_bytes, tx) {
                    return;
                }
            }
            Ok(Next::LookAgain) => {}
            Ok(Next::Tell(read)) => match tx.send(StreamChunk::LeaderOutputRead(read)) {
                Ok(()) => told = true,
                Err(mpsc::SendError(_)) => return,
            },
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => {
                drop(tx.send(StreamChunk::CannotTell(err)));
                return;
            }
        }
    }
}

/// Read until the end from a pipe that can't say whether it is empty.
pub(super) fn read_bounded_stream_chunks<R: io::Read>(
    mut pipe: R,
    max_bytes: usize,
    tx: &dyn super::output_queue::ChunkSender,
) {
    let mut total = 0;
    while pass_on_next_read(&mut pipe, &mut total, max_bytes, tx) {}
}

/// A pipe that doesn't wait. A read that would wait is tried again like an interrupted one, after
/// the next wait for output, which has its limit. A reader that has no such wait keeps it an error.
#[cfg(any(unix, test))]
struct WaitsAgain<'a, P>(&'a mut P);

#[cfg(any(unix, test))]
impl<P: io::Read> io::Read for WaitsAgain<'_, P> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf).map_err(|err| match err.kind() {
            io::ErrorKind::WouldBlock => io::ErrorKind::Interrupted.into(),
            _ => err,
        })
    }
}

/// Pass on what one read returns. Returns `false` if it was the last one.
fn pass_on_next_read(
    pipe: &mut impl io::Read,
    total: &mut usize,
    max_bytes: usize,
    tx: &dyn super::output_queue::ChunkSender,
) -> bool {
    let mut buf = [0u8; 8192];
    let last = match pipe.read(&mut buf) {
        Ok(0) => StreamChunk::Eof,
        Ok(n) => {
            *total = total.saturating_add(n);
            if *total <= max_bytes {
                return tx.send(StreamChunk::Data(buf[..n].to_vec())).is_ok();
            }
            StreamChunk::Err(io::Error::new(
                io::ErrorKind::InvalidData,
                output_limit_exceeded_detail(max_bytes),
            ))
        }
        Err(err) if err.kind() == io::ErrorKind::Interrupted => return true,
        Err(err) => StreamChunk::Err(err),
    };
    drop(tx.send(last));
    false
}

#[cfg(test)]
#[path = "../../tests/unit/output_reader.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/output_reader.rs"]
mod proptests;
