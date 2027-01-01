#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::str::FromStr;
use core::time::Duration;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use symbiote_runtime::{ClockPort as _, ManualClock, SystemClock};
use verin::ClosedSet as _;

use super::{
    Answer, Helpers, MOST_OUTPUT_BYTES, ProbeHelperError, Reads, ReadyPipe, TypedHelperError,
    Waited, read_all, spawn_helper_with_pipe, wait_for, wait_for_with, waited,
};
use crate::runner::{CommandArgs, ProgramName};

fn program(raw: &str) -> ProgramName {
    ProgramName::from_str(raw).expect("valid test program name")
}

fn sh_args(script: &str) -> CommandArgs {
    CommandArgs::from_array(["-c".to_owned(), script.to_owned()]).expect("valid sh args")
}

/// Upper bound longer than any helper unit test may take.
const ENOUGH: Duration = Duration::from_secs(20);

const fn helpers(answer_within: Duration) -> Helpers<SystemClock> {
    Helpers {
        clock: SystemClock::new(),
        answer_within,
        most_stuck: 2,
        stuck: Mutex::new(Vec::new()),
    }
}

fn shell(helpers: &Helpers<SystemClock>, script: &str, reads: Reads) -> io::Result<Answer> {
    helpers.ask(&ProgramName::POSIX_SHELL, &sh_args(script), reads)
}

fn kind<T>(result: &io::Result<T>) -> Option<io::ErrorKind> {
    result.as_ref().err().map(io::Error::kind)
}

fn typed_kind<T>(result: &Result<T, TypedHelperError>) -> Option<ProbeHelperError> {
    result.as_ref().err().map(|err| err.kind)
}

fn typed_io_kind<T>(result: &Result<T, TypedHelperError>) -> Option<io::ErrorKind> {
    result.as_ref().err().map(|err| err.io.kind())
}

fn timed_out_error() -> TypedHelperError {
    TypedHelperError { kind: ProbeHelperError::TimedOut, io: io::ErrorKind::TimedOut.into() }
}

