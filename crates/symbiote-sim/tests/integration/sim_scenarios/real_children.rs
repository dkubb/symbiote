//! Real child processes that do something different for each seed.
//!
//! `runner_contract` kills and cancels real children, but they all print next to nothing. Here
//! the seed writes a small shell program: it prints pieces of any size on both streams, some of
//! them no UTF-8, reads its input, a part of it or nothing, sends it back, leaves a descendant
//! that may hold the pipes open, and ends with any exit code or by a signal. `StdProcessRunner`
//! runs it in one of four ways.
//!
//! What the program does is known before it runs, so that nothing here depends on how fast the
//! machine is:
//! - the exit and the decoded output are the ones of the program. The runner promises this only
//!   for stdout. So stderr may lack its end if a descendant holds the pipes, and otherwise a
//!   program whose stderr was cut off runs again, until it was not;
//! - input counts as delivered if the program read it all, and as cut off if it left more than
//!   any pipe holds;
//! - one byte over the limit of a stream is an error, and the limit itself is not;
//! - neither the program nor its descendant is left when the run is over.
//!
//! A descendant ends by itself soon after its files are gone, so that a check that fails leaves
//! nothing behind.

use core::fmt::Write as _;
use core::str::FromStr as _;
use core::time::Duration;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use symbiote_adapter_cli::{
    CommandArgs, CommandSpec, CommandStdin, ExitCode, ProcessError, ProcessExit, ProcessOutput,
    ProcessRunner as _, ProcessSpawner, ProgramName, SpawnedProcess as _, StdProcessRunner,
    StdinDeliveryState, ThreadedProcessSpawner, probe_helper_exit_code,
};
use symbiote_runtime::{ClockPort as _, SystemClock};
use symbiote_sim::{SimError, SimRng};

use crate::runner_contract::{Patience, Scratch, check, fail};

const PROGRAMS: usize = 3;
/// The specified limit of one output stream, not taken from the runner.
const OUTPUT_LIMIT: usize = 4_194_304;
/// More than any pipe holds, and than a program reads ahead.
const MORE_THAN_A_PIPE: usize = 1_300_000;
const SMALL: usize = 200;
/// How often a program may run until a run says something. On a loaded machine about one run in
/// 25 with a descendant says nothing.
const MOST_RUNS: usize = 10;
/// The length of one numbered block of a large piece.
const BLOCK: usize = 8;

/// What a program did, noted after the checks for it have passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Case {
    Exited,
    Signaled,
    MoreThanAPipe,
    AtLimit,
    OverLimit,
    NoUtf8,
    Echoed,
    InputRead,
    InputCutOff,
    DescendantHoldsPipes,
    DescendantAlone,
    NotStarted,
    Run,
    RunCancellable,
    Spawned,
    Threaded,
}

const CASES: [Case; 16] = [
    Case::Exited,
    Case::Signaled,
    Case::MoreThanAPipe,
    Case::AtLimit,
    Case::OverLimit,
    Case::NoUtf8,
    Case::Echoed,
    Case::InputRead,
    Case::InputCutOff,
    Case::DescendantHoldsPipes,
    Case::DescendantAlone,
    Case::NotStarted,
    Case::Run,
    Case::RunCancellable,
    Case::Spawned,
    Case::Threaded,
];

const WAYS: [Case; 4] = [Case::Run, Case::RunCancellable, Case::Spawned, Case::Threaded];

/// What became of the input of a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Input {
    None,
    /// It reads everything.
    Read,
    /// It leaves so much that it can't be delivered.
    CutOff,
    /// It leaves some, which may be in the pipe or not.
    Open,
}

/// A program, and what must come from it.
#[derive(Debug)]
struct Program {
    script: String,
    stdin: String,
    input: Input,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit: ProcessExit,
    /// If a descendant is left behind, and if it holds the pipes.
    descendant: Option<bool>,
    /// The cases that a run which is not refused has shown.
    cases: Vec<Case>,
}

