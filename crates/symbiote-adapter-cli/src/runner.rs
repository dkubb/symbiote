//! Injectable process runner seam for local CLI execution.
//!
//! Separates deterministic scripted testing ([`FakeProcessRunner`]) from real
//! child-process execution ([`StdProcessRunner`]) with zero `unsafe` code and
//! zero async runtime dependencies.

use core::cmp::Ordering;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::ops::Deref;
use core::str::FromStr;
use std::collections::VecDeque;
use std::io::Write as _;
use std::process::{Command, Stdio};

/// Maximum number of command-line arguments permitted in [`CommandArgs`].
pub const MAX_COMMAND_ARGS: usize = 128;

/// Maximum UTF-8 byte length permitted in [`CommandStdin`] (`4 MiB`).
///
/// Sized strictly above the worst-case escaped `curl -K -` stdin config
/// carrying maximum-size `EndpointUrl`, `MAX_HTTP_HEADERS`, and `HttpBody`.
pub const MAX_COMMAND_STDIN_BYTES: usize = 4_194_304;

#[verin::domain(normalize(trim_ascii), bytes(1..=256), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct CustomProgramName(String);

#[derive(Debug, Clone)]
enum ProgramNameRepr {
    Builtin(&'static str),
    Custom(CustomProgramName),
}

/// Typed error returned when constructing a [`ProgramName`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramNameError(String);

impl fmt::Display for ProgramNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for ProgramNameError {}

/// Validated non-empty single-line executable name or path (`1..=256` printable bytes).
///
/// Rejects empty, whitespace-only, oversized, and multi-line or control-character
/// strings at construction time.
#[derive(Clone)]
pub struct ProgramName(ProgramNameRepr);

impl ProgramName {
    /// Built-in `PATH`-resolved Antigravity CLI executable (`"agy"`).
    pub const AGY: Self = Self(ProgramNameRepr::Builtin("agy"));

    /// Built-in `PATH`-resolved Codex CLI executable (`"codex"`).
    pub const CODEX: Self = Self(ProgramNameRepr::Builtin("codex"));

    /// Built-in `PATH`-resolved `curl` executable (`"curl"`).
    pub const CURL: Self = Self(ProgramNameRepr::Builtin("curl"));

    /// Validate `raw` and construct a [`ProgramName`].
    ///
    /// # Errors
    ///
    /// Returns [`ProgramNameError`] if `raw` is empty after ASCII trimming,
    /// exceeds `256` bytes, or contains control characters or newlines.
    pub fn try_new(raw: impl Into<String>) -> Result<Self, ProgramNameError> {
        CustomProgramName::try_new(raw.into())
            .map(|validated| Self(ProgramNameRepr::Custom(validated)))
            .map_err(|err| ProgramNameError(err.to_string()))
    }

    /// Borrow the validated executable name as `&str`.
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        match &self.0 {
            ProgramNameRepr::Builtin(name) => name,
            ProgramNameRepr::Custom(name) => name.as_str(),
        }
    }
}

impl fmt::Debug for ProgramName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ProgramName").field(&self.as_str()).finish()
    }
}

impl fmt::Display for ProgramName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq for ProgramName {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for ProgramName {}

impl PartialOrd for ProgramName {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ProgramName {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Hash for ProgramName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl FromStr for ProgramName {
    type Err = ProgramNameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s.to_owned())
    }
}

impl TryFrom<&str> for ProgramName {
    type Error = ProgramNameError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::from_str(value)
    }
}

impl serde::Serialize for ProgramName {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for ProgramName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        CustomProgramName::deserialize(deserializer)
            .map(|validated| Self(ProgramNameRepr::Custom(validated)))
    }
}

impl schemars::JsonSchema for ProgramName {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("ProgramName")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        CustomProgramName::json_schema(generator)
    }
}

/// Validated non-empty single-line working directory path (`1..=4096` printable bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=4096), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkingDir(String);

#[verin::domain(len(0..=128))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ValidCommandArgs(Vec<String>);

/// Typed error returned when constructing [`CommandArgs`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandArgsError(String);

impl fmt::Display for CommandArgsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for CommandArgsError {}

/// Bounded sequence of command-line arguments (`0..=128` entries).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct CommandArgs {
    items: Vec<String>,
}

impl CommandArgs {
    /// Construct an empty [`CommandArgs`] list.
    #[inline]
    #[must_use]
    pub const fn empty() -> Self {
        Self { items: Vec::new() }
    }

