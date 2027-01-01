//! Bounded non-blocking child stdio streaming slots and handles.

use core::fmt;
use std::io;
use std::sync::mpsc::{self, TryRecvError};
use std::thread;

#[cfg(doc)]
use super::StdProcessRunner;
use super::bounded_output::{BoundedOutput, OutputLimitExceeded};
use super::containment::{ProcessError, StdinDeliveryState};
use super::input_writer::Wanted;
#[cfg(unix)]
use super::input_writer::write_while_wanted;
use super::output_reader::{LeaderExit, LeaderOutputRead, read_bounded_stream_chunks};
#[cfg(unix)]
use super::output_reader::{never_wait, read_watched_stream_chunks};
use super::types::MAX_PROCESS_OUTPUT_BYTES;

/// Bounded grace period waited after the direct child exits when a background
/// descendant still holds `stdout` or `stderr` pipes open (`750 ms`).
pub const POST_EXIT_STREAM_DRAIN_GRACE_MS: u64 = 750;

/// Minimum interval between non-reaping leader zombie probes while output
/// streams remain open (`25 ms`).
pub(super) const LEADER_STATE_PROBE_INTERVAL_MS: u64 = 25;

pub(super) enum StreamChunk {
    Data(Vec<u8>),
    /// All output of the leader is here. A descendant can still write.
    LeaderOutputRead(LeaderOutputRead),
    /// The pipe can't be asked, so nobody knows what is missing.
    #[cfg(any(unix, test))]
    CannotTell(io::Error),
    Eof,
    Err(io::Error),
}

pub(super) fn output_limit_exceeded_detail(max_bytes: usize) -> String {
    if max_bytes == crate::worker_log::MAX_WORKER_LOG_BYTES {
        return format!("Codex worker log exceeded {max_bytes} byte limit (stdout and stderr)");
    }
    format!("process output stream exceeded {max_bytes} byte limit")
}

fn spawn_pipe_reader<R: io::Read + Send + 'static>(pipe: R) -> io::Result<OutputStreamSlot> {
    let (tx, rx) = mpsc::sync_channel::<StreamChunk>(super::output_queue::QUEUED_READS);
    thread::Builder::new()
        .spawn(move || {
            read_bounded_stream_chunks(pipe, crate::worker_log::MAX_WORKER_LOG_BYTES, &tx);
        })
        .map(|_handle| OutputStreamSlot::pending(rx))
}

#[cfg(unix)]
fn spawn_watched_pipe_reader(pipe: io::PipeReader) -> io::Result<OutputStreamSlot> {
    let (tx, rx) = mpsc::sync_channel::<StreamChunk>(super::output_queue::QUEUED_READS);
    let leader = LeaderExit::default();
    let watch = leader.watch();
    thread::Builder::new()
        .spawn(move || {
            read_watched_stream_chunks(pipe, crate::worker_log::MAX_WORKER_LOG_BYTES, &tx, &watch);
        })
        .map(|_handle| OutputStreamSlot::watched(rx, leader))
}

/// Start a thread that runs `write`, which also closes the pipe.
fn spawn_stdin_writer(
    write: impl FnOnce() -> io::Result<()> + Send + 'static,
    wanted: Option<Wanted>,
) -> io::Result<ChildStdinStream> {
    let (tx, rx) = mpsc::sync_channel::<io::Result<()>>(1);
    thread::Builder::new()
        .spawn(move || drop(tx.send(write())))
        .map(|_handle| ChildStdinStream(StreamSlot::Pending { rx, _wanted: wanted }))
}

pub(super) enum StreamSlot<T> {
    /// `_wanted` is for a writer that ends with this slot.
    Pending {
        rx: mpsc::Receiver<io::Result<T>>,
        _wanted: Option<Wanted>,
    },
    Ready(io::Result<T>),
}

