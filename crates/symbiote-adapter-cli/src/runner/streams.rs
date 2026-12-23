//! Bounded non-blocking child stdio streaming slots and handles.

use core::fmt;
use std::io;
use std::sync::mpsc::{self, TryRecvError};
use std::thread;

#[cfg(doc)]
use super::StdProcessRunner;
use super::bounded_output::{BoundedOutput, OutputLimitExceeded};
use super::containment::{ProcessError, StdinDeliveryState};
use super::types::MAX_PROCESS_OUTPUT_BYTES;

/// Bounded grace period waited after the direct child exits when a background
/// descendant still holds `stdout` or `stderr` pipes open (`750 ms`).
pub(super) const POST_EXIT_STREAM_DRAIN_GRACE_MS: u64 = 750;

/// Minimum interval between non-reaping leader zombie probes while output
/// streams remain open (`25 ms`).
pub(super) const LEADER_STATE_PROBE_INTERVAL_MS: u64 = 25;

pub(super) enum StreamChunk {
    Data(Vec<u8>),
    Eof,
    Err(io::Error),
}

fn output_limit_exceeded_detail(max_bytes: usize) -> String {
    format!("process output stream exceeded {max_bytes} byte limit")
}

pub(super) fn read_bounded_stream_chunks<R: io::Read>(
    mut pipe: R,
    max_bytes: usize,
    tx: &mpsc::Sender<StreamChunk>,
) {
    let mut total = 0usize;
    let mut buf = [0u8; 8192];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => {
                drop(tx.send(StreamChunk::Eof));
                return;
            }
            Ok(n) => {
                total = total.saturating_add(n);
                if total > max_bytes {
                    drop(tx.send(StreamChunk::Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        output_limit_exceeded_detail(max_bytes),
                    ))));
                    return;
                }
                if tx.send(StreamChunk::Data(buf[..n].to_vec())).is_err() {
                    return;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => {
                drop(tx.send(StreamChunk::Err(err)));
                return;
            }
        }
    }
}

fn spawn_pipe_reader<R: io::Read + Send + 'static>(pipe: R) -> io::Result<OutputStreamSlot> {
    let (tx, rx) = mpsc::channel::<StreamChunk>();
    let _handle = thread::Builder::new().spawn(move || {
        read_bounded_stream_chunks(pipe, MAX_PROCESS_OUTPUT_BYTES, &tx);
    })?;
    Ok(OutputStreamSlot::pending(rx))
}

fn spawn_stdin_writer<W: io::Write + Send + 'static>(
    mut stdin_pipe: W,
    payload: Vec<u8>,
) -> io::Result<mpsc::Receiver<io::Result<()>>> {
    let (tx, rx) = mpsc::sync_channel::<io::Result<()>>(1);
    let _handle = thread::Builder::new().spawn(move || {
        let result = stdin_pipe.write_all(&payload);
        drop(stdin_pipe);
        drop(tx.send(result));
    })?;
    Ok(rx)
}

pub(super) enum StreamSlot<T> {
    Pending(mpsc::Receiver<io::Result<T>>),
    Ready(io::Result<T>),
}

/// One output stream of a child process, and how far it was read.
pub(super) enum OutputStreamSlot {
    /// More output may come.
    Reading { rx: mpsc::Receiver<StreamChunk>, kept: BoundedOutput },
    /// The end of the stream was seen.
    Complete(BoundedOutput),
    /// The output is not complete, and never will be.
    Failed { detail: String, kept: BoundedOutput },
}

impl OutputStreamSlot {
    pub(super) const fn pending(rx: mpsc::Receiver<StreamChunk>) -> Self {
        Self::Reading { rx, kept: BoundedOutput::new() }
    }

    pub(super) fn ready_ok(bytes: Vec<u8>) -> Self {
        BoundedOutput::try_new(bytes)
            .map_or_else(|OutputLimitExceeded| Self::over_limit(), Self::Complete)
    }

    pub(super) const fn ready_err(detail: String) -> Self {
        Self::Failed { detail, kept: BoundedOutput::new() }
    }

    fn over_limit() -> Self {
        Self::ready_err(output_limit_exceeded_detail(MAX_PROCESS_OUTPUT_BYTES))
    }

    /// Take in what the stream sent by now. Returns `true` once the output is complete.
    ///
    /// A failure is a state, so each later call reports it again.
    pub(super) fn poll(&mut self, stream_name: &str) -> Result<bool, ProcessError> {
        loop {
            let next = match self {
                Self::Reading { rx, kept } => match rx.try_recv() {
                    Ok(StreamChunk::Data(chunk)) => {
                        match core::mem::take(kept).with_chunk(&chunk) {
                            Ok(longer) => {
                                *kept = longer;
                                continue;
                            }
                            Err(OutputLimitExceeded) => Self::over_limit(),
                        }
                    }
                    Ok(StreamChunk::Eof) => Self::Complete(core::mem::take(kept)),
                    Ok(StreamChunk::Err(err)) => {
                        Self::Failed { detail: err.to_string(), kept: core::mem::take(kept) }
                    }
                    Err(TryRecvError::Empty) => return Ok(false),
                    Err(TryRecvError::Disconnected) => Self::Failed {
                        detail: format!("{stream_name} stream thread disconnected"),
                        kept: core::mem::take(kept),
                    },
                },
                Self::Complete(_) => return Ok(true),
                Self::Failed { detail, .. } => {
                    return Err(ProcessError::IoFailed(detail.clone()));
                }
            };
            *self = next;
        }
    }

    const fn kept(&self) -> &BoundedOutput {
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
            Some(StreamSlot::Pending(rx)) => match rx.try_recv() {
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

        let stdout_ready = match self.stdout.as_mut() {
            Some(slot) => slot.poll("stdout")?,
            None => true,
        };
        let stderr_ready = match self.stderr.as_mut() {
            Some(slot) => slot.poll("stderr")?,
            None => true,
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
            StreamSlot::Pending(_) => "Pending",
            StreamSlot::Ready(Ok(())) => "Ready(Ok)",
            StreamSlot::Ready(Err(_)) => "Ready(Err)",
        };
        f.debug_tuple("ChildStdinStream").field(&state).finish()
    }
}

impl ChildStdinStream {
    /// Spawn a background writer thread pumping `payload` into `pipe`.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if spawning the stdin writer thread fails.
    pub fn from_writer<W: io::Write + Send + 'static>(
        pipe: W,
        payload: Vec<u8>,
    ) -> io::Result<Self> {
        spawn_stdin_writer(pipe, payload).map(|rx| Self(StreamSlot::Pending(rx)))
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
        Self(StreamSlot::Pending(receiver))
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
    /// Spawn a background reader thread draining `pipe` up to
    /// [`MAX_PROCESS_OUTPUT_BYTES`].
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if spawning the output reader thread fails.
    pub fn from_reader<R: io::Read + Send + 'static>(pipe: R) -> io::Result<Self> {
        spawn_pipe_reader(pipe).map(Self)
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
        (ChildOutputSender(tx), Self(OutputStreamSlot::pending(rx)))
    }

    pub(super) fn into_slot(self) -> OutputStreamSlot {
        self.0
    }
}
