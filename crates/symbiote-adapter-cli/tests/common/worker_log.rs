//! A child that has exited with its output waiting in the two pipes.

use std::io;
use std::sync::mpsc;
use std::time::Duration;

#[cfg(unix)]
use symbiote_adapter_cli::ChildOutputSender;
use symbiote_adapter_cli::{
    ChildEnvPolicy, ChildOutputStream, ChildStdinStream, CliFailureDiagnostic, CliProviderConfig,
    CliTimeoutSecs, CliWorkerPort, CommandArgs, CommandSpec, CommandStdin, FakeProcessRunner,
    GroupKillOutcome, GroupProbeStatus, LeaderPollStatus, ManagedChildPort, ProcessControlPort,
    ProcessError, ProcessExit, ProcessOutput, ProcessRunner as _, ProcessSpawner as _, PromptText,
    SpawnedProcess as _, StdProcessRunner, build_command_spec,
};
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, JobId, ROOT_SCOPE_ID};
use symbiote_petri::TransitionId;
use symbiote_runtime::{DispatchedJob, SystemClock, WorkerPort as _, WorkerReport};

/// Streams returned once at process startup.
#[derive(Default)]
pub struct Pipes {
    /// Input delivery result.
    pub stdin: Option<ChildStdinStream>,
    /// Output of the command.
    pub stdout: Option<ChildOutputStream>,
    /// Diagnostic output of the command.
    pub stderr: Option<ChildOutputStream>,
    /// Error to return when spawning or opening a pipe.
    pub fail: Option<Start>,
    /// Notify the caller when the runner reaps the child.
    pub reaped: Option<mpsc::Sender<()>>,
}

/// Stages where the runner can fail before polling.
pub enum Start {
    Spawn,
    Stdin,
    Stdout,
    Stderr,
}

/// Run Codex with both pipes split at the given byte width.
pub fn worker(
    stdout: &[u8],
    stderr: &[u8],
    width: usize,
) -> (StdProcessRunner<SystemClock, Pipes>, CommandSpec) {
    let stream = |bytes: &[u8]| {
        let (tx, stream) = ChildOutputStream::paired();
        for piece in bytes.chunks(width) {
            assert!(tx.send_bytes(piece.to_vec()));
        }
        tx.finish();
        Some(stream)
    };
    with_pipes(Pipes { stdout: stream(stdout), stderr: stream(stderr), ..Pipes::default() })
}

/// Give the runner the supplied streams for one Codex invocation.
pub fn with_pipes(control: Pipes) -> (StdProcessRunner<SystemClock, Pipes>, CommandSpec) {
    let prompt = PromptText::try_new("work".to_owned()).expect("short prompt");
    let spec = build_command_spec(&CliProviderConfig::codex(), &prompt).expect("codex spec");
    (StdProcessRunner::with_clock_and_control(SystemClock::new(), control), spec)
}

/// Short command events that together exceed the full-capture limit.
pub fn long_log(commands: usize, answer: &str) -> String {
    let output = "x".repeat(1000);
    let command = format!(
        r#"{{"type":"item.completed","item":{{"type":"command_execution","aggregated_output":"{output}"}}}}"#
    );
    let mut log = format!("{command}\n").repeat(commands);
    log.push_str(answer);
    log
}

/// Each fails at a different boundary. The plain answer spans many lines, the second
/// line cannot be shortened, and the third has an invalid tag before a long string.
pub fn invalid_lines(extra: usize) -> impl Iterator<Item = (Vec<u8>, &'static str)> {
    let stream = "process output stream exceeded 4194304 byte limit";
    let event = "Codex worker stdout line exceeded 4194304 byte limit";
    let size = 4_194_304 + extra;
    [(b"plain\n".as_slice(), stream), (b"[", event), (b"\xff\"", event)].into_iter().map(
        move |(prefix, error)| {
            let mut line = prefix.to_vec();
            line.resize(size, b'x');
            line.push(b'\n');
            (line, error)
        },
    )
}

