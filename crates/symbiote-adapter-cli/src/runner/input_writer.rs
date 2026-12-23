//! The thread that writes the standard input of a child.
//!
//! A descendant can hold the pipe open without reading from it. A write to a full pipe would then
//! wait for ever. So the pipe doesn't wait, the thread writes only what fits, and it ends when
//! nobody waits for it any more.

#[cfg(any(unix, test))]
use std::io;
use std::sync::Arc;
#[cfg(any(unix, test))]
use std::sync::Weak;

#[cfg(any(unix, test))]
/// A pipe that says it is ready takes at least this much at once on every system (`PIPE_BUF` in
/// POSIX).
const ALWAYS_FITS: usize = 512;

#[cfg(any(unix, test))]
/// How long the thread waits for room before it looks whether it is still wanted.
const LOOK_EVERY_MS: u8 = 10;

/// Is kept with the stream. The thread ends soon after it is dropped.
#[derive(Debug, Default)]
pub(super) struct Wanted(Arc<()>);

#[cfg(any(unix, test))]
impl Wanted {
    pub(super) fn watch(&self) -> Weak<()> {
        Arc::downgrade(&self.0)
    }
}

#[cfg(any(unix, test))]
/// A pipe that can say whether a small write would return at once.
pub(super) trait RoomyPipe: io::Write {
    /// Wait for at most `wait_ms` until a small write returns at once, also with an error.
    fn has_room(&self, wait_ms: u8) -> io::Result<bool>;
}

#[cfg(unix)]
impl RoomyPipe for io::PipeWriter {
    fn has_room(&self, wait_ms: u8) -> io::Result<bool> {
        use std::os::fd::AsFd as _;

        use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

        // A broken pipe is counted too. The write then tells that.
        poll(&mut [PollFd::new(self.as_fd(), PollFlags::POLLOUT)], PollTimeout::from(wait_ms))
            .map(|ready| ready > 0)
            .map_err(io::Error::from)
    }
}

#[cfg(any(unix, test))]
/// Write the whole `payload`, or stop when nobody waits for that any more.
pub(super) fn write_while_wanted(
    mut pipe: impl RoomyPipe,
    payload: &[u8],
    wanted: &Weak<()>,
) -> io::Result<()> {
    let mut rest = payload;
    while !rest.is_empty() {
        if wanted.strong_count() == 0 {
            return Err(io::Error::other("nobody waits for the input any more"));
        }
        let piece = &rest[..rest.len().min(ALWAYS_FITS)];
        let written = pipe
            .has_room(LOOK_EVERY_MS)
            .and_then(|has_room| if has_room { pipe.write(piece) } else { Ok(0) });
        match written {
            Ok(written) => rest = &rest[written..],
            // The room is gone again, so the thread waits for it once more.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/input_writer.rs"]
mod tests;