/// The most that a pipe holds, with one piece that its reader has read but not passed on yet.
/// 1 MiB is the supported size of a pipe. It is the most that Linux lets a process without
/// privileges grow its pipe to, unless the system was changed; a privileged child can go further.
/// macOS keeps 64 KiB at most. A larger pipe can make a whole answer look incomplete, never a part
/// look whole.
pub(super) const PIPE_HOLDS_AT_MOST: usize = 1_024 * 1_024 + 8_192;

/// One output stream of a child process, and how far it was read.
pub(super) enum OutputStreamSlot {
    /// More output may come.
    Reading {
        rx: mpsc::Receiver<StreamChunk>,
        kept: super::codex_log::Capture,
        leader: LeaderExit,
        /// Whether all output of the leader is in `kept`.
        leader_output_read: bool,
        /// Whether the reader can say that all output of the leader is there.
        can_tell: bool,
        /// How much was kept when the time for the output was first seen to be over.
        kept_when_time_was_over: Option<usize>,
    },
    /// The end of the stream was seen.
    Complete(super::codex_log::Capture),
    /// The output is not complete, and never will be.
    Failed { error: ProcessError, kept: super::codex_log::Capture },
}

impl OutputStreamSlot {
    /// A stream whose reader can't say when all output of the leader has been read.
    pub(super) fn pending(rx: mpsc::Receiver<StreamChunk>) -> Self {
        Self::reading(rx, LeaderExit::default(), false)
    }

    pub(super) const fn watched(rx: mpsc::Receiver<StreamChunk>, leader: LeaderExit) -> Self {
        Self::reading(rx, leader, true)
    }

    const fn reading(rx: mpsc::Receiver<StreamChunk>, leader: LeaderExit, can_tell: bool) -> Self {
        Self::Reading {
            rx,
            kept: super::codex_log::Capture::Full(BoundedOutput::new()),
            leader,
            leader_output_read: false,
            can_tell,
            kept_when_time_was_over: None,
        }
    }

    /// Whether the rest of the output of the leader may still come, now that its time is over.
    ///
    /// The time is measured by the clock, and the whole process can be stopped while it runs on.
    /// Then the reader had no time to read what was in the pipe. So the time being over says
    /// nothing, as long as the reader can still tell. Only more output after it than a pipe holds
    /// shows that the reader had time, and that output kept coming. A reader that never gets time
    /// again is ended by the time limit of the run, and one that has ended makes the stream fail.
    fn may_still_be_whole(&mut self) -> bool {
        if let Self::Reading {
            kept,
            leader_output_read: false,
            can_tell: true,
            kept_when_time_was_over,
            ..
        } = self
        {
            let _since = kept_when_time_was_over.get_or_insert(kept.len());
            !self.kept_coming()
        } else {
            false
        }
    }

    /// Whether the reader passed on more than a pipe holds, without the mark, after the time for
    /// the output was first seen to be over. That decides: a mark or an end that comes after it
    /// is not taken in any more.
    const fn kept_coming(&self) -> bool {
        match self {
            Self::Reading {
                kept,
                leader_output_read: false,
                can_tell: true,
                kept_when_time_was_over: Some(since),
                ..
            } => kept.len().saturating_sub(*since) > PIPE_HOLDS_AT_MOST,
            _ => false,
        }
    }

    fn tell_leader_exit(&self) {
        if let Self::Reading { leader, .. } = self {
            leader.tell();
        }
    }

    /// Return `false` if output of the leader may be missing.
    const fn has_leader_output(&self) -> bool {
        matches!(self, Self::Complete(_) | Self::Reading { leader_output_read: true, .. })
    }

    pub(super) fn ready_ok(bytes: Vec<u8>) -> Self {
        BoundedOutput::try_new(bytes).map_or_else(
            |OutputLimitExceeded| Self::over_limit(),
            |kept| Self::Complete(super::codex_log::Capture::Full(kept)),
        )
    }

    pub(super) const fn ready_err(detail: String) -> Self {
        Self::Failed {
            error: ProcessError::IoFailed(detail),
            kept: super::codex_log::Capture::Full(BoundedOutput::new()),
        }
    }