/// The first 32 reads fill the queue. Read 33 delivers the final line and tells
/// the test it can start polling. Dropping the reader disconnects the signal.
pub fn full_queue(
    last: &str,
) -> (StdProcessRunner<SystemClock, Pipes>, CommandSpec, mpsc::Receiver<()>) {
    struct Pipe {
        remaining: usize,
        last: Vec<u8>,
        read: mpsc::Sender<()>,
    }

    impl io::Read for Pipe {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.remaining > 0 {
                self.remaining -= 1;
                return b"{\"type\":\"turn.started\"}\n".as_slice().read(buf);
            }
            if self.last.is_empty() {
                return Ok(0);
            }
            let last = core::mem::take(&mut self.last);
            self.read.send(()).expect("test is waiting for last read");
            last.as_slice().read(buf)
        }
    }

    let (read, rx) = mpsc::channel();
    let pipe = Pipe { remaining: 32, last: last.as_bytes().to_vec(), read };
    let stream = ChildOutputStream::from_reader(pipe).expect("start reader");
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(()));
    assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
    let (runner, spec) = with_pipes(Pipes { stdout: Some(stream), ..Pipes::default() });
    (runner.with_timeout(CliTimeoutSecs::const_new::<5>()), spec, rx)
}

/// A descendant holds the pipe open. Only the leader mark proves the answer is complete.
#[cfg(unix)]
pub fn held_open(
    answer: &str,
) -> (StdProcessRunner<SystemClock, Pipes>, CommandSpec, ChildOutputSender) {
    let (tx, stream) = ChildOutputStream::paired();
    assert!(tx.send_bytes(answer.as_bytes().to_vec()));
    assert!(tx.leader_output_was_read());
    let (runner, spec) = with_pipes(Pipes { stdout: Some(stream), ..Pipes::default() });
    (runner.with_timeout(CliTimeoutSecs::const_new::<5>()), spec, tx)
}

/// An exited leader with no descendants.
pub struct Ended {
    reaped: Option<mpsc::Sender<()>>,
}

impl ManagedChildPort for Ended {
    fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
        Ok(LeaderPollStatus::ExitedUnreaped)
    }
    fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
        if let Some(reaped) = self.reaped.take() {
            reaped.send(()).expect("test is waiting for the exit");
        }
        Ok(Some(ProcessExit::SUCCESS))
    }
    fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
        Ok(GroupKillOutcome::NoSuchProcessGroup)
    }
    fn kill_direct_child(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
        Ok(GroupProbeStatus::NoLiveMembers)
    }
}

impl ProcessControlPort for Pipes {
    type Child = Ended;

    fn spawn_child(&mut self, _: &CommandSpec, _: &ChildEnvPolicy) -> io::Result<Ended> {
        if matches!(self.fail, Some(Start::Spawn)) {
            return Err(io::Error::other("spawn"));
        }
        Ok(Ended { reaped: self.reaped.take() })
    }
    fn start_stdin(
        &mut self,
        _: &mut Ended,
        _: &CommandStdin,
    ) -> io::Result<Option<ChildStdinStream>> {
        if matches!(self.fail, Some(Start::Stdin)) {
            return Err(io::Error::other("stdin"));
        }
        Ok(self.stdin.take())
    }
    fn start_stdout(&mut self, _: &mut Ended) -> io::Result<Option<ChildOutputStream>> {
        if matches!(self.fail, Some(Start::Stdout)) {
            return Err(io::Error::other("stdout"));
        }
        Ok(self.stdout.take())
    }
    fn start_stderr(&mut self, _: &mut Ended) -> io::Result<Option<ChildOutputStream>> {
        if matches!(self.fail, Some(Start::Stderr)) {
            return Err(io::Error::other("stderr"));
        }
        Ok(self.stderr.take())
    }
}

/// Run a command that needs all of its output.
pub fn full(stdout: &[u8], stderr: &[u8], width: usize) -> Result<ProcessOutput, ProcessError> {
    let (mut runner, mut spec) = worker(stdout, stderr, width);
    spec.args = CommandArgs::from_array(["diff".to_owned()]).expect("valid arg");
    runner.run(&spec)
}

