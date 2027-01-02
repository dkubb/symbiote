//! Generate the answer with the log. Only the bytes kept by the runner go to the gateway.

use std::io;
use std::sync::Arc;

use serde_json::json;
use symbiote_adapter_cli::{
    ChildEnvPolicy, ChildOutputStream, ChildStdinStream, CliGatewayError, CliProviderConfig,
    CliProviderKind, CommandSpec, CommandStdin, ProcessControlPort, ProcessError, ProcessExit,
    ProcessOutput, ProcessSpawner as _, SpawnedProcess as _, StdProcessRunner, build_command_spec,
    extract_cli_assistant_text,
};
use symbiote_sim::{SimChildScript, SimClock, SimManagedChild, SimProcessControlPort, SimRng};

const MIB: usize = 1 << 20;
const LARGE_CHUNK: usize = 16 * 1024;
const START: &str = r#"{"type":"turn.started"}"#;
const DONE: &str = r#"{"type":"turn.completed"}"#;
const OLD: &str = r#"{"type":"agent_message","text":"old"}"#;
const RETRY: &str = r#"{"type":"error","message":"retry"}"#;

#[derive(Debug, PartialEq, Eq)]
enum Expected {
    Answer { wire: String, text: String },
    Error(CliGatewayError),
    Malformed,
    Limit(&'static str),
}

#[derive(Debug, PartialEq, Eq)]
struct Log {
    stdout: String,
    stderr_bytes: usize,
    expected: Expected,
}

fn message(seed: u64, text: &str) -> String {
    match seed % 3 {
        0 => json!({"type":"agent_message","text":text}),
        1 => json!({"type":"item.completed","item":{"type":"agent_message","text":text}}),
        _ => json!({"type":"item.completed","item":{"type":"message",
            "content":[{"text":&text[..1]},{"text":&text[1..]}]}}),
    }
    .to_string()
}

fn short_log(seed: u64) -> Log {
    let mut rng = SimRng::from_u64(seed);
    let end = if rng.chance_percent(50) { "\r\n" } else { "\n" };
    let sep = end.repeat(1 + rng.next_usize_below(3));
    let tail = if rng.chance_percent(50) { end } else { "" };
    let previous = format!("{START}{sep}{OLD}{sep}{DONE}{sep}").repeat(1 + rng.next_usize_below(3));
    let turn = format!("{previous}{START}{sep}");
    let text = format!("answer {seed} 🦀 \"quoted\" \\path\nnext");
    let wire = message(seed, &text);
    let answer = Expected::Answer { wire: wire.clone(), text };
    let (body, expected) = match seed % 16 {
        0 => (wire, answer),
        1 => (format!("{wire}{sep}{RETRY}{sep}{DONE}"), answer),
        2 => (format!("{turn}{RETRY}{sep}{wire}{sep}{DONE}"), answer),
        3 => (format!("{turn}{OLD}{sep}{wire}"), answer),
        4 => (
            format!("{turn}{wire}{sep}{START}"),
            Expected::Error(CliGatewayError::MissingAssistantText),
        ),
        5 => (
            format!("{turn}{RETRY}{sep}{wire}"),
            Expected::Error(CliGatewayError::ProviderReportedError("retry".into())),
        ),
        6 => {
            let failed = r#"{"type":"turn.failed","error":{"message":"stopped"}}"#;
            (
                format!("{turn}{wire}{sep}{failed}{sep}{OLD}{sep}{DONE}"),
                Expected::Error(CliGatewayError::ProviderReportedError("stopped".into())),
            )
        }
        kind @ 7..=9 => {
            let broken = match kind {
                7 => "{broken",
                8 => "[]",
                _ => r#"{"type":"error","type":"turn.completed"}"#,
            };
            (format!("{turn}{wire}{sep}{broken}{sep}{OLD}"), Expected::Malformed)
        }
        10 => {
            let plain = format!("plain {seed}{sep}  second line{end}{OLD}");
            (plain.clone(), Expected::Answer { wire: format!("{plain}{tail}"), text: plain })
        }
        11 => (String::new(), Expected::Error(CliGatewayError::EmptyOutput)),
        12 => {
            let blank = r#"{"type":"agent_message","text":" "}"#;
            (format!("{turn}{wire}{sep}{blank}"), answer)
        }
        13 => {
            let command =
                r#"{"type":"item.completed","item":{"type":"command_execution","text":"ignore"}}"#;
            (format!("{turn}{wire}{sep}{command}"), answer)
        }
        14 => (
            format!("{RETRY}{sep}{START}{sep}{wire}"),
            Expected::Error(CliGatewayError::ProviderReportedError("retry".into())),
        ),
        _ => (format!("{turn}{wire}"), answer),
    };
    Log { stdout: format!("{sep}{body}{tail}"), stderr_bytes: rng.next_usize_below(512), expected }
}

fn long_command(seed: u64) -> Log {
    // Keep splitting escapes across reads even after the line exceeds the buffer.
    let escaped = r#"\"x\"\\"#;
    let output = escaped.repeat((4 * MIB + 4 * LARGE_CHUNK).div_ceil(escaped.len()));
    let command = format!(
        r#"{{"item": {{"aggregated_output":"{output}", "type":"command_execution"}}, "type":"item.completed"}}"#
    );
    let text = format!("answer {seed}");
    let wire = message(seed, &text);
    let stdout = if seed.is_multiple_of(2) {
        format!("{OLD}\r\n{command}\r\n{wire}")
    } else {
        format!("{wire}\n{command}")
    };
    Log { stdout, stderr_bytes: 8193, expected: Expected::Answer { wire, text } }
}

fn long_answer(seed: u64) -> Log {
    let text = "x".repeat(4 * MIB + 1);
    Log {
        stdout: format!("{OLD}\n{}", message(seed, &text)),
        stderr_bytes: 100,
        expected: Expected::Limit("Codex worker stdout line exceeded 4194304 byte limit"),
    }
}

fn long_log(seed: u64) -> Log {
    let mut log = long_command(seed);
    log.stderr_bytes = 40 * MIB + 1 - log.stdout.len();
    log.expected =
        Expected::Limit("Codex worker log exceeded 41943040 byte limit (stdout and stderr)");
    log
}

// A ready buffer would bypass streaming capture. Hand the runner the receiving ends instead.
struct Pipes {
    stdout: Option<ChildOutputStream>,
    stderr: Option<ChildOutputStream>,
}

impl ProcessControlPort for Pipes {
    type Child = SimManagedChild;