    fn over_limit() -> Self {
        Self::ready_err(output_limit_exceeded_detail(MAX_PROCESS_OUTPUT_BYTES))
    }

    /// Take in what the stream sent by now. Returns `true` once the output is complete.
    ///
    /// A failure is a state, so each later call reports it again. Once the output kept coming
    /// after its time, nothing more is taken in, so that the first decision holds.
    pub(super) fn poll(&mut self, stream_name: &str) -> Result<bool, ProcessError> {
        self.poll_with_other_stream(stream_name, 0)
    }

    fn poll_with_other_stream(
        &mut self,
        stream_name: &str,
        other: usize,
    ) -> Result<bool, ProcessError> {
        loop {
            if self.kept_coming() {
                return Ok(false);
            }
            let next = match self {
                Self::Reading { rx, kept, leader_output_read, .. } => match rx.try_recv() {
                    Ok(end @ (StreamChunk::LeaderOutputRead(_) | StreamChunk::Eof)) => {
                        // Both prove that the last line can be read, even without a newline.
                        match kept.end_of_output() {
                            Err(detail) => Self::ready_err(detail),
                            Ok(()) if matches!(end, StreamChunk::Eof) => {
                                Self::Complete(core::mem::take(kept))
                            }
                            Ok(()) => {
                                *leader_output_read = true;
                                continue;
                            }
                        }
                    }
                    #[cfg(any(unix, test))]
                    Ok(StreamChunk::CannotTell(err)) => Self::Failed {
                        error: ProcessError::IncompleteOutput(format!("{stream_name}: {err}")),
                        kept: core::mem::take(kept),
                    },
                    Ok(StreamChunk::Data(chunk)) => match kept.append(&chunk, other) {
                        Ok(()) => continue,
                        Err(detail) => Self::ready_err(detail),
                    },
                    Ok(StreamChunk::Err(err)) => {
                        let error = ProcessError::IoFailed(err.to_string());
                        Self::Failed { error, kept: core::mem::take(kept) }
                    }
                    Err(TryRecvError::Empty) => return Ok(false),
                    Err(TryRecvError::Disconnected) => Self::Failed {
                        error: ProcessError::IoFailed(format!(
                            "{stream_name} stream thread disconnected"
                        )),
                        kept: core::mem::take(kept),
                    },
                },
                Self::Complete(_) => return Ok(true),
                Self::Failed { error, .. } => return Err(error.clone()),
            };
            *self = next;
        }
    }

    const fn kept(&self) -> &super::codex_log::Capture {
        match self {
            Self::Reading { kept, .. } | Self::Complete(kept) | Self::Failed { kept, .. } => kept,
        }
    }

