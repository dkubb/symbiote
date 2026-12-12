//! Injectable process runner seam for local CLI execution.
//!
//! Separates deterministic scripted testing ([`FakeProcessRunner`]) from real
//! child-process execution ([`StdProcessRunner`]) with zero `unsafe` code and
//! zero async runtime dependencies.

use core::fmt;
use std::collections::VecDeque;
use std::io::Write as _;
use std::process::{Command, Stdio};

/// Specification for one local CLI process invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    /// Executable name resolved via `PATH` or configured binary path.
    pub program: String,
    /// Ordered command-line arguments passed verbatim to the executable.
    pub args: Vec<String>,
    /// UTF-8 data written to child standard input before closing the pipe.
    pub stdin: String,
    /// Optional working directory applied before spawning the child process.
    pub working_dir: Option<String>,
}

/// Captured exit code and UTF-8 output streams from a completed child process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutput {
    /// Process exit code (`0` denotes normal completion).
    pub exit_code: i32,
    /// Captured standard output decoded lossily to UTF-8.
    pub stdout: String,
    /// Captured standard error decoded lossily to UTF-8.
    pub stderr: String,
}

/// Typed error returned when [`ProcessRunner::run`] cannot complete an invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessError {
    /// Spawning the executable failed.
    SpawnFailed {
        /// Executable program name attempted.
        program: String,
        /// Diagnostic failure detail.
        detail: String,
    },
    /// Writing to standard input or waiting for output failed.
    IoFailed(String),
    /// Scripted [`FakeProcessRunner`] had no queued outcome for the invocation.
    NoScriptedResponse,
}

impl fmt::Display for ProcessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SpawnFailed { program, detail } => {
                write!(f, "failed to spawn `{program}`: {detail}")
            }
            Self::IoFailed(detail) => write!(f, "process stream I/O failed: {detail}"),
            Self::NoScriptedResponse => write!(f, "no scripted process response remaining"),
        }
    }
}

impl core::error::Error for ProcessError {}

/// Injectable seam for executing local CLI commands.
pub trait ProcessRunner {
    /// Execute `spec` synchronously and return its captured [`ProcessOutput`].
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning or stream I/O fails.
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError>;
}

/// Production [`ProcessRunner`] backed by [`std::process::Command`].
///
/// Pipes `stdin`, captures `stdout` and `stderr`, and closes `stdin` before
/// waiting so headless CLIs never hang reading terminal input.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StdProcessRunner;