    /// Validate `args` against [`MAX_COMMAND_ARGS`] and construct [`CommandArgs`].
    ///
    /// # Errors
    ///
    /// Returns [`CommandArgsError`] if `args.len() > MAX_COMMAND_ARGS`.
    pub fn try_new(args: Vec<String>) -> Result<Self, CommandArgsError> {
        ValidCommandArgs::try_new(args)
            .map(|validated| Self { items: validated.into_inner() })
            .map_err(|err| CommandArgsError(err.to_string()))
    }

    /// Borrow the underlying argument slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[String] {
        &self.items
    }
}

impl Deref for CommandArgs {
    type Target = [String];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

impl serde::Serialize for CommandArgs {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.items.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for CommandArgs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        ValidCommandArgs::deserialize(deserializer)
            .map(|validated| Self { items: validated.into_inner() })
    }
}

impl schemars::JsonSchema for CommandArgs {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("CommandArgs")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        ValidCommandArgs::json_schema(generator)
    }
}

#[verin::domain(bytes(0..=4_194_304))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct ValidCommandStdin(String);

/// Typed error returned when constructing [`CommandStdin`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandStdinError(String);

impl fmt::Display for CommandStdinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for CommandStdinError {}

/// Bounded UTF-8 payload written to child process standard input (`0..=4_194_304` bytes).
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommandStdin {
    inner: String,
}

impl CommandStdin {
    /// Construct an empty [`CommandStdin`] payload.
    #[inline]
    #[must_use]
    pub const fn empty() -> Self {
        Self { inner: String::new() }
    }

    /// Validate `raw` against [`MAX_COMMAND_STDIN_BYTES`] and construct [`CommandStdin`].
    ///
    /// # Errors
    ///
    /// Returns [`CommandStdinError`] if `raw.len() > MAX_COMMAND_STDIN_BYTES`.
    pub fn try_new(raw: impl Into<String>) -> Result<Self, CommandStdinError> {
        ValidCommandStdin::try_new(raw.into())
            .map(|validated| Self { inner: validated.into_inner() })
            .map_err(|err| CommandStdinError(err.to_string()))
    }

    /// Borrow the underlying UTF-8 payload as `&str`.
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.inner
    }
}

impl Deref for CommandStdin {
    type Target = str;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl fmt::Display for CommandStdin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.inner)
    }
}

impl FromStr for CommandStdin {
    type Err = CommandStdinError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s.to_owned())
    }
}

/// Bounded child-process exit status code (`0..=255`).
#[verin::domain(0..=255)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExitCode(u8);

impl ExitCode {
    /// Normal zero exit code (`0`).
    pub const SUCCESS: Self = Self::const_new::<0>();

    /// Return the underlying `u8` exit code value.
    #[inline]
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        *self.as_inner()
    }
}

/// Explicit child-process termination outcome separating normal exit codes from signal termination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProcessExit {
    /// Process exited normally with a bounded [`ExitCode`] (`0..=255`).
    Exited(ExitCode),
    /// Process was terminated by an OS signal and produced no exit code.
    Signaled,
}

impl ProcessExit {
    /// Normal zero-status completion (`ProcessExit::Exited(ExitCode::SUCCESS)`).
    pub const SUCCESS: Self = Self::Exited(ExitCode::SUCCESS);

    /// Return `true` if and only if the process exited cleanly with status `0`.
    #[inline]
    #[must_use]
    pub const fn is_success(self) -> bool {
        matches!(self, Self::Exited(code) if code.as_u8() == 0)
    }

    /// Return the bounded [`ExitCode`] when the process exited normally, or `None` if signaled.
    #[inline]
    #[must_use]
    pub const fn exit_code(self) -> Option<ExitCode> {
        match self {
            Self::Exited(code) => Some(code),
            Self::Signaled => None,
        }
    }
}

impl fmt::Display for ProcessExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exited(code) => write!(f, "exit code {}", code.as_u8()),
            Self::Signaled => f.write_str("terminated by signal"),
        }
    }
}

/// Specification for one local CLI process invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    /// Validated executable name resolved via `PATH` or configured binary path.
    pub program: ProgramName,
    /// Bounded command-line arguments passed verbatim to the executable.
    pub args: CommandArgs,
    /// Bounded UTF-8 data written to child standard input before closing the pipe.
    pub stdin: CommandStdin,
    /// Optional validated working directory applied before spawning the child process.
    pub working_dir: Option<WorkingDir>,
}