    /// Return the bytes that are kept by now, in any state.
    pub(super) fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Reading { kept, .. } | Self::Complete(kept) | Self::Failed { kept, .. } => {
                kept.into_bytes()
            }
        }
    }

    pub(super) const fn observed_bytes(&self) -> usize {
        self.kept().len()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StdinPoll {
    Pending,
    Resolved(StdinDeliveryState),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StreamPollStatus {
    pub(super) stdin: StdinPoll,
    pub(super) outputs_ready: bool,
}

impl StreamPollStatus {
    pub(super) const fn all_ready(self) -> bool {
        matches!(self.stdin, StdinPoll::Resolved(_)) && self.outputs_ready
    }
}

pub(super) struct StreamSlots {
    pub(super) stdin: Option<StreamSlot<()>>,
    pub(super) stdout: Option<OutputStreamSlot>,
    pub(super) stderr: Option<OutputStreamSlot>,
}

impl StreamSlots {
    pub(super) const fn empty() -> Self {
        Self { stdin: None, stdout: None, stderr: None }
    }

    pub(super) fn clear(&mut self) {
        self.stdin = None;
        self.stdout = None;
        self.stderr = None;
    }

    /// Tell the readers that the leader was seen to have exited.
    pub(super) fn tell_leader_exit(&self) {
        for stream in [&self.stdout, &self.stderr].into_iter().flatten() {
            stream.tell_leader_exit();
        }
    }

    /// Return `false` if a part of the answer may be missing. The answer is on `stdout`, so a cut
    /// off `stderr` doesn't matter.
    pub(super) fn has_whole_answer(&self) -> bool {
        self.stdout.as_ref().is_none_or(OutputStreamSlot::has_leader_output)
    }

    /// Whether to wait on after the time of the output, because its reader may still bring the
    /// whole answer. See [`OutputStreamSlot::may_still_be_whole`].
    pub(super) fn answer_may_still_be_whole(&mut self) -> bool {
        cfg!(unix) && self.stdout.as_mut().is_some_and(OutputStreamSlot::may_still_be_whole)
    }

    pub(super) fn select_capture(&mut self, args: &super::types::CommandArgs) {
        use crate::provider::{BuiltInOption, CliExecutionMode};

        // Match the protocol, even if the configured executable has a different name.
        let codex = CliExecutionMode::members().iter().any(|mode| {
            let prefix = [
                "exec",
                BuiltInOption::Json.as_str(),
                BuiltInOption::Ephemeral.as_str(),
                BuiltInOption::Sandbox.as_str(),
                mode.as_str(),
                BuiltInOption::Color.as_str(),
                "never",
            ];
            args.iter().take(prefix.len()).map(super::types::CommandArg::as_str).eq(prefix)
        });
        if codex {
            for (slot, stdout) in [
                (&mut self.stdout, Some(super::codex_log::CodexLog::default())),
                (&mut self.stderr, None),
            ] {
                if let Some(OutputStreamSlot::Reading { kept, .. }) = slot {
                    *kept = super::codex_log::Capture::Worker { observed: 0, stdout };
                }
            }
        }
    }

    pub(super) fn poll_all(&mut self) -> Result<StreamPollStatus, ProcessError> {
        let stdin = match &mut self.stdin {
            None => StdinPoll::Resolved(StdinDeliveryState::NotProvided),
            Some(StreamSlot::Ready(Ok(()))) => StdinPoll::Resolved(StdinDeliveryState::Delivered),
            Some(StreamSlot::Ready(Err(err))) if err.kind() == io::ErrorKind::BrokenPipe => {
                StdinPoll::Resolved(StdinDeliveryState::ChildExitedEarly)
            }
            Some(StreamSlot::Ready(Err(err))) => {
                return Err(ProcessError::IoFailed(err.to_string()));
            }
            Some(StreamSlot::Pending { rx, .. }) => match rx.try_recv() {
                Ok(Ok(())) => {
                    self.stdin = Some(StreamSlot::Ready(Ok(())));
                    StdinPoll::Resolved(StdinDeliveryState::Delivered)
                }
                Ok(Err(err)) if err.kind() == io::ErrorKind::BrokenPipe => {
                    self.stdin = Some(StreamSlot::Ready(Err(err)));
                    StdinPoll::Resolved(StdinDeliveryState::ChildExitedEarly)
                }
                Ok(Err(err)) => {
                    let detail = err.to_string();
                    self.stdin = Some(StreamSlot::Ready(Err(err)));
                    return Err(ProcessError::IoFailed(detail));
                }
                Err(TryRecvError::Empty) => StdinPoll::Pending,
                Err(TryRecvError::Disconnected) => {
                    self.stdin = None;
                    return Err(ProcessError::IoFailed(
                        "stdin stream thread disconnected".to_owned(),
                    ));
                }
            },
        };

        let (stdout_ready, stderr_ready) = match (&mut self.stdout, &mut self.stderr) {
            (Some(out), Some(err)) => (
                out.poll_with_other_stream("stdout", err.observed_bytes())?,
                err.poll_with_other_stream("stderr", out.observed_bytes())?,
            ),
            (Some(out), None) => (out.poll("stdout")?, true),
            (None, Some(err)) => (true, err.poll("stderr")?),
            (None, None) => (true, true),
        };

        Ok(StreamPollStatus { stdin, outputs_ready: stdout_ready && stderr_ready })
    }

    pub(super) fn take_ready_outputs(&mut self) -> (Vec<u8>, Vec<u8>) {
        self.stdin = None;
        let stdout = self.stdout.take().map_or_else(Vec::new, OutputStreamSlot::into_bytes);
        let stderr = self.stderr.take().map_or_else(Vec::new, OutputStreamSlot::into_bytes);
        (stdout, stderr)
    }

    pub(super) fn observed_output_bytes(&self) -> u64 {
        let stdout_bytes = self.stdout.as_ref().map_or(0, OutputStreamSlot::observed_bytes);
        let stderr_bytes = self.stderr.as_ref().map_or(0, OutputStreamSlot::observed_bytes);
        u64::try_from(stdout_bytes.saturating_add(stderr_bytes)).unwrap_or(u64::MAX)
    }
}

/// Injectable child standard-input stream tracked by [`StdProcessRunner`].
pub struct ChildStdinStream(StreamSlot<()>);

impl fmt::Debug for ChildStdinStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = match &self.0 {
            StreamSlot::Pending { .. } => "Pending",
            StreamSlot::Ready(Ok(())) => "Ready(Ok)",
            StreamSlot::Ready(Err(_)) => "Ready(Err)",
        };
        f.debug_tuple("ChildStdinStream").field(&state).finish()
    }
}