/// A text of about `len` bytes, some of them in characters of more than one byte.
fn text(rng: &mut SimRng, len: usize) -> String {
    let piece = ["x", "ab ", "é", "€1", "\n"][rng.next_usize_below(5)];
    piece.repeat(len / piece.len() + 1)
}

/// How much to print: often around the size of a read or of a pipe.
fn size(rng: &mut SimRng) -> usize {
    match rng.next_usize_below(20) {
        0..=13 => rng.next_usize_below(SMALL),
        14 | 15 => 8_190 + rng.next_usize_below(5),
        16 | 17 => 65_534 + rng.next_usize_below(5),
        18 => 65_536 + rng.next_usize_below(200_000),
        _ => MORE_THAN_A_PIPE,
    }
}

impl Program {
    fn draw(rng: &mut SimRng) -> Self {
        let mut program = Self {
            script: "echo $$ > \"$1\"; ".to_owned(),
            stdin: String::new(),
            input: Input::None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            exit: ProcessExit::SUCCESS,
            descendant: None,
            cases: Vec::new(),
        };
        let steps = 1 + rng.next_usize_below(4);
        let input_at = rng.next_usize_below(steps);
        for step in 0..steps {
            if step == input_at && rng.chance_percent(60) {
                program.handle_input(rng);
            }
            let is_err = rng.chance_percent(40);
            if rng.chance_percent(25) {
                // A byte that never starts a character, and the first two bytes of `€`.
                program.print(is_err, "printf 'a\\377b\\342\\202'", b"a\xffb\xe2\x82");
                program.cases.push(Case::NoUtf8);
            }
            program.print_len(is_err, size(rng));
        }
        if rng.chance_percent(6) {
            // Fill one stream to its limit, or one byte over it.
            let is_err = rng.chance_percent(30);
            let printed = if is_err { program.stderr.len() } else { program.stdout.len() };
            let left = OUTPUT_LIMIT.saturating_sub(printed);
            program.print_len(is_err, left + usize::from(rng.chance_percent(50)));
        }
        if rng.chance_percent(35) {
            // The runner waits up to 750 ms for one that holds the pipes, so they are rare.
            let holds = rng.chance_percent(20);
            let to = if holds { "" } else { " >/dev/null 2>&1" };
            program.script.push_str("(while [ -e \"$1\" ]; do sleep 1; done)");
            let _ = write!(program.script, "{to} & echo $! > \"$2\"; ");
            program.descendant = Some(holds);
            let case = if holds { Case::DescendantHoldsPipes } else { Case::DescendantAlone };
            program.cases.push(case);
        }
        program.end(rng);
        let streams = [program.stdout.len(), program.stderr.len()];
        if streams.iter().any(|len| *len >= MORE_THAN_A_PIPE) {
            program.cases.push(Case::MoreThanAPipe);
        }
        if streams.contains(&OUTPUT_LIMIT) {
            program.cases.push(Case::AtLimit);
        }
        program
    }

    /// Let the program read all, some or none of its input, or send it back.
    fn handle_input(&mut self, rng: &mut SimRng) {
        /// How much of the input `head` reads.
        const PART: usize = 10;
        let (command, reads) = match rng.next_usize_below(5) {
            0 | 1 => ("cat; ", usize::MAX),
            2 => ("cat >/dev/null; ", usize::MAX),
            3 => ("head -c 10 >/dev/null; ", PART),
            _ => ("exec 0<&-; ", 0),
        };
        let is_large = reads <= PART && rng.chance_percent(40);
        let len = if is_large { MORE_THAN_A_PIPE } else { 1 + size(rng) };
        self.stdin = text(rng, len);
        self.script.push_str(command);
        if command == "cat; " {
            self.stdout.extend_from_slice(self.stdin.as_bytes());
            self.cases.push(Case::Echoed);
        }
        self.input = if self.stdin.len() <= reads {
            self.cases.push(Case::InputRead);
            Input::Read
        } else if self.stdin.len() >= MORE_THAN_A_PIPE {
            self.cases.push(Case::InputCutOff);
            Input::CutOff
        } else {
            Input::Open
        };
    }

