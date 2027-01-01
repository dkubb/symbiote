//! Bounded execution of small system helpers such as `/bin/kill` and `/bin/ps`.
//!
//! Every helper invocation enforces:
//! - an upper time bound (`ANSWER_WITHIN`, 5 s) measured via [`ClockPort`],
//! - a 4 MiB output cap (`MOST_OUTPUT_BYTES`), and
//! - a bounded tracking list of killed helpers that have not yet exited (`MOST_STUCK`, 64),
//!   failing closed when the list is full so stuck OS helpers cannot pile up unboundedly.

use core::time::Duration;
use std::io;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};

use symbiote_runtime::{ClockPort, SystemClock};

use super::output_reader::ReadyPipe;
use super::system_clock;
use super::types::{CommandArgs, ProgramName};

/// Maximum wall-clock wait for a system helper (`/bin/kill`, `/bin/ps`) to answer.
///
/// Helpers normally finish in milliseconds; 5 s leaves wide headroom on heavily loaded hosts
/// while preventing any stuck helper from stalling worker polling indefinitely.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);

/// Maximum output accepted from a helper (4 MiB; `ps` emits ~20 bytes per process).
const MOST_OUTPUT_BYTES: usize = 4 * 1_024 * 1_024;

/// Maximum number of killed helpers still awaiting exit before new helper spawns fail closed.
///
/// Concurrent callers starting helpers at the exact same instant can exceed this limit by at
/// most one per racing thread.
const MOST_STUCK: usize = 64;

static HELPERS: Helpers<SystemClock> = Helpers {
    clock: system_clock(),
    answer_within: ANSWER_WITHIN,
    most_stuck: MOST_STUCK,
    stuck: Mutex::new(Vec::new()),
};

struct Helpers<Clk> {
    clock: Clk,
    answer_within: Duration,
    most_stuck: usize,
    /// Killed helpers that had not exited when last checked.
    stuck: Mutex<Vec<Child>>,
}

/// Which output stream of a system helper the caller reads.
#[derive(Clone, Copy)]
pub(crate) enum Reads {
    Stdout,
    Stderr,
}

/// Closed failure classification returned by [`probe_helper_stdout`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProbeHelperError {
    /// Helper process could not be spawned (including `ENOENT`, `EACCES`, and `ENOTDIR`).
    #[verin(wire = "spawn_failed")]
    SpawnFailed,
    /// Helper did not finish within the requested wall-clock deadline.
    #[verin(wire = "timed_out")]
    TimedOut,
    /// Helper emitted more than the 4 MiB output cap.
    #[verin(wire = "output_limit_exceeded")]
    OutputLimitExceeded,
    /// Too many previously killed helpers are still stuck awaiting exit.
    #[verin(wire = "helper_limit_exceeded")]
    HelperLimitExceeded,
    /// Pipe creation, output reading, or child wait failed with an OS I/O error.
    #[verin(wire = "io_failed")]
    IoFailed,
}

impl std::error::Error for ProbeHelperError {}

/// Internal error pairing a typed [`ProbeHelperError`] category with the underlying
/// [`io::Error`] preserved for `io::Result`-returning callers.
struct TypedHelperError {
    kind: ProbeHelperError,
    io: io::Error,
}

/// Captured exit status and selected output stream from a bounded helper call.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Answer {
    pub(crate) succeeded: bool,
    pub(crate) text: String,
}

/// Run a system helper with bounded wait time, output size, and stuck-child tracking.
///
/// Missing or timed-out answers always return `Err` and must never be interpreted as
/// "the target process or process group is gone".
pub(crate) fn ask(program: &ProgramName, args: &CommandArgs, reads: Reads) -> io::Result<Answer> {
    HELPERS.ask_with_timeout(program, args, reads, HELPERS.answer_within)
}

/// Run a small system helper command with an explicit wall-clock timeout and return its exit code.
///
/// Requires validated NUL-free [`ProgramName`] and [`CommandArgs`] and uses the shared
/// bounded helper runner (4 MiB output cap, max-64 stuck-helper limit, clean environment,
/// and null stdin) so probe helpers outside `symbiote-adapter-cli` cannot block indefinitely.
///
/// # Errors
///
/// Returns an [`io::Error`] (including [`io::ErrorKind::TimedOut`] when `timeout` expires)
/// if the helper cannot be spawned, produces too much output, or fails to exit in time.
pub fn probe_helper_exit_code(
    program: &ProgramName,
    args: &CommandArgs,
    timeout: Duration,
) -> io::Result<Option<i32>> {
    HELPERS
        .ask_with_timeout_raw(program, args, Reads::Stderr, timeout)
        .map(|(status, _)| status.code())
}