    fn spawn_child(&mut self, spec: &CommandSpec, env: &ChildEnvPolicy) -> io::Result<Self::Child> {
        let mut control = SimProcessControlPort::new();
        control.push_child(SimChildScript::completed(ProcessExit::SUCCESS, [], []));
        control.spawn_child(spec, env)
    }

    fn start_stdin(
        &mut self,
        _: &mut Self::Child,
        _: &CommandStdin,
    ) -> io::Result<Option<ChildStdinStream>> {
        Ok(Some(ChildStdinStream::ready(Ok(()))))
    }

    fn start_stdout(&mut self, _: &mut Self::Child) -> io::Result<Option<ChildOutputStream>> {
        Ok(self.stdout.take())
    }

    fn start_stderr(&mut self, _: &mut Self::Child) -> io::Result<Option<ChildOutputStream>> {
        Ok(self.stderr.take())
    }
}

fn run(seed: u64, log: &Log) -> Result<ProcessOutput, ProcessError> {
    let (out, stdout) = ChildOutputStream::paired();
    let (err, stderr) = ChildOutputStream::paired();
    let pipes = Pipes { stdout: Some(stdout), stderr: Some(stderr) };
    let mut runner = StdProcessRunner::with_clock_and_control(Arc::new(SimClock::new()), pipes);
    let prompt = "work".parse().map_err(|_| ProcessError::NoScriptedResponse)?;
    let spec = build_command_spec(&CliProviderConfig::codex(), &prompt)
        .map_err(|_| ProcessError::NoScriptedResponse)?;
    let mut child = runner.spawn(&spec)?;
    let mut rng = SimRng::from_u64(seed);
    let mut remaining = log.stdout.as_bytes();
    let mut noise = log.stderr_bytes;
    let width = if remaining.len() > MIB { LARGE_CHUNK } else { 1 + rng.next_usize_below(128) };
    while !remaining.is_empty() || noise > 0 {
        if !remaining.is_empty() {
            let size = (1 + rng.next_usize_below(width)).min(remaining.len());
            let (chunk, rest) = remaining.split_at(size);
            assert!(out.send_bytes(chunk.to_vec()), "seed={seed}");
            remaining = rest;
        }
        if noise > 0 {
            let size = (1 + rng.next_usize_below(width)).min(noise);
            assert!(err.send_bytes(vec![b'!'; size]), "seed={seed}");
            noise -= size;
        }
        assert_eq!(child.try_wait()?, None, "seed={seed}");
        let sent = log.stdout.len() - remaining.len() + log.stderr_bytes - noise;
        assert_eq!(child.observed_output_bytes(), sent as u64, "seed={seed}");
    }
    out.finish();
    err.finish();
    child.try_wait()?.ok_or(ProcessError::NoScriptedResponse)
}

fn verify(seed: u64, log: &Log) -> Result<(), String> {
    let result = run(seed, log);
    let matches = match (&log.expected, &result) {
        (Expected::Limit(message), Err(ProcessError::IoFailed(detail))) => detail == message,
        (expected, Ok(output))
            if output.exit == ProcessExit::SUCCESS && output.stderr.is_empty() =>
        {
            let decoded = extract_cli_assistant_text(CliProviderKind::Codex, &output.stdout);
            match expected {
                Expected::Answer { wire, text } => {
                    output.stdout == *wire && decoded.as_ref() == Ok(text)
                }
                Expected::Error(error) => decoded.as_ref() == Err(error),
                Expected::Malformed => {
                    matches!(decoded, Err(CliGatewayError::MalformedProviderOutput(_)))
                }
                Expected::Limit(_) => false,
            }
        }
        _ => false,
    };
    if matches {
        Ok(())
    } else {
        let actual = match result {
            Ok(output) => format!(
                "{:?}, {} stdout bytes, {} stderr bytes",
                output.exit,
                output.stdout.len(),
                output.stderr.len()
            ),
            Err(error) => error.to_string(),
        };
        Err(format!("worker_log seed={seed} expected {:?}, got {actual}", log.expected))
    }
}

pub(crate) fn check_seed(seed: u64) -> Result<(), String> {
    let log = match seed % 256 {
        63 => long_command(seed),
        128 => long_answer(seed),
        192 => long_log(seed),
        _ => short_log(seed),
    };
    verify(seed, &log)
}

/// Bound to `spec/features/sim.feature` (`@SIM-56`).
#[test]
fn returns_the_generated_answer_or_error() -> Result<(), String> {
    let original = short_log(3);
    assert_eq!(short_log(3), original, "seed=3");
    for seed in 0..48 {
        check_seed(seed)?;
    }
    Ok(())
}

#[test]
fn skips_long_commands_with_escaped_output() -> Result<(), String> {
    verify(1, &long_command(1))?;
    verify(2, &long_command(2))
}

#[test]
fn refuses_an_oversized_answer() -> Result<(), String> {
    verify(3, &long_answer(3))?;
    let plain = Log {
        stdout: format!("plain\n{}", "x".repeat(4 * MIB)),
        stderr_bytes: 0,
        expected: Expected::Limit("process output stream exceeded 4194304 byte limit"),
    };
    verify(3, &plain)
}

#[test]
fn names_the_limit_when_both_streams_together_exceed_it() -> Result<(), String> {
    let mut at_limit = long_command(4);
    at_limit.stderr_bytes = 40 * MIB - at_limit.stdout.len();
    verify(4, &at_limit)?;
    verify(4, &long_log(4))
}

#[test]
fn detects_a_wrong_answer() -> Result<(), String> {
    let mut log = short_log(3);
    verify(3, &log)?;
    let Expected::Answer { text, .. } = &mut log.expected else {
        return Err("seed=3 needs a valid answer".into());
    };
    text.push('!');
    assert!(verify(3, &log).is_err());
    Ok(())
}