    /// Run `command`, which prints `bytes`, on one of the streams.
    fn print(&mut self, is_err: bool, command: &str, bytes: &[u8]) {
        let (stream, to) = if is_err { (&mut self.stderr, " >&2") } else { (&mut self.stdout, "") };
        let _ = write!(self.script, "{command}{to}; ");
        stream.extend_from_slice(bytes);
    }

    /// Print `len` bytes: numbered blocks, so that none can be lost, doubled or swapped unseen,
    /// and a rest that the shell prints itself.
    fn print_len(&mut self, is_err: bool, len: usize) {
        let blocks = if len < SMALL { 0 } else { len / BLOCK };
        if blocks > 0 {
            let printed = if is_err { self.stderr.len() } else { self.stdout.len() };
            // No number comes twice in one stream.
            let first = printed.div_ceil(BLOCK);
            let end = first + blocks;
            let command = format!(
                "awk 'BEGIN {{ for (i = {first}; i < {end}; i++) printf \"%07d\\n\", i }}'"
            );
            let mut bytes = String::with_capacity(blocks * BLOCK);
            for block in first..end {
                let _ = writeln!(bytes, "{block:07}");
            }
            self.print(is_err, &command, bytes.as_bytes());
        }
        let rest = "y".repeat(len - blocks * BLOCK);
        self.print(is_err, &format!("printf %s '{rest}'"), rest.as_bytes());
    }

    fn end(&mut self, rng: &mut SimRng) {
        if rng.chance_percent(25) {
            let signal = ["KILL", "TERM", "HUP"][rng.next_usize_below(3)];
            let _ = write!(self.script, "kill -{signal} $$; sleep 5");
            self.exit = ProcessExit::Signaled;
            self.cases.push(Case::Signaled);
        } else {
            let any = u8::try_from(rng.next_usize_below(256)).unwrap_or(0);
            let code = if rng.chance_percent(50) { 0 } else { any };
            let _ = write!(self.script, "exit {code}");
            self.exit = ProcessExit::Exited(ExitCode::from(code));
            self.cases.push(Case::Exited);
        }
    }

    /// Whether stderr is the one of the program, or a start of it. Its only characters of more
    /// than one byte are no UTF-8, and a part of one decodes to the same as the whole one.
    fn starts_as(&self, stderr: &str) -> bool {
        String::from_utf8_lossy(&self.stderr).starts_with(stderr)
    }

    /// Whether this run says nothing about the runner, so that the program must run again.
    fn must_run_again(&self, ran: &Result<ProcessOutput, ProcessError>) -> bool {
        match ran {
            // The answer was lost because the killed descendant took long to go, as on a loaded
            // machine.
            //
            // Known flaw: `T-BUG-SLOW-DESCENDANT-LOSES-ANSWER`. Remove this with the fix.
            Err(ProcessError::IoFailed(text)) => {
                self.descendant.is_some()
                    && text == "live process group members remained after termination signal"
            }
            // The reader of stderr had no time before the wait for it was over.
            Ok(output) => {
                self.descendant != Some(true)
                    && output.stderr != String::from_utf8_lossy(&self.stderr)
                    && self.starts_as(&output.stderr)
            }
            Err(_) => false,
        }
    }