impl StdProcessRunner {
    /// Construct a new [`StdProcessRunner`].
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl ProcessRunner for StdProcessRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        let mut command = Command::new(&spec.program);
        let _ = command
            .args(&spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = &spec.working_dir {
            let _ = command.current_dir(dir);
        }

        let mut child = command.spawn().map_err(|err| ProcessError::SpawnFailed {
            program: spec.program.clone(),
            detail: err.to_string(),
        })?;

        if let Some(mut stdin_pipe) = child.stdin.take()
            && !spec.stdin.is_empty()
        {
            stdin_pipe
                .write_all(spec.stdin.as_bytes())
                .map_err(|err| ProcessError::IoFailed(err.to_string()))?;
        }

        let output =
            child.wait_with_output().map_err(|err| ProcessError::IoFailed(err.to_string()))?;

        Ok(ProcessOutput {
            exit_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// Deterministic scripted [`ProcessRunner`] for unit, property, and scenario tests.
///
/// Records every received [`CommandSpec`] in call order and dequeues scripted
/// outcomes with zero real child processes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FakeProcessRunner {
    responses: VecDeque<Result<ProcessOutput, ProcessError>>,
    recorded: Vec<CommandSpec>,
}

impl FakeProcessRunner {
    /// Construct an empty [`FakeProcessRunner`] with zero queued responses.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { responses: VecDeque::new(), recorded: Vec::new() }
    }

    /// Construct a [`FakeProcessRunner`] preloaded with `responses`.
    #[must_use]
    pub fn with_responses<I>(responses: I) -> Self
    where
        I: IntoIterator<Item = Result<ProcessOutput, ProcessError>>,
    {
        Self { responses: responses.into_iter().collect(), recorded: Vec::new() }
    }

    /// Enqueue a successful zero-exit [`ProcessOutput`] with `stdout` and empty `stderr`.
    pub fn push_stdout(&mut self, stdout: impl Into<String>) {
        self.push_output(ProcessOutput {
            exit_code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        });
    }

    /// Enqueue an explicit [`ProcessOutput`] (including non-zero exit codes).
    pub fn push_output(&mut self, output: ProcessOutput) {
        self.responses.push_back(Ok(output));
    }

    /// Enqueue a [`ProcessError`] returned on the corresponding [`ProcessRunner::run`] call.
    pub fn push_error(&mut self, error: ProcessError) {
        self.responses.push_back(Err(error));
    }

    /// Return all recorded [`CommandSpec`] invocations in exact call order.
    #[inline]
    #[must_use]
    pub fn recorded(&self) -> &[CommandSpec] {
        &self.recorded
    }

    /// Return the number of scripted responses remaining in the queue.
    #[inline]
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.responses.len()
    }
}

impl ProcessRunner for FakeProcessRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.recorded.push(spec.clone());
        self.responses.pop_front().unwrap_or(Err(ProcessError::NoScriptedResponse))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CommandSpec, FakeProcessRunner, ProcessError, ProcessOutput, ProcessRunner,
        StdProcessRunner,
    };

    fn sample_spec(program: &str, args: &[&str], stdin: &str) -> CommandSpec {
        CommandSpec {
            program: program.to_owned(),
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            stdin: stdin.to_owned(),
            working_dir: None,
        }
    }

    mod process_error {
        use super::*;

        #[test]
        fn displays_all_variants() {
            let variants = [
                ProcessError::SpawnFailed {
                    program: "agy".to_owned(),
                    detail: "not found".to_owned(),
                },
                ProcessError::IoFailed("broken pipe".to_owned()),
                ProcessError::NoScriptedResponse,
            ];
            for err in variants {
                assert_ne!(err.to_string(), "");
                let dyn_err: &dyn core::error::Error = &err;
                assert_eq!(dyn_err.to_string(), err.to_string());
            }
        }
    }

    mod std_process_runner {
        use super::*;

        mod new {
            use super::*;

            #[test]
            fn constructs_default_runner() {
                assert_eq!(StdProcessRunner::new(), StdProcessRunner);
            }
        }

        mod process_runner {
            use super::*;

            mod run {
                use super::*;

                #[test]
                fn pipes_stdin_captures_stdout_stderr_working_dir_and_spawn_errors() {
                    let mut runner = StdProcessRunner::new();

                    let echo_spec = sample_spec("/bin/sh", &["-c", "cat"], "hello-symbiote");
                    let echoed = runner.run(&echo_spec);
                    assert_eq!(
                        echoed,
                        Ok(ProcessOutput {
                            exit_code: 0,
                            stdout: "hello-symbiote".to_owned(),
                            stderr: String::new(),
                        })
                    );

                    let empty_stdin_spec = sample_spec("/bin/sh", &["-c", "printf ok"], "");
                    let ok_out = runner.run(&empty_stdin_spec);
                    assert_eq!(
                        ok_out,
                        Ok(ProcessOutput {
                            exit_code: 0,
                            stdout: "ok".to_owned(),
                            stderr: String::new(),
                        })
                    );

                    let temp_dir = std::env::temp_dir();
                    let dir_spec = CommandSpec {
                        program: "/bin/sh".to_owned(),
                        args: vec!["-c".to_owned(), "pwd".to_owned()],
                        stdin: String::new(),
                        working_dir: Some(temp_dir.to_string_lossy().into_owned()),
                    };
                    let dir_out = runner.run(&dir_spec);
                    assert!(dir_out.is_ok_and(|out| out.exit_code == 0 && !out.stdout.is_empty()));

                    let fail_spec = sample_spec("/bin/sh", &["-c", "printf boom >&2; exit 7"], "");
                    let failed = runner.run(&fail_spec);
                    assert_eq!(
                        failed,
                        Ok(ProcessOutput {
                            exit_code: 7,
                            stdout: String::new(),
                            stderr: "boom".to_owned(),
                        })
                    );

                    let missing_spec = sample_spec("symbiote-nonexistent-binary-999999", &[], "");
                    let spawn_err = runner.run(&missing_spec);
                    assert!(matches!(
                        spawn_err,
                        Err(ProcessError::SpawnFailed { ref program, .. })
                            if program == "symbiote-nonexistent-binary-999999"
                    ));
                }
            }
        }
    }

    mod fake_process_runner {
        use super::*;

        #[test]
        fn queues_and_replays_scripted_responses_and_records_specs() {
            let mut runner = FakeProcessRunner::new();
            assert_eq!(runner.remaining(), 0);
            assert_eq!(runner.recorded(), []);

            runner.push_stdout("first");
            runner.push_output(ProcessOutput {
                exit_code: 2,
                stdout: String::new(),
                stderr: "bad".to_owned(),
            });
            runner.push_error(ProcessError::IoFailed("pipe closed".to_owned()));
            assert_eq!(runner.remaining(), 3);

            let spec_a = sample_spec("agy", &["--sandbox"], "");
            let spec_b = sample_spec("codex", &["exec"], "prompt");
            let spec_c = sample_spec("agy", &[], "");
            let spec_d = sample_spec("agy", &["--extra"], "");

            assert_eq!(
                runner.run(&spec_a),
                Ok(ProcessOutput {
                    exit_code: 0,
                    stdout: "first".to_owned(),
                    stderr: String::new(),
                })
            );
            assert_eq!(
                runner.run(&spec_b),
                Ok(ProcessOutput { exit_code: 2, stdout: String::new(), stderr: "bad".to_owned() })
            );
            assert_eq!(runner.run(&spec_c), Err(ProcessError::IoFailed("pipe closed".to_owned())));
            assert_eq!(runner.run(&spec_d), Err(ProcessError::NoScriptedResponse));
            assert_eq!(runner.remaining(), 0);
            assert_eq!(runner.recorded(), &[spec_a, spec_b, spec_c, spec_d]);

            let preloaded = FakeProcessRunner::with_responses([Ok(ProcessOutput {
                exit_code: 0,
                stdout: "pre".to_owned(),
                stderr: String::new(),
            })]);
            assert_eq!(preloaded.remaining(), 1);
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{CommandSpec, FakeProcessRunner, ProcessError, ProcessOutput, ProcessRunner};

    mod fake_process_runner {
        use super::*;

        proptest! {
            #[test]
            fn replays_all_queued_outputs_in_fifo_order_and_records_every_spec(
                payloads in prop::collection::vec("[a-z0-9 _-]{0,32}", 0..=8)
            ) {
                let mut runner = FakeProcessRunner::new();
                for payload in &payloads {
                    runner.push_stdout(payload.clone());
                }
                prop_assert_eq!(runner.remaining(), payloads.len());

                let mut expected_specs = Vec::with_capacity(payloads.len() + 1);
                for (idx, payload) in payloads.iter().enumerate() {
                    let spec = CommandSpec {
                        program: format!("cli-{idx}"),
                        args: vec![payload.clone()],
                        stdin: payload.clone(),
                        working_dir: None,
                    };
                    let out = runner.run(&spec);
                    prop_assert_eq!(
                        out,
                        Ok(ProcessOutput {
                            exit_code: 0,
                            stdout: payload.clone(),
                            stderr: String::new(),
                        })
                    );
                    expected_specs.push(spec);
                }

                let exhausted_spec = CommandSpec {
                    program: "cli-end".to_owned(),
                    args: Vec::new(),
                    stdin: String::new(),
                    working_dir: None,
                };
                prop_assert_eq!(runner.run(&exhausted_spec), Err(ProcessError::NoScriptedResponse));
                expected_specs.push(exhausted_spec);
                prop_assert_eq!(runner.remaining(), 0);
                prop_assert_eq!(runner.recorded(), expected_specs.as_slice());
            }
        }
    }
}