/// Run a small system helper command with an explicit wall-clock timeout and
/// return its exit code and captured standard output.
///
/// Requires validated NUL-free [`ProgramName`] and [`CommandArgs`] and uses the
/// shared bounded helper runner (4 MiB output cap, max-64 stuck-helper limit,
/// clean environment, and null stdin) so probe helpers outside
/// `symbiote-adapter-cli` cannot block indefinitely.
///
/// # Errors
///
/// Returns a closed [`ProbeHelperError`] distinguishing spawn failure,
/// wall-clock timeout, 4 MiB output-cap refusal, stuck-helper limit refusal,
/// and other OS I/O errors without string-matching error messages.
pub fn probe_helper_stdout(
    program: &ProgramName,
    args: &CommandArgs,
    timeout: Duration,
) -> Result<(Option<i32>, String), ProbeHelperError> {
    HELPERS
        .ask_with_timeout_typed(program, args, Reads::Stdout, timeout)
        .map(|(status, stdout)| (status.code(), stdout))
        .map_err(|err| err.kind)
}

impl<Clk: ClockPort> Helpers<Clk> {
    #[cfg(test)]
    fn ask(&self, program: &ProgramName, args: &CommandArgs, reads: Reads) -> io::Result<Answer> {
        self.ask_with_timeout(program, args, reads, self.answer_within)
    }

    fn ask_with_timeout(
        &self,
        program: &ProgramName,
        args: &CommandArgs,
        reads: Reads,
        answer_within: Duration,
    ) -> io::Result<Answer> {
        self.ask_with_timeout_raw(program, args, reads, answer_within)
            .map(|(status, text)| Answer { succeeded: status.success(), text })
    }

    fn ask_with_timeout_raw(
        &self,
        program: &ProgramName,
        args: &CommandArgs,
        reads: Reads,
        answer_within: Duration,
    ) -> io::Result<(ExitStatus, String)> {
        self.ask_with_timeout_typed(program, args, reads, answer_within).map_err(|err| err.io)
    }

    fn ask_with_timeout_typed(
        &self,
        program: &ProgramName,
        args: &CommandArgs,
        reads: Reads,
        answer_within: Duration,
    ) -> Result<(ExitStatus, String), TypedHelperError> {
        if self.still_stuck() >= self.most_stuck {
            let detail = format!("too many helpers are stuck to start `{program}`");
            return Err(TypedHelperError {
                kind: ProbeHelperError::HelperLimitExceeded,
                io: io::Error::other(detail),
            });
        }
        let started = self.clock.now();
        let (pipe, mut child) = spawn_helper_with_pipe(io::pipe(), program, args, reads)?;
        let in_time = || {
            let waited_ms = self.clock.now().saturating_duration_since(started);
            if Duration::from_millis(waited_ms) < answer_within {
                Ok(())
            } else {
                Err(TypedHelperError {
                    kind: ProbeHelperError::TimedOut,
                    io: io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("`{program}` gave no answer"),
                    ),
                })
            }
        };
        let answer = read_all(pipe, &in_time).and_then(|text| {
            wait_for(&mut child, &self.clock, &in_time).map(|status| (status, text))
        });
        if answer.is_err() {
            self.stop(child);
        }
        answer
    }

    /// Kill a helper that failed to answer in time and track it until it exits.
    ///
    /// If the helper has already exited (or is no longer our child), no signal is sent.
    fn stop(&self, mut child: Child) {
        if waited(child.try_wait()) != Waited::Ended {
            let _killed = child.kill();
            self.lock_stuck().push(child);
        }
    }

    fn lock_stuck(&self) -> MutexGuard<'_, Vec<Child>> {
        self.stuck.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reap any tracked helpers that have exited and return the count still stuck.
    fn still_stuck(&self) -> usize {
        let mut stuck = self.lock_stuck();
        stuck.retain_mut(|child| waited(child.try_wait()) != Waited::Ended);
        stuck.len()
    }
}