/// Poll while both pipes remain open, then count the bytes that the runner saw.
pub fn progress(stdout: &[u8], stderr: &[u8], codex: bool) -> u64 {
    let (out, a) = ChildOutputStream::paired();
    let (err, b) = ChildOutputStream::paired();
    let (mut runner, mut spec) =
        with_pipes(Pipes { stdout: Some(a), stderr: Some(b), ..Pipes::default() });
    if !codex {
        spec.args = CommandArgs::empty();
    }
    let mut process = runner.spawn(&spec).expect("scripted process");
    assert!(out.send_bytes(stdout.to_vec()));
    assert!(err.send_bytes(stderr.to_vec()));
    assert_eq!(process.try_wait(), Ok(None));
    let total = process.observed_output_bytes();
    out.finish();
    err.finish();
    assert!(matches!(process.try_wait(), Ok(Some(_))));
    total
}

/// The failure visible to a worker's caller.
pub fn failure(error: ProcessError) -> CliFailureDiagnostic {
    let mut runner = FakeProcessRunner::new();
    let held =
        matches!(error, ProcessError::UnconfirmedTermination(_) | ProcessError::RunnerPanicked);
    runner.push_error(error);
    let mut port = CliWorkerPort::new(CliProviderConfig::agy(), runner, vec![]);
    let job = JobId::const_new::<1>();
    let dispatch = DispatchedJob {
        job_id: job,
        scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<1>(),
        input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
        deadline_epoch_ms: None,
    };
    assert_eq!(port.dispatch(dispatch), Ok(()));
    assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
    let report = port.poll_report();
    if held {
        assert_eq!(report, None);
        return port.held_failure_diagnostic(job).expect("unconfirmed stop");
    }
    let diag = port.failure_diagnostic(job).expect("failed job");
    assert_eq!(report, Some(WorkerReport::Failed { job, reason: diag.reason() }));
    diag.clone()
}

/// Check the terminal result for each way a write can end while polling the output pipes.
pub fn check_streams(detail: &str) {
    use symbiote_adapter_cli::StdinDeliveryState::{ChildExitedEarly, Delivered, NotProvided};
    Pipes::check_drain(detail);
    let run = |pipes| {
        let (mut runner, spec) = with_pipes(pipes);
        runner.run(&spec).map(|output| output.stdin_delivery)
    };
    let input = |stdin| Pipes { stdin: Some(stdin), ..Pipes::default() };
    let error = || ProcessError::IoFailed(detail.to_owned());
    assert_eq!(run(Pipes::default()), Ok(NotProvided));
    for pending in [false, true] {
        for (result, expected) in [
            (Ok(()), Ok(Delivered)),
            (Err(io::ErrorKind::BrokenPipe.into()), Ok(ChildExitedEarly)),
            (Err(io::Error::other(detail.to_owned())), Err(error())),
        ] {
            let stdin = if pending {
                let (tx, rx) = mpsc::channel();
                tx.send(result).expect("live receiver");
                ChildStdinStream::pending(rx)
            } else {
                ChildStdinStream::ready(result)
            };
            assert_eq!(run(input(stdin)), expected);
        }
    }
    let (tx, rx) = mpsc::channel();
    let (mut runner, spec) = with_pipes(input(ChildStdinStream::pending(rx)));
    let mut child = runner.spawn(&spec).expect("scripted child");
    assert_eq!(child.try_wait(), Ok(None));
    drop(tx);
    assert_eq!(
        child.try_wait(),
        Err(ProcessError::IoFailed("stdin stream thread disconnected".to_owned()))
    );
    let (tx, stdout) = ChildOutputStream::paired();
    drop(tx);
    assert_eq!(
        run(Pipes { stdout: Some(stdout), ..Pipes::default() }),
        Err(ProcessError::IoFailed("stdout stream thread disconnected".to_owned()))
    );
    let (tx, stdout) = ChildOutputStream::paired();
    assert!(tx.send_bytes(b"last".to_vec()));
    assert!(tx.leader_output_was_read());
    tx.finish();
    assert_eq!(run(Pipes { stdout: Some(stdout), ..Pipes::default() }), Ok(NotProvided));
    // The leader mark does not close the pipe. A later read can still fail.
    let (tx, stdout) = ChildOutputStream::paired();
    assert!(tx.leader_output_was_read());
    tx.fail(io::Error::other(detail.to_owned()));
    assert_eq!(run(Pipes { stdout: Some(stdout), ..Pipes::default() }), Err(error()));
    for newline in [false, true] {
        let expected = "Codex worker stdout line exceeded 4194304 byte limit";
        let mut data = vec![b'x'; 4_194_305];
        data[0] = b'"';
        if newline {
            data.push(b'\n');
        }
        let (mut runner, spec) = worker(&data, b"", 8192);
        assert_eq!(runner.run(&spec), Err(ProcessError::IoFailed(expected.to_owned())));
    }
    let ready = || Some(ChildOutputStream::ready(vec![]));
    let failed = || Some(ChildOutputStream::ready_error(detail));
    assert_eq!(run(Pipes { stderr: ready(), ..Pipes::default() }), Ok(NotProvided));
    for (stdout, stderr) in
        [(failed(), ready()), (ready(), failed()), (failed(), None), (None, failed())]
    {
        assert_eq!(run(Pipes { stdout, stderr, ..Pipes::default() }), Err(error()));
    }
    let (tx, stdout) = ChildOutputStream::paired();
    let (mut runner, spec) =
        with_pipes(Pipes { stdout: Some(stdout), stderr: ready(), ..Pipes::default() });
    let mut handle = runner.spawn(&spec).expect("scripted child");
    assert_eq!(handle.try_wait(), Ok(None));
    tx.finish();
    assert_eq!(handle.try_wait(), Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "", ""))));
    let (tx, stderr) = ChildOutputStream::paired();
    let (mut runner, spec) =
        with_pipes(Pipes { stdout: ready(), stderr: Some(stderr), ..Pipes::default() });
    let mut handle = runner.spawn(&spec).expect("scripted child");
    assert_eq!(handle.try_wait(), Ok(None));
    tx.fail(io::Error::other(detail.to_owned()));
    assert_eq!(handle.try_wait(), Err(error()));
}