    /// Compare a run with what the program does. Gives the cases that this has shown.
    fn judge(self, ran: Result<ProcessOutput, ProcessError>) -> Result<Vec<Case>, SimError> {
        if self.stdout.len() > OUTPUT_LIMIT || self.stderr.len() > OUTPUT_LIMIT {
            let told = format!("process output stream exceeded {OUTPUT_LIMIT} byte limit");
            // It may add that a process was still there after the first kill.
            let is_told = matches!(ran, Err(ProcessError::IoFailed(text)) if text.contains(&told));
            check(is_told, "children_limit_not_kept")?;
            return Ok(vec![Case::OverLimit]);
        }
        let output = ran.map_err(|err| fail(name_of(&err)))?;
        check(output.exit == self.exit, "children_exit")?;
        check(output.stdout == String::from_utf8_lossy(&self.stdout), "children_stdout")?;
        let is_right = if self.descendant == Some(true) {
            self.starts_as(&output.stderr)
        } else {
            output.stderr == String::from_utf8_lossy(&self.stderr)
        };
        check(is_right, "children_stderr")?;
        let is_right = match self.input {
            Input::None => output.stdin_delivery == StdinDeliveryState::NotProvided,
            Input::Read => output.stdin_delivery == StdinDeliveryState::Delivered,
            Input::CutOff => output.stdin_delivery == StdinDeliveryState::ChildExitedEarly,
            Input::Open => output.stdin_delivery != StdinDeliveryState::NotProvided,
        };
        check(is_right, "children_input")?;
        Ok(self.cases)
    }
}

/// Name an error that no program here may cause, because a failure on a loaded machine may not
/// come back.
fn name_of(err: &ProcessError) -> &'static str {
    match err {
        ProcessError::SpawnFailed { .. } => "children_spawn_failed",
        ProcessError::TooManyOrphans => "children_too_many_orphans",
        ProcessError::IoFailed(text) if text.contains("stdin write did not complete") => {
            "children_input_not_settled"
        }
        ProcessError::IoFailed(text) if text.contains("exceeded") => "children_limit_too_early",
        ProcessError::IoFailed(_) => "children_io_failed",
        ProcessError::TimedOut { .. } => "children_timed_out",
        ProcessError::UnconfirmedTermination(_) => "children_stop_unconfirmed",
        ProcessError::IncompleteOutput(_) => "children_output_incomplete",
        ProcessError::NoScriptedResponse => "children_cancelled",
        ProcessError::RunnerPanicked => "children_runner_panicked",
    }
}

/// Wait for the end of a child that was started in the background. After an error it is killed
/// until that is confirmed, as a worker does.
fn wait<S: ProcessSpawner>(
    spawner: &mut S,
    spec: &CommandSpec,
) -> Result<Result<ProcessOutput, ProcessError>, SimError> {
    let mut child = match spawner.spawn(spec) {
        Ok(child) => child,
        Err(err) => return Ok(Err(err)),
    };
    let patience = Patience::new("children_never_ended");
    loop {
        match child.try_wait() {
            Ok(Some(output)) => return Ok(Ok(output)),
            Err(err) => {
                while child.kill().is_err() {
                    patience.check()?;
                    SystemClock::new().sleep(Duration::from_millis(1));
                }
                return Ok(Err(err));
            }
            Ok(None) => {
                patience.check()?;
                SystemClock::new().sleep(Duration::from_millis(1));
            }
        }
    }
}

/// Exits with 1 if the process `$1` runs, and with 0 if it is gone or a zombie that nobody has
/// asked for yet. The shell must find itself too, so that a `ps` that fails is no proof. It asks
/// for one process at a time, because macOS looks at all of them for two.
const PROBE: &str = "[ -n \"$(ps -o stat= -p $$)\" ] || exit 3; \
    case $(ps -o stat= -p \"$1\") in ''|Z*) exit 0;; esac; exit 1";

/// Check that the process whose ID is in `file` is gone. Returns `false` if there is no ID,
/// because the program never came that far.
fn is_gone(file: &Path, field: &'static str) -> Result<bool, SimError> {
    let pid = std::fs::read_to_string(file).unwrap_or_default();
    if pid.trim().is_empty() {
        return Ok(false);
    }
    let limit = Duration::from_secs(60);
    let code = probe_helper_exit_code("/bin/sh", &["-c", PROBE, "sh", pid.trim()], limit)
        .map_err(|_| fail("children_no_ps"))?;
    check(matches!(code, Some(0 | 1)), "children_no_ps")?;
    check(code == Some(0), field)?;
    Ok(true)
}