fn wait_until_stuck(helpers: &Helpers<SystemClock>, expected: usize) {
    let started = Instant::now();
    while helpers.still_stuck() != expected {
        assert!(started.elapsed() < ENOUGH, "{} helpers still run", helpers.still_stuck());
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn gives_the_wanted_stream_and_whether_the_helper_succeeded() {
    let helpers = helpers(ENOUGH);
    for (reads, code, text) in [(Reads::Stdout, 0, "out"), (Reads::Stderr, 1, "err")] {
        let script = format!("printf out; printf err >&2; exit {code}");
        let answer = shell(&helpers, &script, reads).ok();
        assert_eq!(answer, Some(Answer { succeeded: code == 0, text: text.to_owned() }));
    }
    assert!(helpers.lock_stuck().is_empty());
}

#[test]
fn more_output_than_a_pipe_holds_is_read() {
    let answer = shell(&helpers(ENOUGH), "/usr/bin/head -c 300000 /dev/zero", Reads::Stdout);
    assert_eq!(answer.ok().map(|answer| answer.text.len()), Some(300_000));
}

/// Kills and reaps any helpers a test leaves in `stuck`, even if an assertion panics.
struct EndsStuck<'a>(&'a Helpers<SystemClock>);

impl Drop for EndsStuck<'_> {
    fn drop(&mut self) {
        for mut child in self.0.lock_stuck().drain(..) {
            let _killed = child.kill();
            let started = Instant::now();
            while started.elapsed() < ENOUGH && matches!(child.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

/// Neither with an open pipe nor with a closed pipe may a hanging helper stall its caller.
#[test]
fn hanging_helper_gives_no_answer_and_is_killed() {
    for (script, limit_ms) in [("exec /bin/sleep 30", 50), ("exec /bin/sleep 30 >&- 2>&-", 2_000)] {
        let helpers = helpers(Duration::from_millis(limit_ms));
        let _ends = EndsStuck(&helpers);
        let started = Instant::now();
        let answer = shell(&helpers, script, Reads::Stdout);
        assert_eq!(kind(&answer), Some(io::ErrorKind::TimedOut), "{script}");
        assert_eq!(helpers.lock_stuck().len(), 1, "{script}");
        wait_until_stuck(&helpers, 0);
        assert!(started.elapsed() < ENOUGH, "{script}");
    }
}

/// A helper that closes its output and exits shortly afterward polls `wait_for` and succeeds.
#[test]
fn helper_that_closes_output_before_exiting_waits_and_succeeds() {
    let helpers = helpers(ENOUGH);
    let answer =
        shell(&helpers, "printf ok; exec >&- 2>&-; /bin/sleep 0.03; exit 0", Reads::Stdout);
    assert_eq!(answer.ok(), Some(Answer { succeeded: true, text: "ok".to_owned() }));
    assert!(helpers.lock_stuck().is_empty());
}

/// A child that has exited for certain; kills and reaps within `ENOUGH` if it stalls.
fn ended_child() -> Option<Child> {
    let mut child = Command::new("/bin/sh")
        .args(["-c", ":"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    while started.elapsed() < ENOUGH {
        match child.try_wait() {
            Ok(Some(status)) => return status.success().then_some(child),
            Ok(None) => std::thread::sleep(Duration::from_millis(1)),
            Err(_) => break,
        }
    }
    let _killed = child.kill();
    let started = Instant::now();
    while started.elapsed() < ENOUGH && matches!(child.try_wait(), Ok(None)) {
        std::thread::sleep(Duration::from_millis(1));
    }
    None
}

/// Descendants can hold the pipe open after the helper exits, so `stop` skips signaling exited children.
#[test]
fn helper_that_ended_without_its_output_is_not_kept() {
    let helpers = helpers(ENOUGH);
    let stopped = ended_child().map(|child| helpers.stop(child));
    assert_eq!(stopped, Some(()));
    assert!(helpers.lock_stuck().is_empty());
}

/// An exit observed only after the deadline has elapsed must not count as an answer.
#[test]
fn end_that_is_seen_after_the_limit_is_no_answer() {
    let clock = ManualClock::new();
    for (looks_again_at_ms, expected) in [(4_999, None), (5_000, Some(ProbeHelperError::TimedOut))]
    {
        let _ = clock.advance_millis(looks_again_at_ms - clock.now().as_millis());
        let in_time = || match clock.now().as_millis() {
            0..5_000 => Ok(()),
            _ => Err(timed_out_error()),
        };
        let ended = ended_child().map(|mut child| wait_for(&mut child, &clock, &in_time));
        assert_eq!(ended.map(|ended| typed_kind(&ended)), Some(expected));
    }
}

/// Waiting for a helper that closed its output enforces the same deadline.
#[test]
fn wait_for_the_end_has_the_same_limit() {
    let helpers = helpers(ENOUGH);
    let _ends = EndsStuck(&helpers);
    let child = Command::new("/bin/sleep")
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    assert!(child.is_ok());
    if let Ok(child) = child {
        helpers.lock_stuck().push(child);
        let ended = helpers
            .lock_stuck()
            .first_mut()
            .map(|child| wait_for(child, &SystemClock::new(), &|| Err(timed_out_error())));
        assert_eq!(ended.map(|ended| typed_kind(&ended)), Some(Some(ProbeHelperError::TimedOut)));
        assert!(helpers.lock_stuck().first_mut().is_some_and(|child| child.kill().is_ok()));
        wait_until_stuck(&helpers, 0);
    }
}

/// `wait_for_with` polls through `None`, maps exit status, and propagates `try_wait` errors.
#[test]
fn wait_for_with_maps_pending_exit_and_error() {
    use std::os::unix::process::ExitStatusExt as _;

    let clock = ManualClock::new();
    let mut steps = VecDeque::from([Ok(None), Ok(Some(std::process::ExitStatus::from_raw(0)))]);
    let ok = wait_for_with(&mut || steps.pop_front().unwrap_or(Ok(None)), &clock, &|| Ok(()));
    assert_eq!(ok.ok().map(|s| s.success()), Some(true));

    let failed = wait_for_with(
        &mut || Ok(Some(std::process::ExitStatus::from_raw(1 << 8))),
        &clock,
        &|| Ok(()),
    );
    assert_eq!(failed.ok().map(|s| s.success()), Some(false));

    let err = wait_for_with(&mut || Err(io::Error::other("wait failed")), &clock, &|| Ok(()));
    assert_eq!(typed_kind(&err), Some(ProbeHelperError::IoFailed));
    assert_eq!(typed_io_kind(&err), Some(io::ErrorKind::Other));
}

/// Only an exit or `ECHILD` releases a tracked helper; other `try_wait` errors keep it counted.
#[test]
fn failed_wait_keeps_the_helper_counted() {
    use std::os::unix::process::ExitStatusExt as _;

    use nix::errno::Errno;

    let not_ours = io::Error::from_raw_os_error(Errno::ECHILD as i32);
    let refused = io::Error::from_raw_os_error(Errno::EPERM as i32);
    for (answer, expected) in [
        (Ok(Some(std::process::ExitStatus::from_raw(0))), Waited::Ended),
        (Ok(None), Waited::Runs),
        (Err(not_ours), Waited::Ended),
        (Err(refused), Waited::Unknown),
        (Err(io::Error::other("unknown")), Waited::Unknown),
    ] {
        assert_eq!(waited(answer), expected);
    }
}

#[test]
fn no_helper_is_started_while_too_many_are_stuck() {
    let helpers = helpers(ENOUGH);
    let _ends = EndsStuck(&helpers);
    let hang = || {
        let child = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        child.map(|child| helpers.lock_stuck().push(child)).is_ok()
    };
    assert!(hang());
    assert!(shell(&helpers, ":", Reads::Stdout).is_ok());
    assert!(hang());
    let refused = shell(&helpers, ":", Reads::Stdout);
    assert!(refused.is_err_and(|error| error.to_string().contains("too many helpers")));
    // Reaping one frees a slot for subsequent helper calls.
    for left in [1, 0] {
        assert!(helpers.lock_stuck().first_mut().is_some_and(|child| child.kill().is_ok()));
        let started = Instant::now();
        while helpers.lock_stuck().len() != left {
            assert!(started.elapsed() < ENOUGH, "the list stays full");
            let _answer = shell(&helpers, ":", Reads::Stdout);
        }
        assert!(shell(&helpers, ":", Reads::Stdout).is_ok());
    }
}

#[test]
fn lock_stuck_recovers_from_poisoned_mutex() {
    let helpers = Arc::new(helpers(ENOUGH));
    let poisoned = Arc::clone(&helpers);
    let handle = std::thread::spawn(move || {
        let _guard = poisoned.stuck.lock();
        assert_eq!(0, 1, "intentional poison for helper stuck-list recovery test");
    });
    assert!(handle.join().is_err());
    assert!(helpers.lock_stuck().is_empty());
}

#[test]
fn missing_helper_is_an_error() {
    let answer =
        helpers(ENOUGH).ask(&program("/no/such/helper"), &CommandArgs::empty(), Reads::Stdout);
    assert_eq!(kind(&answer), Some(io::ErrorKind::NotFound));
}

mod probe_helper_exit_code {
    use super::*;

    #[test]
    fn returns_exit_code_and_propagates_spawn_error() {
        let ok = super::super::probe_helper_exit_code(
            &ProgramName::POSIX_SHELL,
            &sh_args("exit 0"),
            ENOUGH,
        );
        assert_eq!(ok.ok(), Some(Some(0)));
        let err = super::super::probe_helper_exit_code(
            &program("/no/such/helper"),
            &CommandArgs::empty(),
            ENOUGH,
        );
        assert_eq!(kind(&err), Some(io::ErrorKind::NotFound));
        assert!(ProgramName::try_new("/bin/sh\0bad".to_owned()).is_err());
        assert!(CommandArgs::from_array(["-c".to_owned(), "exit \0".to_owned()]).is_err());
    }
}

mod probe_helper_stdout {
    use super::*;

    #[test]
    fn closed_set_round_trips_wire_json_schema_and_error_trait() {
        assert_eq!(ProbeHelperError::COUNT, 5);
        for (idx, &variant) in ProbeHelperError::members().iter().enumerate() {
            assert_eq!(variant.index(), idx);
            assert_eq!(ProbeHelperError::parse(variant.as_str()), Ok(variant));
            assert_eq!(ProbeHelperError::from_str(variant.as_str()), Ok(variant));
            assert_eq!(variant.to_string(), variant.as_str());
            let err_ref: &dyn std::error::Error = &variant;
            assert!(std::error::Error::source(err_ref).is_none());
            assert_eq!(
                serde_json::to_string(&variant)
                    .ok()
                    .and_then(|s| serde_json::from_str::<ProbeHelperError>(&s).ok()),
                Some(variant)
            );
        }
        assert!(ProbeHelperError::parse("unknown").is_err());
        assert!(ProbeHelperError::from_str("unknown").is_err());
        assert!(serde_json::from_str::<ProbeHelperError>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<ProbeHelperError>("123").is_err());
        assert!(schemars::schema_for!(ProbeHelperError).as_object().is_some());
    }

    #[test]
    fn captures_exit_code_stdout_and_classifies_errors_without_string_matching() {
        let empty = CommandArgs::empty();
        let ok = symbiote_adapter_cli::probe_helper_stdout(
            &ProgramName::POSIX_SHELL,
            &sh_args("printf 'hello'; exit 0"),
            ENOUGH,
        );
        assert_eq!(ok, Ok((Some(0), "hello".to_owned())));

        let nonzero = symbiote_adapter_cli::probe_helper_stdout(
            &ProgramName::POSIX_SHELL,
            &sh_args("printf 'partial'; exit 7"),
            ENOUGH,
        );
        assert_eq!(nonzero, Ok((Some(7), "partial".to_owned())));

        let missing =
            symbiote_adapter_cli::probe_helper_stdout(&program("/no/such/helper"), &empty, ENOUGH);
        assert_eq!(missing, Err(ProbeHelperError::SpawnFailed));

        // ENOTDIR (`NotADirectory`) from treating regular file `/bin/sh` as a directory
        // MUST classify as `SpawnFailed`, never `IoFailed`.
        let enotdir = symbiote_adapter_cli::probe_helper_stdout(
            &program("/bin/sh/not-a-dir"),
            &empty,
            ENOUGH,
        );
        assert_eq!(enotdir, Err(ProbeHelperError::SpawnFailed));

        // A program path containing `"wrote too much"` MUST still classify by origin,
        // never by substring matching on the error message.
        let path_with_phrase = symbiote_adapter_cli::probe_helper_stdout(
            &program("/no/such/wrote too much/ps"),
            &empty,
            ENOUGH,
        );
        assert_eq!(path_with_phrase, Err(ProbeHelperError::SpawnFailed));

        let full_helpers = Helpers {
            clock: SystemClock::new(),
            answer_within: ENOUGH,
            most_stuck: 0,
            stuck: Mutex::new(Vec::new()),
        };
        let helper_limit = full_helpers.ask_with_timeout_typed(
            &program("/tmp/wrote too much/ps"),
            &empty,
            Reads::Stdout,
            ENOUGH,
        );
        assert_eq!(typed_kind(&helper_limit), Some(ProbeHelperError::HelperLimitExceeded));

        let pipe_err = spawn_helper_with_pipe(
            Err(io::Error::other("emfile")),
            &program("/no/such/helper"),
            &empty,
            Reads::Stdout,
        );
        assert_eq!(typed_kind(&pipe_err), Some(ProbeHelperError::IoFailed));

        let timed_out = symbiote_adapter_cli::probe_helper_stdout(
            &ProgramName::POSIX_SHELL,
            &sh_args("printf 'x'"),
            Duration::ZERO,
        );
        assert_eq!(timed_out, Err(ProbeHelperError::TimedOut));

        let zero_deadline_manual = Helpers {
            clock: ManualClock::new(),
            answer_within: Duration::ZERO,
            most_stuck: 2,
            stuck: Mutex::new(Vec::new()),
        };
        let exact_zero_timeout = zero_deadline_manual.ask_with_timeout_typed(
            &ProgramName::POSIX_SHELL,
            &sh_args("exit 0"),
            Reads::Stdout,
            Duration::ZERO,
        );
        assert_eq!(typed_kind(&exact_zero_timeout), Some(ProbeHelperError::TimedOut));
    }
}

/// Deterministic scripted [`ReadyPipe`] for `read_all` edge-case testing.
struct Scripted {
    ready: RefCell<VecDeque<io::Result<bool>>>,
    reads: VecDeque<io::Result<usize>>,
}

impl ReadyPipe for Scripted {
    fn is_ready(&self, _wait_ms: u8) -> io::Result<bool> {
        self.ready.borrow_mut().pop_front().unwrap_or(Ok(true))
    }
}

impl io::Read for Scripted {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.reads.pop_front().unwrap_or(Ok(0))?;
        buffer[..read].fill(b'x');
        Ok(read)
    }
}

fn read_scripted(
    ready: Vec<io::Result<bool>>,
    sizes: Vec<io::Result<usize>>,
) -> Result<String, TypedHelperError> {
    let pipe = Scripted { ready: RefCell::new(ready.into()), reads: sizes.into() };
    let asked = Cell::new(0);
    read_all(pipe, &|| {
        asked.set(asked.get() + 1);
        if asked.get() < 10_000 { Ok(()) } else { Err(timed_out_error()) }
    })
}

#[test]
fn interrupted_wait_and_read_go_on_and_other_errors_end() {
    let interrupted = || io::Error::from(io::ErrorKind::Interrupted);
    let text = read_scripted(
        vec![Err(interrupted()), Ok(false), Ok(true)],
        vec![Ok(2), Err(interrupted()), Ok(1), Ok(0)],
    );
    assert_eq!(text.ok().as_deref(), Some("xxx"));
    let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
    for (ready, reads) in [(vec![Err(denied())], vec![]), (vec![], vec![Err(denied())])] {
        let res = read_scripted(ready, reads);
        assert_eq!(typed_kind(&res), Some(ProbeHelperError::IoFailed));
        assert_eq!(typed_io_kind(&res), Some(io::ErrorKind::PermissionDenied));
    }
}

#[test]
fn pipe_that_never_gets_ready_ends_at_the_limit() {
    let never = (0..10_000).map(|_| Ok(false)).collect();
    assert_eq!(typed_kind(&read_scripted(never, vec![])), Some(ProbeHelperError::TimedOut));
}

#[test]
fn output_has_a_limit() {
    let reads = |last: usize| {
        let full = MOST_OUTPUT_BYTES / 8_192 - 1;
        (0..full).map(|_| 8_192).chain([8_191, last]).map(Ok).collect::<Vec<_>>()
    };
    let text = read_scripted(vec![], reads(1));
    assert_eq!(text.ok().map(|text| text.len()), Some(MOST_OUTPUT_BYTES));
    let error = read_scripted(vec![], reads(2));
    assert_eq!(typed_kind(&error), Some(ProbeHelperError::OutputLimitExceeded));
    assert!(error.is_err_and(|error| error.io.to_string().contains("too much")));
}

#[test]
fn missing_helper_answer_never_counts_as_stopped_group() {
    use crate::runner::process_group::resolve_macos_group_probe;

    let result = resolve_macos_group_probe(Err(io::ErrorKind::TimedOut.into()), 42, || {
        Err(io::Error::new(io::ErrorKind::TimedOut, "`/bin/kill` gave no answer"))
    });
    assert_eq!(kind(&result), Some(io::ErrorKind::TimedOut));
}