/// The command tag takes the full six bytes per character when Unicode-escaped.
pub fn escaped_command_tag() -> String {
    "command_execution".bytes().fold(String::new(), |mut tag, ch| {
        use std::fmt::Write as _;
        write!(tag, "\\u{ch:04x}").expect("write to string");
        tag
    })
}

/// Poll between reads so the test itself never queues a whole worker log.
pub fn run_with_noise(
    log: &[u8],
    noise: usize,
    width: usize,
) -> Result<ProcessOutput, ProcessError> {
    let (out, stdout) = ChildOutputStream::paired();
    let (err, stderr) = ChildOutputStream::paired();
    let pipes = Pipes { stdout: Some(stdout), stderr: Some(stderr), ..Pipes::default() };
    let clock = std::sync::Arc::new(symbiote_runtime::ManualClock::new());
    let mut runner = StdProcessRunner::with_clock_and_control(clock, pipes);
    let prompt = PromptText::try_new("work".to_owned()).expect("short prompt");
    let spec = build_command_spec(&CliProviderConfig::codex(), &prompt).expect("codex spec");
    let mut child = runner.spawn(&spec)?;
    for chunk in log.chunks(width) {
        assert!(out.send_bytes(chunk.to_vec()));
        assert_eq!(child.try_wait()?, None);
    }
    out.finish();
    for offset in (0..noise).step_by(width) {
        assert!(err.send_bytes(vec![b'.'; width.min(noise - offset)]));
        assert_eq!(child.try_wait()?, None);
    }
    err.finish();
    Ok(child.try_wait()?.expect("both streams ended"))
}

/// The last permitted byte can come on either pipe. Both streams contribute to the limit.
pub fn check_limit(width: usize, count: usize) {
    let answer = r#"{"type":"agent_message","text":"ok"}"#;
    let stdout = long_log(count, answer);
    for extra in [0, 1] {
        let result = run_with_noise(stdout.as_bytes(), 41_943_040 - stdout.len() + extra, width);

        let expected = if extra == 0 {
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, answer, ""))
        } else {
            Err(ProcessError::IoFailed(
                "Codex worker log exceeded 41943040 byte limit (stdout and stderr)".to_owned(),
            ))
        };
        assert_eq!(result, expected);
    }
}