/// Captured termination status and UTF-8 output streams from a completed child process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutput {
    /// Structured process exit outcome (bounded [`ExitCode`] or signal termination).
    pub exit: ProcessExit,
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
        let mut command = Command::new(spec.program.as_str());
        let _ = command
            .args(spec.args.as_slice())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = &spec.working_dir {
            let _ = command.current_dir(dir.as_str());
        }

        let mut child = command.spawn().map_err(|err| ProcessError::SpawnFailed {
            program: spec.program.as_str().to_owned(),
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

        let exit = output
            .status
            .code()
            .and_then(|raw| u8::try_from(raw).ok())
            .and_then(|byte| ExitCode::try_new(byte).ok())
            .map_or(ProcessExit::Signaled, ProcessExit::Exited);

        Ok(ProcessOutput {
            exit,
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
            exit: ProcessExit::SUCCESS,
            stdout: stdout.into(),
            stderr: String::new(),
        });
    }

    /// Enqueue an explicit [`ProcessOutput`] (including non-zero exit codes or signals).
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
    use core::str::FromStr;
    use std::collections::BTreeSet;

    use super::{
        CommandArgs, CommandSpec, CommandStdin, ExitCode, FakeProcessRunner, MAX_COMMAND_ARGS,
        MAX_COMMAND_STDIN_BYTES, ProcessError, ProcessExit, ProcessOutput, ProcessRunner,
        ProgramName, StdProcessRunner, WorkingDir,
    };

    fn sample_spec(program: &str, args: &[&str], stdin: &str) -> Option<CommandSpec> {
        let program = ProgramName::from_str(program).ok()?;
        let args = CommandArgs::try_new(args.iter().map(|s| (*s).to_owned()).collect()).ok()?;
        let stdin = CommandStdin::from_str(stdin).ok()?;
        Some(CommandSpec { program, args, stdin, working_dir: None })
    }

    mod program_name {
        use super::*;

        #[test]
        fn validates_builtins_custom_names_serde_and_schema() {
            assert_eq!(ProgramName::AGY.as_str(), "agy");
            assert_eq!(ProgramName::CODEX.as_str(), "codex");
            assert_eq!(ProgramName::CURL.as_str(), "curl");
            assert_eq!(ProgramName::AGY.to_string(), "agy");
            assert!(format!("{:?}", ProgramName::AGY).contains("agy"));

            let custom_agy = ProgramName::try_new("  agy  ".to_owned());
            assert_eq!(custom_agy.as_ref().ok(), Some(&ProgramName::AGY));
            assert_eq!(ProgramName::try_from("codex").ok(), Some(ProgramName::CODEX));

            let mut set = BTreeSet::new();
            assert!(set.insert(ProgramName::CODEX));
            assert!(set.insert(ProgramName::AGY));
            assert!(!set.insert(ProgramName::from_str("agy").unwrap_or(ProgramName::CURL)));

            for bad in [String::new(), "   ".to_owned(), "a\nb".to_owned(), "a".repeat(257)] {
                let err = ProgramName::try_new(bad);
                assert!(err.as_ref().is_err_and(|e| !e.to_string().is_empty()));
                if let Err(e) = err {
                    let dyn_err: &dyn core::error::Error = &e;
                    assert_eq!(dyn_err.to_string(), e.to_string());
                }
            }

            let encoded = serde_json::to_string(&ProgramName::AGY);
            assert_eq!(encoded.as_deref().ok(), Some("\"agy\""));
            assert_eq!(serde_json::from_str::<ProgramName>("\"agy\"").ok(), Some(ProgramName::AGY));
            assert!(serde_json::from_str::<ProgramName>("\"bad\\nline\"").is_err());
            assert!(schemars::schema_for!(ProgramName).as_object().is_some());
        }
    }

    mod working_dir {
        use super::*;

        #[test]
        fn trims_and_enforces_printable_line_bounds() {
            let valid = WorkingDir::try_new("  /workspace/repo  ".to_owned());
            assert_eq!(valid.as_ref().map(WorkingDir::as_str), Ok("/workspace/repo"));
            assert!(WorkingDir::try_new(String::new()).is_err());
            assert!(WorkingDir::try_new("   ".to_owned()).is_err());
            assert!(WorkingDir::try_new("/bad\npath".to_owned()).is_err());
            assert!(WorkingDir::try_new("a".repeat(4097)).is_err());
            assert!(schemars::schema_for!(WorkingDir).as_object().is_some());
        }
    }

    mod command_args {
        use super::*;

        #[test]
        fn enforces_max_arg_count_and_round_trips_serde() {
            let empty = CommandArgs::empty();
            assert!(empty.is_empty());
            assert_eq!(CommandArgs::default(), empty);

            let valid = CommandArgs::try_new(vec!["--sandbox".to_owned()]);
            assert_eq!(
                valid.as_ref().map(CommandArgs::as_slice),
                Ok(&["--sandbox".to_owned()][..])
            );
            let too_many = CommandArgs::try_new(vec!["x".to_owned(); MAX_COMMAND_ARGS + 1]);
            assert!(too_many.as_ref().is_err_and(|e| !e.to_string().is_empty()));
            if let Err(err) = too_many {
                let dyn_err: &dyn core::error::Error = &err;
                assert_eq!(dyn_err.to_string(), err.to_string());
            }

            let encoded = valid.as_ref().ok().and_then(|a| serde_json::to_string(a).ok());
            assert_eq!(
                encoded.as_deref().and_then(|s| serde_json::from_str::<CommandArgs>(s).ok()),
                valid.ok()
            );
            assert!(schemars::schema_for!(CommandArgs).as_object().is_some());
        }
    }

    mod command_stdin {
        use super::*;

        #[test]
        fn enforces_byte_cap_and_displays_value() {
            let empty = CommandStdin::empty();
            assert!(empty.is_empty());
            assert_eq!(CommandStdin::default(), empty);

            let valid = CommandStdin::from_str("hello");
            assert_eq!(valid.as_ref().map(CommandStdin::as_str), Ok("hello"));
            assert_eq!(valid.as_ref().map(ToString::to_string).as_deref(), Ok("hello"));

            let too_big = CommandStdin::try_new("a".repeat(MAX_COMMAND_STDIN_BYTES + 1));
            assert!(too_big.as_ref().is_err_and(|e| !e.to_string().is_empty()));
            if let Err(err) = too_big {
                let dyn_err: &dyn core::error::Error = &err;
                assert_eq!(dyn_err.to_string(), err.to_string());
            }
        }
    }

    mod process_exit {
        use super::*;

        #[test]
        fn distinguishes_success_nonzero_exit_and_signal_termination() {
            assert!(ProcessExit::SUCCESS.is_success());
            assert_eq!(ProcessExit::SUCCESS.exit_code(), Some(ExitCode::SUCCESS));
            assert_eq!(ProcessExit::SUCCESS.to_string(), "exit code 0");

            let failed = ProcessExit::Exited(ExitCode::const_new::<7>());
            assert!(!failed.is_success());
            assert_eq!(failed.exit_code().map(ExitCode::as_u8), Some(7));
            assert_eq!(failed.to_string(), "exit code 7");

            assert!(!ProcessExit::Signaled.is_success());
            assert_eq!(ProcessExit::Signaled.exit_code(), None);
            assert_eq!(ProcessExit::Signaled.to_string(), "terminated by signal");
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

                    let checked = sample_spec("/bin/sh", &["-c", "cat"], "hello-symbiote")
                        .zip(sample_spec("/bin/sh", &["-c", "printf ok"], ""))
                        .zip(sample_spec("/bin/sh", &["-c", "printf boom >&2; exit 7"], ""))
                        .zip(sample_spec("symbiote-nonexistent-binary-999999", &[], ""))
                        .zip(
                            ProgramName::from_str("/bin/sh")
                                .ok()
                                .zip(
                                    CommandArgs::try_new(vec!["-c".to_owned(), "pwd".to_owned()])
                                        .ok(),
                                )
                                .zip(
                                    WorkingDir::try_new(
                                        std::env::temp_dir().to_string_lossy().into_owned(),
                                    )
                                    .ok(),
                                ),
                        )
                        .map(
                            |(
                                (((echo_spec, empty_stdin_spec), fail_spec), missing_spec),
                                ((sh, pwd_args), dir),
                            )| {
                                assert_eq!(
                                    runner.run(&echo_spec),
                                    Ok(ProcessOutput {
                                        exit: ProcessExit::SUCCESS,
                                        stdout: "hello-symbiote".to_owned(),
                                        stderr: String::new(),
                                    })
                                );
                                assert_eq!(
                                    runner.run(&empty_stdin_spec),
                                    Ok(ProcessOutput {
                                        exit: ProcessExit::SUCCESS,
                                        stdout: "ok".to_owned(),
                                        stderr: String::new(),
                                    })
                                );

                                let dir_spec = CommandSpec {
                                    program: sh,
                                    args: pwd_args,
                                    stdin: CommandStdin::empty(),
                                    working_dir: Some(dir),
                                };
                                assert!(runner.run(&dir_spec).is_ok_and(|out| {
                                    out.exit.is_success() && !out.stdout.is_empty()
                                }));

                                assert_eq!(
                                    runner.run(&fail_spec),
                                    Ok(ProcessOutput {
                                        exit: ProcessExit::Exited(ExitCode::const_new::<7>()),
                                        stdout: String::new(),
                                        stderr: "boom".to_owned(),
                                    })
                                );

                                assert!(matches!(
                                    runner.run(&missing_spec),
                                    Err(ProcessError::SpawnFailed { ref program, .. })
                                        if program == "symbiote-nonexistent-binary-999999"
                                ));
                            },
                        );
                    assert_eq!(checked, Some(()));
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
                exit: ProcessExit::Exited(ExitCode::const_new::<2>()),
                stdout: String::new(),
                stderr: "bad".to_owned(),
            });
            runner.push_error(ProcessError::IoFailed("pipe closed".to_owned()));
            assert_eq!(runner.remaining(), 3);

            let checked = sample_spec("agy", &["--sandbox"], "")
                .zip(sample_spec("codex", &["exec"], "prompt"))
                .zip(sample_spec("agy", &[], ""))
                .zip(sample_spec("agy", &["--extra"], ""))
                .map(|(((spec_a, spec_b), spec_c), spec_d)| {
                    assert_eq!(
                        runner.run(&spec_a),
                        Ok(ProcessOutput {
                            exit: ProcessExit::SUCCESS,
                            stdout: "first".to_owned(),
                            stderr: String::new(),
                        })
                    );
                    assert_eq!(
                        runner.run(&spec_b),
                        Ok(ProcessOutput {
                            exit: ProcessExit::Exited(ExitCode::const_new::<2>()),
                            stdout: String::new(),
                            stderr: "bad".to_owned(),
                        })
                    );
                    assert_eq!(
                        runner.run(&spec_c),
                        Err(ProcessError::IoFailed("pipe closed".to_owned()))
                    );
                    assert_eq!(runner.run(&spec_d), Err(ProcessError::NoScriptedResponse));
                    assert_eq!(runner.remaining(), 0);
                    assert_eq!(runner.recorded(), &[spec_a, spec_b, spec_c, spec_d]);
                });
            assert_eq!(checked, Some(()));

            let preloaded = FakeProcessRunner::with_responses([Ok(ProcessOutput {
                exit: ProcessExit::SUCCESS,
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

    use super::{
        CommandArgs, CommandSpec, CommandStdin, ExitCode, FakeProcessRunner, ProcessError,
        ProcessExit, ProcessOutput, ProcessRunner, ProgramName,
    };

    mod program_name {
        use super::*;

        proptest! {
            #[test]
            fn trims_and_rejects_control_characters(raw in "[A-Za-z0-9/_.-]{1,32}") {
                let parsed = ProgramName::try_new(format!("  {raw}  "));
                prop_assert_eq!(parsed.as_ref().map(ProgramName::as_str).ok(), Some(raw.as_str()));
                let with_newline = format!("{raw}\n{raw}");
                prop_assert!(ProgramName::try_new(with_newline).is_err());
            }
        }
    }

    mod process_exit {
        use super::*;

        proptest! {
            #[test]
            fn is_success_iff_exit_code_is_zero(raw in any::<u8>()) {
                if let Ok(code) = ExitCode::try_new(raw) {
                    let exit = ProcessExit::Exited(code);
                    prop_assert_eq!(exit.is_success(), raw == 0);
                    prop_assert_eq!(exit.exit_code(), Some(code));
                }
            }
        }
    }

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
                    if let (Ok(program), Ok(args), Ok(stdin)) = (
                        ProgramName::try_new(format!("cli-{idx}")),
                        CommandArgs::try_new(vec![payload.clone()]),
                        CommandStdin::try_new(payload.clone()),
                    ) {
                        let spec = CommandSpec { program, args, stdin, working_dir: None };
                        let out = runner.run(&spec);
                        prop_assert_eq!(
                            out,
                            Ok(ProcessOutput {
                                exit: ProcessExit::SUCCESS,
                                stdout: payload.clone(),
                                stderr: String::new(),
                            })
                        );
                        expected_specs.push(spec);
                    }
                }

                if let Ok(program) = ProgramName::try_new("cli-end".to_owned()) {
                    let exhausted_spec = CommandSpec {
                        program,
                        args: CommandArgs::empty(),
                        stdin: CommandStdin::empty(),
                        working_dir: None,
                    };
                    prop_assert_eq!(
                        runner.run(&exhausted_spec),
                        Err(ProcessError::NoScriptedResponse)
                    );
                    expected_specs.push(exhausted_spec);
                    prop_assert_eq!(runner.remaining(), 0);
                    prop_assert_eq!(runner.recorded(), expected_specs.as_slice());
                }
            }
        }
    }
}