/// Classification of a non-blocking `Child::try_wait` result for a helper process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Waited {
    /// Exited or `ECHILD` (no longer our child, so its PID may be reused and gets no signal).
    Ended,
    /// Still running.
    Runs,
    /// `try_wait` failed with another OS error; keep tracking and re-check later.
    Unknown,
}

fn waited(answer: io::Result<Option<ExitStatus>>) -> Waited {
    use nix::errno::Errno;

    match answer {
        Ok(Some(_)) => Waited::Ended,
        Ok(None) => Waited::Runs,
        Err(error) if error.raw_os_error().map(Errno::from_raw) == Some(Errno::ECHILD) => {
            Waited::Ended
        }
        Err(_) => Waited::Unknown,
    }
}

fn spawn_helper_with_pipe(
    pipe: io::Result<(io::PipeReader, io::PipeWriter)>,
    program: &ProgramName,
    args: &CommandArgs,
    reads: Reads,
) -> Result<(io::PipeReader, Child), TypedHelperError> {
    let (reader, writer) = match pipe {
        Ok(pair) => pair,
        Err(io) => return Err(TypedHelperError { kind: ProbeHelperError::IoFailed, io }),
    };
    let (stdout, stderr) = match reads {
        Reads::Stdout => (Stdio::from(writer), Stdio::null()),
        Reads::Stderr => (Stdio::null(), Stdio::from(writer)),
    };
    // `command` drops here along with our write end of the pipe.
    #[expect(
        clippy::disallowed_methods,
        reason = "bounded helper runner is the designated OS Command::new composition root for timeout- and byte-capped helpers"
    )]
    let mut command = Command::new(program.as_str());
    let _ = command.env_clear().args(args.as_slice()).stdin(Stdio::null());
    match command.stdout(stdout).stderr(stderr).spawn() {
        Ok(child) => Ok((reader, child)),
        Err(io) => Err(TypedHelperError { kind: ProbeHelperError::SpawnFailed, io }),
    }
}

fn read_all(
    mut pipe: impl ReadyPipe,
    in_time: &dyn Fn() -> Result<(), TypedHelperError>,
) -> Result<String, TypedHelperError> {
    let mut text = Vec::new();
    let mut buffer = [0; 8_192];
    loop {
        in_time()?;
        let read = pipe
            .is_ready(100)
            .and_then(|ready| if ready { pipe.read(&mut buffer).map(Some) } else { Ok(None) });
        match read {
            Ok(Some(0)) => return Ok(String::from_utf8_lossy(&text).into_owned()),
            Ok(Some(read)) if text.len() + read > MOST_OUTPUT_BYTES => {
                return Err(TypedHelperError {
                    kind: ProbeHelperError::OutputLimitExceeded,
                    io: io::Error::other("a helper wrote too much"),
                });
            }
            Ok(Some(read)) => text.extend_from_slice(&buffer[..read]),
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(TypedHelperError { kind: ProbeHelperError::IoFailed, io: error });
            }
        }
    }
}

/// Wait for a helper that has closed its output stream to exit within the remaining budget.
///
/// The deadline check runs *after* `try_wait` so an exit observed only after the deadline
/// expires never counts as an answer.
fn wait_for(
    child: &mut Child,
    clock: &dyn ClockPort,
    in_time: &dyn Fn() -> Result<(), TypedHelperError>,
) -> Result<ExitStatus, TypedHelperError> {
    wait_for_with(&mut || child.try_wait(), clock, in_time)
}

fn wait_for_with(
    try_wait: &mut dyn FnMut() -> io::Result<Option<ExitStatus>>,
    clock: &dyn ClockPort,
    in_time: &dyn Fn() -> Result<(), TypedHelperError>,
) -> Result<ExitStatus, TypedHelperError> {
    loop {
        let ended = try_wait();
        in_time()?;
        match ended.map_err(|io| TypedHelperError { kind: ProbeHelperError::IoFailed, io })? {
            None => clock.sleep(Duration::from_millis(1)),
            Some(status) => return Ok(status),
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/helper.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/helper.rs"]
mod proptests;