impl ChildStdinStream {
    /// Spawn a background writer thread pumping `payload` into `pipe`.
    ///
    /// The thread ends only when `pipe` has taken everything or fails, also if this stream is
    /// dropped. So it is not public: outside of Unix it takes the pipe of a child, and tests give
    /// it writers that never wait. For a pipe of the system use `from_pipe` on Unix.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if spawning the stdin writer thread fails.
    #[cfg(any(not(unix), test))]
    pub(crate) fn from_writer<W: io::Write + Send + 'static>(
        mut pipe: W,
        payload: Vec<u8>,
    ) -> io::Result<Self> {
        spawn_stdin_writer(move || pipe.write_all(&payload), None)
    }

    /// Spawn a background writer thread for a pipe of the system.
    ///
    /// The thread ends soon after this stream is dropped, also if somebody holds the other side of
    /// the pipe and doesn't read.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if the pipe can't be set not to wait, or if spawning the stdin writer
    /// thread fails.
    #[cfg(unix)]
    pub(crate) fn from_pipe(
        pipe: impl Into<std::os::fd::OwnedFd>,
        payload: Vec<u8>,
    ) -> io::Result<Self> {
        let pipe = io::PipeWriter::from(pipe.into());
        never_wait(&pipe).and_then(|()| {
            let wanted = Wanted::default();
            let watch = wanted.watch();
            spawn_stdin_writer(move || write_while_wanted(pipe, &payload, &watch), Some(wanted))
        })
    }

    /// Construct an already-resolved [`ChildStdinStream`] carrying `result`.
    #[inline]
    #[must_use]
    pub const fn ready(result: io::Result<()>) -> Self {
        Self(StreamSlot::Ready(result))
    }

    /// Construct a pending [`ChildStdinStream`] fed by an external [`mpsc::Receiver`].
    #[inline]
    #[must_use]
    pub const fn pending(receiver: mpsc::Receiver<io::Result<()>>) -> Self {
        Self(StreamSlot::Pending { rx: receiver, _wanted: None })
    }

    pub(super) fn into_slot(self) -> StreamSlot<()> {
        self.0
    }
}

/// Sender half paired with a [`ChildOutputStream`].
#[derive(Debug, Clone)]
pub struct ChildOutputSender(mpsc::Sender<StreamChunk>);

impl ChildOutputSender {
    /// Push one chunk of output bytes to the paired [`ChildOutputStream`].
    ///
    /// Returns `true` while the receiving stream is still open.
    #[must_use]
    pub fn send_bytes(&self, chunk: Vec<u8>) -> bool {
        self.0.send(StreamChunk::Data(chunk)).is_ok()
    }