/// Compare the kept event with the gateway on small, complete event streams.
pub fn check_turn(width: usize, text: &str) {
    use symbiote_adapter_cli::{CliProviderKind, extract_cli_assistant_text};

    let answer = format!(r#"{{"type":"agent_message","text":"{text}"}}"#);
    let start = r#"{"type":"turn.started"}"#;
    for log in [
        format!("{answer}\n{{\"type\":\"thread.started\"}}"),
        format!("{answer}\n{{\"type\":\"agent_message\",\"text\":\" \"}}"),
        format!(
            "{answer}\n{{\"type\":\"item.completed\",\"item\":{{\"type\":\"agent_message\",\"text\":\"latest\"}}}}"
        ),
        format!(
            "{answer}\n{{\"type\":\"item.completed\",\"item\":{{\"type\":\"command_execution\"}}}}"
        ),
        format!(
            "{answer}\n{{\"type\":\"item.completed\",\"item\":{{\"type\":\"message\",\"content\":[{{\"text\":\"new\"}}]}}}}"
        ),
        format!("{answer}\n{start}"),
        format!(
            "{start}\n{{\"type\":\"error\",\"message\":\"retry\"}}\n{answer}\n{{\"type\":\"turn.completed\"}}"
        ),
        format!("{answer}\n{{\"type\":\"turn.failed\"}}\n{answer}"),
        answer,
        String::new(),
        "plain".to_owned(),
    ] {
        let (mut runner, spec) = worker(log.as_bytes(), b"", width);
        let kept = runner.run(&spec).expect("bounded log");
        let decode = |input: &str| extract_cli_assistant_text(CliProviderKind::Codex, input);
        assert_eq!(decode(&kept.stdout), decode(&log));
    }
}

/// The worker reports known limits and keeps arbitrary I/O details private.
pub fn check_diagnostics(detail: String) {
    use symbiote_adapter_cli::CliFailureClass;
    let generic = "failed to poll local CLI subprocess";
    let limit = "Codex worker log exceeded 41943040 byte limit (stdout and stderr)";
    for (error, class, summary) in [
        (ProcessError::IoFailed(limit.to_owned()), CliFailureClass::PollFailed, limit),
        (ProcessError::IoFailed(detail.clone()), CliFailureClass::PollFailed, generic),
        (ProcessError::NoScriptedResponse, CliFailureClass::PollFailed, generic),
        (
            ProcessError::UnconfirmedTermination(detail.clone()),
            CliFailureClass::PollFailed,
            generic,
        ),
        (
            ProcessError::IncompleteOutput(detail.clone()),
            CliFailureClass::PollFailed,
            "process output is incomplete",
        ),
        (ProcessError::RunnerPanicked, CliFailureClass::PollFailed, "process runner panicked"),
        (
            ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<1>() },
            CliFailureClass::TimedOut,
            "local CLI subprocess exceeded wall-clock timeout",
        ),
        (
            ProcessError::SpawnFailed { program: "codex".to_owned(), detail },
            CliFailureClass::SpawnFailed,
            "failed to spawn local CLI subprocess",
        ),
        (
            ProcessError::TooManyOrphans,
            CliFailureClass::SpawnFailed,
            "no process was started: too many earlier ones can't be confirmed as stopped",
        ),
    ] {
        let diagnostic = failure(error);
        assert_eq!((diagnostic.class(), diagnostic.summary()), (class, summary));
    }
}

/// A failed stderr setup must release an already blocked stdout reader.
pub fn check_failed_start(last: &str) {
    for (stage, name) in [
        (Start::Spawn, "spawn"),
        (Start::Stdin, "stdin"),
        (Start::Stdout, "stdout"),
        (Start::Stderr, "stderr"),
    ] {
        let (mut runner, spec, reader) = full_queue(last);
        let expected = match stage {
            Start::Spawn => ProcessError::SpawnFailed {
                program: spec.program.as_str().to_owned(),
                detail: name.to_owned(),
            },
            _ => ProcessError::IoFailed(name.to_owned()),
        };
        runner.control_mut().fail = Some(stage);

        let result = runner.run(&spec);
        drop(runner);

        assert_eq!(result, Err(expected));
        assert_eq!(
            reader.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
}

/// A command event above the limit for a line, with much structure outside of its long text.
pub fn command_with_a_long_list(numbers: usize, output: usize) -> String {
    let list = vec!["7"; numbers].join(", ");
    let output = "x".repeat(output);
    format!(
        r#"{{"type":"item.completed","item":{{"numbers":[{list}],"type":"command_execution","aggregated_output":"{output}"}}}}"#
    )
}