/// Run a program in a directory of its own, and check that nothing of it is left.
fn run_once(
    program: &Program,
    way: usize,
    is_missing: bool,
) -> Result<Result<ProcessOutput, ProcessError>, SimError> {
    let fixture = "children_fixture";
    let dir = Scratch::new().ok_or_else(|| fail(fixture))?;
    let path = |name: &str| dir.path().join(name);
    let text = |name: &str| path(name).to_string_lossy().into_owned();
    let name = if is_missing { text("missing") } else { "/bin/sh".to_owned() };
    let args = ["-c", &program.script, "sh", &text("child"), &text("descendant")];
    let spec = CommandSpec {
        program: ProgramName::from_str(&name).map_err(|_| fail(fixture))?,
        args: CommandArgs::try_new(args.map(str::to_owned).to_vec()).map_err(|_| fail(fixture))?,
        stdin: CommandStdin::try_new(program.stdin.clone()).map_err(|_| fail(fixture))?,
        working_dir: None,
    };
    let mut runner = StdProcessRunner::new();
    let ran = match way {
        0 => runner.run(&spec),
        1 => runner
            .run_cancellable(&spec, &AtomicBool::new(false))
            .and_then(|ran| ran.ok_or(ProcessError::NoScriptedResponse)),
        2 => wait(&mut runner, &spec)?,
        _ => wait(&mut ThreadedProcessSpawner::new(runner), &spec)?,
    };
    let has_run = is_gone(&path("child"), "children_child_left")?;
    let has_left = is_gone(&path("descendant"), "children_descendant_left")?;
    check(has_run != is_missing, "children_ran_or_not")?;
    // A program over the limit may be killed before it starts its descendant.
    let must_leave = program.descendant.is_some() && ran.is_ok();
    check(has_left || !must_leave, "children_no_descendant")?;
    Ok(ran)
}

/// Run one program, more than once if a run says nothing.
fn run_program(rng: &mut SimRng) -> Result<Vec<Case>, SimError> {
    let program = Program::draw(rng);
    let is_missing = rng.chance_percent(5);
    let way = rng.next_usize_below(WAYS.len());
    let mut ran = run_once(&program, way, is_missing)?;
    for _ in 1..MOST_RUNS {
        if program.must_run_again(&ran) {
            ran = run_once(&program, way, is_missing)?;
        }
    }
    check(!program.must_run_again(&ran), "children_never_a_whole_run")?;
    if is_missing {
        check(matches!(ran, Err(ProcessError::SpawnFailed { .. })), "children_not_missing")?;
        return Ok(vec![Case::NotStarted]);
    }
    let mut cases = program.judge(ran)?;
    cases.push(WAYS[way]);
    Ok(cases)
}

/// Run seeded shell programs as real children. Gives how often each case was shown.
pub(crate) fn run_real_children_chaos(seed: u64) -> Result<BTreeMap<Case, usize>, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x0c41_1d7e);
    let mut shown = BTreeMap::new();
    for _ in 0..PROGRAMS {
        for case in run_program(&mut rng)? {
            *shown.entry(case).or_insert(0) += 1;
        }
    }
    Ok(shown)
}

/// The seeds together reach each case.
///
/// Bound to `spec/features/sim.feature` (`@SIM-44`).
#[test]
fn real_children_do_what_their_seed_says() {
    let mut total = BTreeMap::new();
    for seed in [10_u64, 52, 441] {
        let shown = run_real_children_chaos(seed);
        assert!(shown.is_ok(), "real children seed {seed}: {shown:?}");
        for (case, count) in shown.unwrap_or_default() {
            *total.entry(case).or_insert(0) += count;
        }
    }
    assert!(CASES.iter().all(|case| total.contains_key(case)), "{total:?}");
}