    /// Say that all output of the leader was sent, though the stream stays open.
    ///
    /// Returns `true` while the receiving stream is still open.
    #[must_use]
    pub fn leader_output_was_read(&self) -> bool {
        self.0.send(StreamChunk::LeaderOutputRead(LeaderOutputRead::scripted())).is_ok()
    }

    /// Close the paired [`ChildOutputStream`] cleanly with EOF.
    pub fn finish(self) {
        drop(self.0.send(StreamChunk::Eof));
    }

    /// Fail the paired [`ChildOutputStream`] with an [`io::Error`].
    pub fn fail(self, err: io::Error) {
        drop(self.0.send(StreamChunk::Err(err)));
    }
}

/// Injectable child standard-output or standard-error stream tracked by [`StdProcessRunner`].
pub struct ChildOutputStream(OutputStreamSlot);

impl fmt::Debug for ChildOutputStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChildOutputStream")
            .field("pending", &matches!(self.0, OutputStreamSlot::Reading { .. }))
            .field("buffered_bytes", &self.0.observed_bytes())
            .field("has_error", &matches!(self.0, OutputStreamSlot::Failed { .. }))
            .finish()
    }
}

impl ChildOutputStream {
    /// Drain `pipe` through a bounded queue. The runner limits full captures to
    /// [`MAX_PROCESS_OUTPUT_BYTES`] and counts Codex log bytes across both pipes.
    ///
    /// Such a reader can't tell whether something is missing while the stream is open. So on Unix
    /// the output counts only once its end has come.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if spawning the output reader thread fails.
    pub fn from_reader<R: io::Read + Send + 'static>(pipe: R) -> io::Result<Self> {
        spawn_pipe_reader(pipe).map(Self)
    }

    /// Spawn a background reader thread for a pipe of the system.
    ///
    /// Unlike [`Self::from_reader`] it can tell when all output of the direct child was read, also
    /// if a descendant still holds the pipe. And it ends soon after this stream is dropped.
    ///
    /// It takes the pipe itself and not a reader. A reader with a buffer of its own could hold
    /// back output while the pipe is empty. The pipe is set not to wait, also for its clones.
    ///
    /// The thread must be the only one that reads the pipe, or output that another reader took
    /// would be missing from an answer that counts as whole. So only the runner, which owns the
    /// pipe of its child, makes such a stream.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if the pipe can't be set not to wait, or if spawning the output reader
    /// thread fails.
    #[cfg(unix)]
    pub(crate) fn from_pipe(pipe: impl Into<std::os::fd::OwnedFd>) -> io::Result<Self> {
        let pipe = io::PipeReader::from(pipe.into());
        never_wait(&pipe).and_then(|()| spawn_watched_pipe_reader(pipe)).map(Self)
    }

    /// Construct an already-completed [`ChildOutputStream`] containing `bytes`,
    /// failing closed with a stream byte-limit error if `bytes.len()` exceeds
    /// [`MAX_PROCESS_OUTPUT_BYTES`].
    #[inline]
    #[must_use]
    pub fn ready(bytes: Vec<u8>) -> Self {
        Self(OutputStreamSlot::ready_ok(bytes))
    }

    /// Construct an already-failed [`ChildOutputStream`] reporting `detail`.
    #[inline]
    #[must_use]
    pub fn ready_error(detail: impl Into<String>) -> Self {
        Self(OutputStreamSlot::ready_err(detail.into()))
    }

    /// Construct a deterministic paired `(ChildOutputSender, ChildOutputStream)`.
    #[must_use]
    pub fn paired() -> (ChildOutputSender, Self) {
        let (tx, rx) = mpsc::channel::<StreamChunk>();
        (ChildOutputSender(tx), Self(OutputStreamSlot::watched(rx, LeaderExit::default())))
    }

    pub(super) fn into_slot(self) -> OutputStreamSlot {
        self.0
    }
}

#[cfg(test)]
#[path = "../../tests/unit/streams.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/streams.rs"]
mod proptests;
