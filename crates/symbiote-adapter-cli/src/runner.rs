//! Injectable process runner seam for local CLI execution.
//!
//! Separates deterministic scripted testing ([`FakeProcessRunner`]) from real
//! child-process execution ([`StdProcessRunner`]) with zero `unsafe` code and
//! zero async runtime dependencies.

use core::cmp::Ordering;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::num::NonZeroU16;
use core::ops::Deref;
use core::str::FromStr;
use core::time::Duration;
use std::collections::VecDeque;
use std::io;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;

use symbiote_runtime::{ClockPort, MonotonicInstant, SystemClock};

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, View};

use crate::cgroup::CgroupV2Root;
#[cfg(target_os = "linux")]
use crate::cgroup::{
    CgroupProcsState, CgroupV2Leaf, OsCgroupV2Fs, is_os_cgroup_v2_root_ready,
    prepare_os_cgroup_leaf,
};
use crate::env_policy::ChildEnvPolicy;

/// Default per-job wall-clock timeout in seconds for local CLI processes (`300`).
pub const DEFAULT_CLI_TIMEOUT_SECS: u16 = 300;

/// Maximum permitted per-job wall-clock timeout in seconds for local CLI processes (`3_600`).
pub const MAX_CLI_TIMEOUT_SECS: u16 = 3_600;

/// Bounded per-job wall-clock timeout in seconds for local CLI processes (`1..=3_600`).
///
/// Backed by [`NonZeroU16`] so `0` is unrepresentable in layout and
/// `Option<CliTimeoutSecs>` carries zero size overhead.
#[verin::domain(1..=3_600)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CliTimeoutSecs(NonZeroU16);

const _: () =
    assert!(core::mem::size_of::<Option<CliTimeoutSecs>>() == core::mem::size_of::<u16>());

impl CliTimeoutSecs {
    /// Default bounded wall-clock timeout (`300s`).
    pub const DEFAULT: Self = Self::const_new::<DEFAULT_CLI_TIMEOUT_SECS>();

    /// Maximum bounded wall-clock timeout (`3_600s`).
    pub const MAX: Self = Self::const_new::<MAX_CLI_TIMEOUT_SECS>();

    /// Return the timeout as a [`Duration`].
    #[inline]
    #[must_use]
    pub const fn as_duration(self) -> Duration {
        Duration::from_secs(self.as_u16() as u64)
    }
}

verin::verus! {
    impl CliTimeoutSecs {
        /// Return the underlying timeout duration in seconds (`1..=3_600`).
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                1 <= out && out <= 3_600,
        {
            self.as_inner().get()
        }

        /// Return the timeout duration in milliseconds (`1_000..=3_600_000`).
        #[inline]
        #[must_use]
        pub const fn as_millis(self) -> (out: u64)
            ensures
                out == (self@ as u64) * 1_000,
                1_000 <= out && out <= 3_600_000,
        {
            (self.as_u16() as u64) * 1_000
        }
    }
}

impl Default for CliTimeoutSecs {
    #[inline]
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Maximum number of command-line arguments permitted in [`CommandArgs`].
pub const MAX_COMMAND_ARGS: usize = 128;

verin::verus! {
    /// Maximum UTF-8 byte length permitted in [`CommandStdin`] (`4 MiB`).
    ///
    /// Sized strictly above the worst-case escaped `curl -K -` stdin config
    /// carrying maximum-size `EndpointUrl`, `MAX_HTTP_HEADERS`, and `HttpBody`.
    pub const MAX_COMMAND_STDIN_BYTES: usize = 4_194_304;

    /// Formal proof that every valid [`crate::provider::PromptText`] byte bound
    /// fits within [`MAX_COMMAND_STDIN_BYTES`] so prompt-to-stdin conversion is
    /// total and infallible.
    pub proof fn lemma_prompt_bytes_fit_in_command_stdin()
        ensures
            crate::provider::MAX_PROMPT_BYTES <= MAX_COMMAND_STDIN_BYTES,
    {
    }
}

const _: () = assert!(
    crate::provider::MAX_PROMPT_BYTES <= MAX_COMMAND_STDIN_BYTES,
    "PromptText byte bound must fit within MAX_COMMAND_STDIN_BYTES"
);

/// Maximum captured byte length permitted per child output stream (`4 MiB`).
///
/// Prevents an unbounded child writing infinite `stdout` or `stderr` from
/// causing unbounded buffer allocation while draining background pipes.
pub const MAX_PROCESS_OUTPUT_BYTES: usize = 4_194_304;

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

    /// Construct [`CommandArgs`] from fixed provider prefix flags, an optional
    /// schema flag pair, an optional validated model, bounded
    /// [`crate::provider::ExtraCliArgs`], and one tail argument.
    ///
    /// The maximum argument count is verified at compile time against [`MAX_COMMAND_ARGS`].
    #[must_use]
    pub(crate) fn from_provider_parts<const PREFIX: usize>(
        prefix: [&'static str; PREFIX],
        schema_flag: Option<(&'static str, String)>,
        model: Option<&crate::provider::ModelName>,
        extra: &crate::provider::ExtraCliArgs,
        tail: String,
    ) -> Self {
        const {
            assert!(
                PREFIX + 4 + crate::provider::MAX_EXTRA_CLI_ARGS < MAX_COMMAND_ARGS,
                "provider command arguments must fit within MAX_COMMAND_ARGS"
            );
        }
        let mut items = Vec::with_capacity(PREFIX + 4 + extra.len() + 1);
        items.extend(prefix.into_iter().map(str::to_owned));
        if let Some((flag, schema)) = schema_flag {
            items.push(flag.to_owned());
            items.push(schema);
        }
        if let Some(model_name) = model {
            items.push("--model".to_owned());
            items.push(model_name.as_str().to_owned());
        }
        items.extend(extra.iter().map(|arg| arg.as_str().to_owned()));
        items.push(tail);
        Self { items }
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
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct ValidCommandStdin(String);

impl fmt::Debug for ValidCommandStdin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ValidCommandStdin(<redacted {} bytes>)", self.as_str().len())
    }
}

/// Typed error returned when constructing [`CommandStdin`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandStdinError(String);

impl fmt::Display for CommandStdinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for CommandStdinError {}

verin::verus! {
    /// Bounded UTF-8 payload written to child process standard input (`0..=4_194_304` bytes).
    ///
    /// Redacts raw payload bytes in [`fmt::Debug`] and [`fmt::Display`] so stdin
    /// secrets (such as `curl -K -` `Authorization` headers or prompt contents)
    /// never leak into diagnostic formatting.
    #[derive(PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct CommandStdin {
        inner: String,
    }

    #[cfg(verus_keep_ghost)]
    impl View for CommandStdin {
        type V = Seq<u8>;

        closed spec fn view(&self) -> Seq<u8> {
            vstd::utf8::encode_utf8(self.inner@)
        }
    }

    impl CommandStdin {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            vstd::utf8::encode_utf8(self.inner@).len() <= MAX_COMMAND_STDIN_BYTES
        }

        /// Construct a [`CommandStdin`] from a validated [`ValidCommandStdin`].
        fn from_valid(valid: ValidCommandStdin) -> (out: Self)
            ensures
                out@ == valid@,
                out@.len() <= MAX_COMMAND_STDIN_BYTES,
        {
            let inner = valid.into_inner();
            Self { inner }
        }

        /// Construct a [`CommandStdin`] infallibly from an owned validated
        /// [`crate::provider::PromptText`].
        #[inline]
        #[must_use]
        pub fn from_owned_prompt(prompt: crate::provider::PromptText) -> (out: Self)
            ensures
                out@ == prompt@,
                1 <= out@.len() && out@.len() <= crate::provider::MAX_PROMPT_BYTES,
                out@.len() <= MAX_COMMAND_STDIN_BYTES,
        {
            proof {
                lemma_prompt_bytes_fit_in_command_stdin();
            }
            let inner = prompt.into_inner();
            Self { inner }
        }

        /// Borrow the underlying UTF-8 payload as `&str`.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                vstd::utf8::encode_utf8(out@).len() <= MAX_COMMAND_STDIN_BYTES,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.inner.as_str()
        }
    }
}

impl Clone for CommandStdin {
    #[inline]
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone() }
    }
}

impl Default for CommandStdin {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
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
            .map(Self::from_valid)
            .map_err(|err| CommandStdinError(err.to_string()))
    }

    /// Construct a [`CommandStdin`] infallibly by borrowing a validated
    /// [`crate::provider::PromptText`].
    #[inline]
    #[must_use]
    pub fn from_prompt(prompt: &crate::provider::PromptText) -> Self {
        Self::from_owned_prompt(prompt.clone())
    }
}

impl Deref for CommandStdin {
    type Target = str;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl fmt::Debug for CommandStdin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CommandStdin(<redacted {} bytes>)", self.inner.len())
    }
}

impl fmt::Display for CommandStdin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<redacted {} bytes>", self.inner.len())
    }
}

impl FromStr for CommandStdin {
    type Err = CommandStdinError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s.to_owned())
    }
}

impl From<crate::provider::PromptText> for CommandStdin {
    #[inline]
    fn from(prompt: crate::provider::PromptText) -> Self {
        Self::from_owned_prompt(prompt)
    }
}

impl From<&crate::provider::PromptText> for CommandStdin {
    #[inline]
    fn from(prompt: &crate::provider::PromptText) -> Self {
        Self::from_prompt(prompt)
    }
}

/// Child-process exit status code (`0..=255`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(transparent)]
#[schemars(transparent)]
pub struct ExitCode(u8);

impl ExitCode {
    /// Normal zero exit code (`0`).
    pub const SUCCESS: Self = Self(0);

    /// Construct an [`ExitCode`] from any `u8` (`0..=255`).
    #[inline]
    #[must_use]
    pub const fn new(raw: u8) -> Self {
        Self(raw)
    }

    /// Construct an [`ExitCode`] at compile time (`0..=255`).
    #[inline]
    #[must_use]
    pub const fn const_new<const N: u8>() -> Self {
        Self(N)
    }

    /// Return the underlying `u8` exit code value.
    #[inline]
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self.0
    }
}

impl From<u8> for ExitCode {
    #[inline]
    fn from(raw: u8) -> Self {
        Self(raw)
    }
}

impl fmt::Display for ExitCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Typed error returned when constructing a [`NonZeroExitCode`] from `0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ZeroExitCodeError;

impl fmt::Display for ZeroExitCodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("non-zero exit code must be in 1..=255")
    }
}

impl core::error::Error for ZeroExitCodeError {}

/// Non-zero child-process exit status code (`1..=255`).
///
/// Backed by [`core::num::NonZeroU8`] so `0` is unrepresentable in layout and
/// `Option<NonZeroExitCode>` has niche-optimized 1-byte size.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(transparent)]
#[schemars(transparent)]
pub struct NonZeroExitCode(core::num::NonZeroU8);

const _: () =
    assert!(core::mem::size_of::<Option<NonZeroExitCode>>() == core::mem::size_of::<u8>());

impl NonZeroExitCode {
    /// Construct a [`NonZeroExitCode`] infallibly from a [`core::num::NonZeroU8`].
    #[inline]
    #[must_use]
    pub const fn new(raw: core::num::NonZeroU8) -> Self {
        Self(raw)
    }

    /// Construct a [`NonZeroExitCode`] at compile time (`1..=255`).
    #[inline]
    #[must_use]
    pub const fn const_new<const N: u8>() -> Self {
        const {
            #[allow(
                clippy::panic,
                reason = "const-evaluated compile-time guard enforcing NonZeroExitCode in 1..=255"
            )]
            match core::num::NonZeroU8::new(N) {
                Some(nz) => Self(nz),
                None => core::panic!("NonZeroExitCode constant must be in 1..=255"),
            }
        }
    }

    /// Validate `raw` (`1..=255`) and construct a [`NonZeroExitCode`].
    ///
    /// # Errors
    ///
    /// Returns [`ZeroExitCodeError`] when `raw == 0`.
    #[inline]
    pub const fn try_new(raw: u8) -> Result<Self, ZeroExitCodeError> {
        match core::num::NonZeroU8::new(raw) {
            Some(nz) => Ok(Self(nz)),
            None => Err(ZeroExitCodeError),
        }
    }

    /// Return the underlying non-zero `u8` exit code value (`1..=255`).
    #[inline]
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self.0.get()
    }

    /// Return the underlying [`core::num::NonZeroU8`] value.
    #[inline]
    #[must_use]
    pub const fn as_non_zero(self) -> core::num::NonZeroU8 {
        self.0
    }
}

impl From<core::num::NonZeroU8> for NonZeroExitCode {
    #[inline]
    fn from(raw: core::num::NonZeroU8) -> Self {
        Self(raw)
    }
}

impl From<NonZeroExitCode> for ExitCode {
    #[inline]
    fn from(code: NonZeroExitCode) -> Self {
        Self(code.as_u8())
    }
}

impl fmt::Display for NonZeroExitCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Unsuccessful child-process termination outcome separating non-zero exit codes from signal termination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailedProcessExit {
    /// Process exited normally with a non-zero [`NonZeroExitCode`] (`1..=255`).
    Exited(NonZeroExitCode),
    /// Process was terminated by an OS signal and produced no exit code.
    Signaled,
}

impl FailedProcessExit {
    /// Widen this failed termination outcome into a [`ProcessExit`].
    #[inline]
    #[must_use]
    pub fn into_process_exit(self) -> ProcessExit {
        match self {
            Self::Exited(code) => ProcessExit::Exited(code.into()),
            Self::Signaled => ProcessExit::Signaled,
        }
    }

    /// Return the bounded [`NonZeroExitCode`] when exited normally, or `None` if signaled.
    #[inline]
    #[must_use]
    pub const fn exit_code(self) -> Option<NonZeroExitCode> {
        match self {
            Self::Exited(code) => Some(code),
            Self::Signaled => None,
        }
    }
}

impl fmt::Display for FailedProcessExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.into_process_exit().fmt(f)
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

    /// Narrow an unsuccessful [`ProcessExit`] into a [`FailedProcessExit`],
    /// returning `None` for [`ProcessExit::SUCCESS`].
    #[inline]
    #[must_use]
    pub fn into_failed(self) -> Option<FailedProcessExit> {
        match self {
            Self::Exited(code) => core::num::NonZeroU8::new(code.as_u8())
                .map(|nz| FailedProcessExit::Exited(NonZeroExitCode::new(nz))),
            Self::Signaled => Some(FailedProcessExit::Signaled),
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

/// Closed classification recording how child process standard input completed.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StdinDeliveryState {
    /// No standard input payload was configured for the child process.
    #[verin(wire = "not_provided")]
    NotProvided,
    /// All configured standard input bytes were written and the pipe closed cleanly.
    #[verin(wire = "delivered")]
    Delivered,
    /// Child process closed its standard input pipe early (`BrokenPipe`) before
    /// reading every byte while still completing with an exit outcome.
    #[verin(wire = "child_exited_early")]
    ChildExitedEarly,
}

impl Default for StdinDeliveryState {
    #[inline]
    fn default() -> Self {
        Self::NotProvided
    }
}

/// Closed classification stating the OS process-tree containment tier enforced
/// for a spawned child process.
///
/// Distinguishes unbreakable full-tree containment (such as Linux delegated
/// cgroup v2 `cgroup.kill` + `cgroup.procs` confirmation, which terminates
/// descendants even after `setsid()`) from POSIX process-group isolation
/// (`setpgid` / `kill(-pgid, SIGKILL)`), which cannot reach descendants that
/// invoke `setsid()`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ContainmentTier {
    /// OS-level full process-tree containment guarantees termination of every
    /// descendant, including processes that invoke `setsid()`.
    #[verin(wire = "full_containment")]
    FullContainment,
    /// POSIX process-group isolation only; terminates same-group descendants
    /// but cannot prevent or reach descendants that escape via `setsid()`.
    #[verin(wire = "process_group_only")]
    ProcessGroupOnly,
}

impl Default for ContainmentTier {
    #[inline]
    fn default() -> Self {
        Self::ProcessGroupOnly
    }
}

/// Closed observation recording whether descendants that invoke `setsid()` were
/// contained, remained unverified under process-group-only isolation, or were
/// observed escaping.
///
/// [`ContainmentTier::ProcessGroupOnly`] can never legally pair with
/// [`Self::Contained`]; callers must fail closed to
/// [`Self::UnverifiedProcessGroupOnly`] or [`Self::EscapeDetected`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SessionEscapeStatus {
    /// Full-tree containment confirmed zero surviving descendants, including
    /// any process that called `setsid()`.
    #[verin(wire = "contained")]
    Contained,
    /// Termination ran under [`ContainmentTier::ProcessGroupOnly`], where
    /// `setsid()` descendants cannot be reliably observed or terminated without
    /// racy PID-walking heuristics.
    #[verin(wire = "unverified_process_group_only")]
    UnverifiedProcessGroupOnly,
    /// A `setsid()`-escaping descendant was explicitly observed surviving
    /// process-group-only termination.
    #[verin(wire = "escape_detected")]
    EscapeDetected,
}

impl Default for SessionEscapeStatus {
    #[inline]
    fn default() -> Self {
        Self::UnverifiedProcessGroupOnly
    }
}

/// Closed classification of the mechanical proof basis that confirmed a child
/// process and its managed process subtree or process group are no longer
/// running.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TerminationProofBasis {
    /// Linux delegated cgroup v2 `cgroup.kill` ran, `<leaf>/cgroup.procs` was
    /// confirmed empty, the leaf directory was removed, and the leader was
    /// reaped.
    #[verin(wire = "cgroup_v2_empty")]
    CgroupV2Empty,
    /// Direct child leader was reaped while process-group inspection confirmed
    /// zero live members remained.
    #[verin(wire = "leader_and_group_reaped")]
    LeaderAndGroupReaped,
    /// Direct child leader was reaped under restricted process visibility and
    /// a post-reap absence probe confirmed the process group is gone.
    #[verin(wire = "leader_reaped_group_absent")]
    LeaderReapedGroupAbsent,
    /// Background worker thread exited with no retained unconfirmed child handle.
    #[verin(wire = "threaded_worker_exited")]
    ThreadedWorkerExited,
    /// A [`SpawnedProcess`] handle returned completed [`ProcessOutput`] via
    /// [`SpawnedProcess::try_wait`].
    #[verin(wire = "output_reaped")]
    OutputReaped,
}

verin::verus! {
    impl StdinDeliveryState {
        /// Spec predicate for [`Self::is_complete`].
        pub open spec fn spec_is_complete(self) -> bool {
            self == StdinDeliveryState::NotProvided || self == StdinDeliveryState::Delivered
        }

        /// Spec predicate for [`Self::was_interrupted_by_early_exit`].
        pub open spec fn spec_was_interrupted_by_early_exit(self) -> bool {
            self == StdinDeliveryState::ChildExitedEarly
        }

        /// Spec predicate for [`Self::had_payload`].
        pub open spec fn spec_had_payload(self) -> bool {
            self != StdinDeliveryState::NotProvided
        }

        /// Return `true` when standard input either had no payload or finished
        /// writing without hitting an early-exit broken pipe.
        #[inline]
        #[must_use]
        pub const fn is_complete(self) -> (out: bool)
            ensures
                out == self.spec_is_complete(),
        {
            matches!(self, Self::NotProvided | Self::Delivered)
        }

        /// Return `true` if and only if the child exited early before reading
        /// all standard input bytes (`BrokenPipe`).
        #[inline]
        #[must_use]
        pub const fn was_interrupted_by_early_exit(self) -> (out: bool)
            ensures
                out == self.spec_was_interrupted_by_early_exit(),
        {
            matches!(self, Self::ChildExitedEarly)
        }

        /// Return `true` when non-empty standard input bytes were provided.
        #[inline]
        #[must_use]
        pub const fn had_payload(self) -> (out: bool)
            ensures
                out == self.spec_had_payload(),
        {
            !matches!(self, Self::NotProvided)
        }
    }

    /// Formal proof that [`StdinDeliveryState::is_complete`] and
    /// [`StdinDeliveryState::was_interrupted_by_early_exit`] partition all
    /// states cleanly and that early exit implies a payload was provided.
    pub proof fn lemma_stdin_delivery_partition(state: StdinDeliveryState)
        ensures
            state.spec_is_complete() != state.spec_was_interrupted_by_early_exit(),
            state.spec_was_interrupted_by_early_exit() ==> state.spec_had_payload(),
    {
    }

    impl ContainmentTier {
        /// Spec predicate for [`Self::guarantees_full_tree_containment`].
        pub open spec fn spec_guarantees_full_tree_containment(self) -> bool {
            self == ContainmentTier::FullContainment
        }

        /// Spec predicate for [`Self::is_process_group_only`].
        pub open spec fn spec_is_process_group_only(self) -> bool {
            self == ContainmentTier::ProcessGroupOnly
        }

        /// Return `true` if and only if OS-level full process-tree containment
        /// guarantees termination of descendants even after `setsid()`.
        #[inline]
        #[must_use]
        pub const fn guarantees_full_tree_containment(self) -> (out: bool)
            ensures
                out == self.spec_guarantees_full_tree_containment(),
        {
            matches!(self, Self::FullContainment)
        }

        /// Return `true` if and only if containment is limited to POSIX
        /// process-group isolation and cannot guarantee `setsid()` containment.
        #[inline]
        #[must_use]
        pub const fn is_process_group_only(self) -> (out: bool)
            ensures
                out == self.spec_is_process_group_only(),
        {
            matches!(self, Self::ProcessGroupOnly)
        }

        /// Spec predicate stating whether `self` legally permits `status`.
        ///
        /// [`Self::FullContainment`] requires [`SessionEscapeStatus::Contained`],
        /// while [`Self::ProcessGroupOnly`] forbids [`SessionEscapeStatus::Contained`]
        /// and permits only [`SessionEscapeStatus::UnverifiedProcessGroupOnly`] or
        /// [`SessionEscapeStatus::EscapeDetected`].
        pub open spec fn spec_permits_escape_status(self, status: SessionEscapeStatus) -> bool {
            match self {
                ContainmentTier::FullContainment => status == SessionEscapeStatus::Contained,
                ContainmentTier::ProcessGroupOnly => status != SessionEscapeStatus::Contained,
            }
        }

        /// Return `true` if and only if `self` legally permits `status`.
        #[inline]
        #[must_use]
        pub const fn permits_escape_status(self, status: SessionEscapeStatus) -> (out: bool)
            ensures
                out == self.spec_permits_escape_status(status),
        {
            match self {
                Self::FullContainment => matches!(status, SessionEscapeStatus::Contained),
                Self::ProcessGroupOnly => !matches!(status, SessionEscapeStatus::Contained),
            }
        }

        /// Fail-closed normalization pairing a declared [`ContainmentTier`]
        /// with an observed [`SessionEscapeStatus`].
        ///
        /// Guarantees that [`Self::ProcessGroupOnly`] never claims
        /// [`SessionEscapeStatus::Contained`] and that any observed
        /// [`SessionEscapeStatus::EscapeDetected`] downgrades the effective
        /// containment tier to [`Self::ProcessGroupOnly`].
        #[inline]
        #[must_use]
        pub const fn resolve_escape_status(
            self,
            observed: SessionEscapeStatus,
        ) -> (out: (ContainmentTier, SessionEscapeStatus))
            ensures
                out.0.spec_permits_escape_status(out.1),
                self == ContainmentTier::ProcessGroupOnly ==> (
                    out.0 == ContainmentTier::ProcessGroupOnly
                        && out.1 != SessionEscapeStatus::Contained
                ),
                observed == SessionEscapeStatus::EscapeDetected ==> (
                    out.0 == ContainmentTier::ProcessGroupOnly
                        && out.1 == SessionEscapeStatus::EscapeDetected
                ),
                (self == ContainmentTier::FullContainment
                    && observed == SessionEscapeStatus::Contained) ==> (
                    out.0 == ContainmentTier::FullContainment
                        && out.1 == SessionEscapeStatus::Contained
                ),
        {
            match (self, observed) {
                (Self::FullContainment, SessionEscapeStatus::Contained) => {
                    (Self::FullContainment, SessionEscapeStatus::Contained)
                }
                (Self::FullContainment, SessionEscapeStatus::UnverifiedProcessGroupOnly)
                | (
                    Self::ProcessGroupOnly,
                    SessionEscapeStatus::Contained
                    | SessionEscapeStatus::UnverifiedProcessGroupOnly,
                ) => (Self::ProcessGroupOnly, SessionEscapeStatus::UnverifiedProcessGroupOnly),
                (Self::FullContainment | Self::ProcessGroupOnly, SessionEscapeStatus::EscapeDetected) => {
                    (Self::ProcessGroupOnly, SessionEscapeStatus::EscapeDetected)
                }
            }
        }
    }

    impl SessionEscapeStatus {
        /// Spec predicate for [`Self::is_contained`].
        pub open spec fn spec_is_contained(self) -> bool {
            self == SessionEscapeStatus::Contained
        }

        /// Spec predicate for [`Self::is_unverified`].
        pub open spec fn spec_is_unverified(self) -> bool {
            self == SessionEscapeStatus::UnverifiedProcessGroupOnly
        }

        /// Spec predicate for [`Self::is_escape_detected`].
        pub open spec fn spec_is_escape_detected(self) -> bool {
            self == SessionEscapeStatus::EscapeDetected
        }

        /// Return `true` if and only if full-tree containment proved zero
        /// surviving descendants, including `setsid()` children.
        #[inline]
        #[must_use]
        pub const fn is_contained(self) -> (out: bool)
            ensures
                out == self.spec_is_contained(),
        {
            matches!(self, Self::Contained)
        }

        /// Return `true` if and only if termination ran under process-group-only
        /// isolation where `setsid()` descendants cannot be reliably verified.
        #[inline]
        #[must_use]
        pub const fn is_unverified(self) -> (out: bool)
            ensures
                out == self.spec_is_unverified(),
        {
            matches!(self, Self::UnverifiedProcessGroupOnly)
        }

        /// Return `true` if and only if a `setsid()`-escaping descendant was
        /// explicitly observed surviving process-group termination.
        #[inline]
        #[must_use]
        pub const fn is_escape_detected(self) -> (out: bool)
            ensures
                out == self.spec_is_escape_detected(),
        {
            matches!(self, Self::EscapeDetected)
        }
    }

    /// Formal proof that [`ContainmentTier::FullContainment`] and
    /// [`ContainmentTier::ProcessGroupOnly`] cleanly partition all containment
    /// tiers and that [`ContainmentTier::ProcessGroupOnly`] never claims
    /// guaranteed full-tree containment.
    pub proof fn lemma_containment_tier_partition(tier: ContainmentTier)
        ensures
            tier.spec_guarantees_full_tree_containment() != tier.spec_is_process_group_only(),
            ContainmentTier::FullContainment.spec_guarantees_full_tree_containment(),
            !ContainmentTier::ProcessGroupOnly.spec_guarantees_full_tree_containment(),
    {
    }

    /// Formal proof that [`SessionEscapeStatus`] predicates partition all three
    /// variants into mutually exclusive, exhaustive states.
    pub proof fn lemma_session_escape_status_partition(status: SessionEscapeStatus)
        ensures
            status.spec_is_contained() || status.spec_is_unverified() || status.spec_is_escape_detected(),
            !(status.spec_is_contained() && status.spec_is_unverified()),
            !(status.spec_is_contained() && status.spec_is_escape_detected()),
            !(status.spec_is_unverified() && status.spec_is_escape_detected()),
    {
    }

    /// Formal proof that [`ContainmentTier::ProcessGroupOnly`] never permits
    /// [`SessionEscapeStatus::Contained`] and must fail closed as
    /// [`SessionEscapeStatus::UnverifiedProcessGroupOnly`] or
    /// [`SessionEscapeStatus::EscapeDetected`].
    pub proof fn lemma_process_group_only_never_contained(status: SessionEscapeStatus)
        ensures
            ContainmentTier::ProcessGroupOnly.spec_permits_escape_status(status)
                ==> !status.spec_is_contained(),
            !ContainmentTier::ProcessGroupOnly
                .spec_permits_escape_status(SessionEscapeStatus::Contained),
            ContainmentTier::ProcessGroupOnly
                .spec_permits_escape_status(SessionEscapeStatus::UnverifiedProcessGroupOnly),
            ContainmentTier::ProcessGroupOnly
                .spec_permits_escape_status(SessionEscapeStatus::EscapeDetected),
            ContainmentTier::FullContainment
                .spec_permits_escape_status(SessionEscapeStatus::Contained),
    {
    }

    impl TerminationProofBasis {
        /// Spec predicate for [`Self::is_os_group_proof`].
        pub open spec fn spec_is_os_group_proof(self) -> bool {
            self == TerminationProofBasis::CgroupV2Empty
                || self == TerminationProofBasis::LeaderAndGroupReaped
                || self == TerminationProofBasis::LeaderReapedGroupAbsent
        }

        /// Spec predicate for [`Self::is_full_tree_containment_proof`].
        pub open spec fn spec_is_full_tree_containment_proof(self) -> bool {
            self == TerminationProofBasis::CgroupV2Empty
        }

        /// Return `true` when termination was proved at the OS process-group or
        /// delegated cgroup v2 boundary rather than only via a threaded or
        /// synthetic wrapper.
        #[inline]
        #[must_use]
        pub const fn is_os_group_proof(self) -> (out: bool)
            ensures
                out == self.spec_is_os_group_proof(),
        {
            matches!(
                self,
                Self::CgroupV2Empty | Self::LeaderAndGroupReaped | Self::LeaderReapedGroupAbsent
            )
        }

        /// Return `true` if and only if termination was proved by an empty
        /// Linux delegated cgroup v2 leaf (`cgroup.kill` + empty `cgroup.procs`).
        #[inline]
        #[must_use]
        pub const fn is_full_tree_containment_proof(self) -> (out: bool)
            ensures
                out == self.spec_is_full_tree_containment_proof(),
        {
            matches!(self, Self::CgroupV2Empty)
        }
    }

    /// Sealed witness proving a child process and its managed containment scope
    /// reached confirmed termination.
    ///
    /// Fields are private and constructors are crate-sealed so no caller can
    /// fabricate a confirmed stop outcome without executing a verified reap or
    /// termination-confirmation path. A Verus type invariant enforces that
    /// [`ContainmentTier::ProcessGroupOnly`] can never carry
    /// [`SessionEscapeStatus::Contained`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct ConfirmedTermination {
        basis: TerminationProofBasis,
        containment_tier: ContainmentTier,
        escape_status: SessionEscapeStatus,
    }

    impl ConfirmedTermination {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.containment_tier.spec_permits_escape_status(self.escape_status)
                && (self.basis == TerminationProofBasis::CgroupV2Empty
                    ==> self.containment_tier == ContainmentTier::FullContainment)
        }

        /// Spec accessor for the proof basis recorded inside this witness.
        pub closed spec fn spec_basis(self) -> TerminationProofBasis {
            self.basis
        }

        /// Spec accessor for the [`ContainmentTier`] recorded inside this witness.
        pub closed spec fn spec_containment_tier(self) -> ContainmentTier {
            self.containment_tier
        }

        /// Spec accessor for the [`SessionEscapeStatus`] recorded inside this witness.
        pub closed spec fn spec_escape_status(self) -> SessionEscapeStatus {
            self.escape_status
        }

        /// Mint a witness after Linux delegated cgroup v2 `cgroup.kill`, empty
        /// `cgroup.procs` confirmation, leaf removal, and leader reaping all
        /// succeeded.
        #[inline]
        #[must_use]
        pub(crate) const fn from_cgroup_v2_reaped() -> (out: Self)
            ensures
                out.spec_basis() == TerminationProofBasis::CgroupV2Empty,
                out.spec_basis().spec_is_os_group_proof(),
                out.spec_basis().spec_is_full_tree_containment_proof(),
                out.spec_containment_tier() == ContainmentTier::FullContainment,
                out.spec_escape_status() == SessionEscapeStatus::Contained,
        {
            Self {
                basis: TerminationProofBasis::CgroupV2Empty,
                containment_tier: ContainmentTier::FullContainment,
                escape_status: SessionEscapeStatus::Contained,
            }
        }

        /// Mint a witness after both containment stop confirmation and leader
        /// reaping succeeded, normalizing `(tier, observed)` fail-closed so
        /// [`ContainmentTier::ProcessGroupOnly`] never claims
        /// [`SessionEscapeStatus::Contained`].
        #[inline]
        #[must_use]
        pub(crate) const fn from_reaped_group(
            tier: ContainmentTier,
            observed: SessionEscapeStatus,
        ) -> (out: Self)
            ensures
                out.spec_basis().spec_is_os_group_proof(),
                out.spec_containment_tier().spec_permits_escape_status(out.spec_escape_status()),
                tier == ContainmentTier::ProcessGroupOnly ==> (
                    out.spec_basis() == TerminationProofBasis::LeaderAndGroupReaped
                        && out.spec_containment_tier() == ContainmentTier::ProcessGroupOnly
                        && !out.spec_escape_status().spec_is_contained()
                ),
                (tier == ContainmentTier::FullContainment
                    && observed == SessionEscapeStatus::Contained) ==> (
                    out.spec_basis() == TerminationProofBasis::CgroupV2Empty
                        && out.spec_containment_tier() == ContainmentTier::FullContainment
                        && out.spec_escape_status() == SessionEscapeStatus::Contained
                ),
        {
            let (effective_tier, effective_escape) = tier.resolve_escape_status(observed);
            match effective_tier {
                ContainmentTier::FullContainment => Self {
                    basis: TerminationProofBasis::CgroupV2Empty,
                    containment_tier: effective_tier,
                    escape_status: effective_escape,
                },
                ContainmentTier::ProcessGroupOnly => Self {
                    basis: TerminationProofBasis::LeaderAndGroupReaped,
                    containment_tier: effective_tier,
                    escape_status: effective_escape,
                },
            }
        }

        /// Mint a witness after leader reaping and post-reap group-absence
        /// confirmation succeeded under restricted process visibility,
        /// failing closed on `(tier, observed)`.
        #[inline]
        #[must_use]
        pub(crate) const fn from_reaped_group_absent(
            tier: ContainmentTier,
            observed: SessionEscapeStatus,
        ) -> (out: Self)
            ensures
                out.spec_basis() == TerminationProofBasis::LeaderReapedGroupAbsent,
                out.spec_basis().spec_is_os_group_proof(),
                out.spec_containment_tier().spec_permits_escape_status(out.spec_escape_status()),
                tier == ContainmentTier::ProcessGroupOnly ==> (
                    out.spec_containment_tier() == ContainmentTier::ProcessGroupOnly
                        && !out.spec_escape_status().spec_is_contained()
                ),
        {
            let (effective_tier, effective_escape) = tier.resolve_escape_status(observed);
            Self {
                basis: TerminationProofBasis::LeaderReapedGroupAbsent,
                containment_tier: effective_tier,
                escape_status: effective_escape,
            }
        }

        /// Mint a witness after a background worker thread exited cleanly with
        /// no retained unconfirmed stop handle.
        #[inline]
        #[must_use]
        pub(crate) const fn from_threaded_worker_exit() -> (out: Self)
            ensures
                out.spec_basis() == TerminationProofBasis::ThreadedWorkerExited,
                !out.spec_basis().spec_is_os_group_proof(),
                out.spec_containment_tier() == ContainmentTier::ProcessGroupOnly,
                out.spec_escape_status() == SessionEscapeStatus::UnverifiedProcessGroupOnly,
        {
            Self {
                basis: TerminationProofBasis::ThreadedWorkerExited,
                containment_tier: ContainmentTier::ProcessGroupOnly,
                escape_status: SessionEscapeStatus::UnverifiedProcessGroupOnly,
            }
        }

        /// Mint a witness when a [`SpawnedProcess`] handle returned completed
        /// [`ProcessOutput`] carrying `tier` from [`SpawnedProcess::try_wait`].
        #[inline]
        #[must_use]
        pub(crate) const fn from_output_reaped(tier: ContainmentTier) -> (out: Self)
            ensures
                out.spec_basis() == TerminationProofBasis::OutputReaped,
                !out.spec_basis().spec_is_os_group_proof(),
                out.spec_containment_tier() == tier,
                out.spec_containment_tier().spec_permits_escape_status(out.spec_escape_status()),
        {
            let escape_status = match tier {
                ContainmentTier::FullContainment => SessionEscapeStatus::Contained,
                ContainmentTier::ProcessGroupOnly => {
                    SessionEscapeStatus::UnverifiedProcessGroupOnly
                }
            };
            Self { basis: TerminationProofBasis::OutputReaped, containment_tier: tier, escape_status }
        }

        /// Return the mechanical [`TerminationProofBasis`] that minted this witness.
        #[inline]
        #[must_use]
        pub const fn basis(self) -> (out: TerminationProofBasis)
            ensures
                out == self.spec_basis(),
        {
            self.basis
        }

        /// Return the [`ContainmentTier`] established by this witness.
        #[inline]
        #[must_use]
        pub fn containment_tier(self) -> (out: ContainmentTier)
            ensures
                out == self.spec_containment_tier(),
                out.spec_permits_escape_status(self.spec_escape_status()),
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            self.containment_tier
        }

        /// Return the [`SessionEscapeStatus`] established by this witness.
        #[inline]
        #[must_use]
        pub fn escape_status(self) -> (out: SessionEscapeStatus)
            ensures
                out == self.spec_escape_status(),
                self.spec_containment_tier().spec_permits_escape_status(out),
                self.spec_containment_tier() == ContainmentTier::ProcessGroupOnly
                    ==> !out.spec_is_contained(),
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            self.escape_status
        }

        /// Return `true` when this witness was minted by an OS cgroup v2 or
        /// process-group reaping or post-reap absence proof.
        #[inline]
        #[must_use]
        pub const fn is_os_group_confirmed(self) -> (out: bool)
            ensures
                out == self.spec_basis().spec_is_os_group_proof(),
        {
            self.basis.is_os_group_proof()
        }

        /// Return `true` if and only if this witness guarantees full-tree
        /// containment (including `setsid()` descendants).
        #[inline]
        #[must_use]
        pub fn guarantees_full_tree_containment(self) -> (out: bool)
            ensures
                out == self.spec_containment_tier().spec_guarantees_full_tree_containment(),
                out <==> self.spec_escape_status().spec_is_contained(),
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            self.containment_tier.guarantees_full_tree_containment()
        }
    }

    /// Formal proof that OS containment proof bases are classified as
    /// OS-confirmed while threaded and synthetic output bases are not, and
    /// only [`TerminationProofBasis::CgroupV2Empty`] proves full-tree
    /// containment.
    pub proof fn lemma_os_group_witnesses_are_confirmed()
        ensures
            TerminationProofBasis::CgroupV2Empty.spec_is_os_group_proof(),
            TerminationProofBasis::CgroupV2Empty.spec_is_full_tree_containment_proof(),
            TerminationProofBasis::LeaderAndGroupReaped.spec_is_os_group_proof(),
            !TerminationProofBasis::LeaderAndGroupReaped.spec_is_full_tree_containment_proof(),
            TerminationProofBasis::LeaderReapedGroupAbsent.spec_is_os_group_proof(),
            !TerminationProofBasis::LeaderReapedGroupAbsent.spec_is_full_tree_containment_proof(),
            !TerminationProofBasis::ThreadedWorkerExited.spec_is_os_group_proof(),
            !TerminationProofBasis::ThreadedWorkerExited.spec_is_full_tree_containment_proof(),
            !TerminationProofBasis::OutputReaped.spec_is_os_group_proof(),
            !TerminationProofBasis::OutputReaped.spec_is_full_tree_containment_proof(),
    {
    }

    /// Formal proof that every [`ConfirmedTermination`] witness satisfies the
    /// containment-honesty invariant: [`ContainmentTier::ProcessGroupOnly`]
    /// never carries [`SessionEscapeStatus::Contained`], and
    /// [`SessionEscapeStatus::Contained`] implies
    /// [`ContainmentTier::FullContainment`].
    pub proof fn lemma_confirmed_termination_honesty(tracked witness: &ConfirmedTermination)
        ensures
            witness.spec_containment_tier().spec_permits_escape_status(witness.spec_escape_status()),
            witness.spec_containment_tier().spec_is_process_group_only()
                ==> !witness.spec_escape_status().spec_is_contained(),
            witness.spec_escape_status().spec_is_contained()
                ==> witness.spec_containment_tier().spec_guarantees_full_tree_containment(),
            witness.spec_basis().spec_is_full_tree_containment_proof()
                ==> witness.spec_containment_tier().spec_guarantees_full_tree_containment(),
    {
        vstd::prelude::use_type_invariant(witness);
    }
}

/// Captured termination status, stdin delivery classification, containment
/// tier, and UTF-8 output streams from a completed child process.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutput {
    /// Structured process exit outcome (bounded [`ExitCode`] or signal termination).
    pub exit: ProcessExit,
    /// Captured standard output decoded lossily to UTF-8.
    pub stdout: String,
    /// Captured standard error decoded lossily to UTF-8.
    pub stderr: String,
    /// Closed classification recording how standard input bytes completed.
    pub stdin_delivery: StdinDeliveryState,
    /// Closed classification recording the OS process-tree containment tier
    /// enforced for this process invocation.
    pub containment_tier: ContainmentTier,
}

impl ProcessOutput {
    /// Construct a [`ProcessOutput`] with [`StdinDeliveryState::NotProvided`]
    /// and fail-closed [`ContainmentTier::ProcessGroupOnly`].
    #[inline]
    #[must_use]
    pub fn new(exit: ProcessExit, stdout: impl Into<String>, stderr: impl Into<String>) -> Self {
        Self {
            exit,
            stdout: stdout.into(),
            stderr: stderr.into(),
            stdin_delivery: StdinDeliveryState::NotProvided,
            containment_tier: ContainmentTier::ProcessGroupOnly,
        }
    }

    /// Override the recorded [`StdinDeliveryState`] on this [`ProcessOutput`].
    #[inline]
    #[must_use]
    pub const fn with_stdin_delivery(mut self, stdin_delivery: StdinDeliveryState) -> Self {
        self.stdin_delivery = stdin_delivery;
        self
    }

    /// Override the recorded [`ContainmentTier`] on this [`ProcessOutput`].
    #[inline]
    #[must_use]
    pub const fn with_containment_tier(mut self, containment_tier: ContainmentTier) -> Self {
        self.containment_tier = containment_tier;
        self
    }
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
    /// Child process exceeded its bounded wall-clock timeout and was terminated.
    TimedOut {
        /// Enforced wall-clock timeout bound.
        timeout: CliTimeoutSecs,
    },
    /// Child process termination could not be confirmed after bounded cleanup
    /// retries; callers must retain scheduler capacity until stop is confirmed.
    UnconfirmedTermination(String),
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
            Self::TimedOut { timeout } => {
                write!(f, "process exceeded wall-clock timeout of {}s", timeout.as_u16())
            }
            Self::UnconfirmedTermination(detail) => {
                write!(f, "unconfirmed process termination: {detail}")
            }
            Self::NoScriptedResponse => write!(f, "no scripted process response remaining"),
        }
    }
}

impl core::error::Error for ProcessError {}

/// Execution failure separating confirmed terminal errors from unconfirmed
/// terminations that may carry a still-live child handle.
#[derive(Debug)]
pub enum ProcessFailure {
    /// Execution failed with confirmed termination and no live child handle.
    Terminal(ProcessError),
    /// Termination remains unconfirmed; callers must retain capacity until any
    /// attached stop handle confirms termination.
    Unconfirmed {
        /// Structured process execution error.
        error: ProcessError,
        /// Still-live child handle retained atomically alongside `error` when
        /// termination remains unconfirmed.
        stop_handle: Option<BoxedSpawnedProcess>,
    },
}

impl ProcessFailure {
    /// Wrap a [`ProcessError`] with no retained unconfirmed stop handle.
    ///
    /// [`ProcessError::UnconfirmedTermination`] maps to [`Self::Unconfirmed`]
    /// with `stop_handle: None`; all other errors map to [`Self::Terminal`].
    #[inline]
    #[must_use]
    pub fn from_error(error: ProcessError) -> Self {
        match error {
            ProcessError::UnconfirmedTermination(detail) => Self::Unconfirmed {
                error: ProcessError::UnconfirmedTermination(detail),
                stop_handle: None,
            },
            other => Self::Terminal(other),
        }
    }

    /// Wrap a [`ProcessError`] together with its still-live child handle.
    #[inline]
    #[must_use]
    pub const fn with_unconfirmed_stop(error: ProcessError, handle: BoxedSpawnedProcess) -> Self {
        Self::Unconfirmed { error, stop_handle: Some(handle) }
    }
}

const ORPHAN_REAPER_POLL_MS: u64 = 10;

trait OrphanStopHandle: Send {
    fn try_confirm_stopped(&mut self) -> bool;
}

impl OrphanStopHandle for BoxedSpawnedProcess {
    fn try_confirm_stopped(&mut self) -> bool {
        self.kill().is_ok() || self.poll_stop_status().is_confirmed()
    }
}

impl<C: ManagedChildPort + Send> OrphanStopHandle for ManagedProcess<C, SystemClock> {
    fn try_confirm_stopped(&mut self) -> bool {
        self.kill().is_ok() || self.poll_stop_status().is_confirmed()
    }
}

fn drive_orphan_stop_cleanup<H: OrphanStopHandle, Clk: ClockPort>(mut handle: H, clock: &Clk) {
    while !handle.try_confirm_stopped() {
        clock.sleep(Duration::from_millis(ORPHAN_REAPER_POLL_MS));
    }
}

fn adopt_orphan_stop_handle<H: OrphanStopHandle + 'static>(handle: H) {
    let clock = SystemClock::new();
    drop(
        thread::Builder::new()
            .name("symbiote-cli-orphan-reaper".to_owned())
            .spawn(move || drive_orphan_stop_cleanup(handle, &clock)),
    );
}

fn adopt_failure_stop_handle(failure: ProcessFailure) -> ProcessError {
    match failure {
        ProcessFailure::Terminal(error) => error,
        ProcessFailure::Unconfirmed { error, stop_handle } => {
            if let Some(handle) = stop_handle {
                adopt_orphan_stop_handle(handle);
            }
            error
        }
    }
}

fn timeout_secs_for_budget_ms(budget_ms: u64, ceiling: Option<CliTimeoutSecs>) -> CliTimeoutSecs {
    let secs = u16::try_from(budget_ms.div_ceil(1_000).clamp(1, u64::from(MAX_CLI_TIMEOUT_SECS)))
        .unwrap_or(MAX_CLI_TIMEOUT_SECS);
    let derived = NonZeroU16::new(secs)
        .and_then(|nz| CliTimeoutSecs::try_new(nz).ok())
        .unwrap_or(CliTimeoutSecs::MAX);
    ceiling.map_or(derived, |cap| derived.min(cap))
}

/// Injectable seam for executing local CLI commands synchronously.
pub trait ProcessRunner {
    /// Execute `spec` synchronously and return its captured [`ProcessOutput`].
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning, stream I/O, or timeout enforcement fails.
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError>;

    /// Return the runner's upper timeout ceiling, if it clamps per-invocation
    /// timeouts.
    ///
    /// [`StdProcessRunner`] returns `Some(self.timeout())` so callers computing
    /// durable submission deadlines match the runner's actual upper bound.
    #[must_use]
    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        None
    }

    /// Execute `spec` synchronously enforcing a per-invocation wall-clock `timeout`.
    ///
    /// Defaults to delegating to [`ProcessRunner::run`] for scripted runners.
    /// [`StdProcessRunner`] overrides this to enforce `min(self.timeout(), timeout)`
    /// via its injected [`ClockPort`].
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning, stream I/O, or timeout enforcement fails.
    fn run_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<ProcessOutput, ProcessError> {
        let _ = timeout;
        self.run(spec)
    }

    /// Execute `spec` synchronously enforcing `timeout` tightened to `budget_ms`
    /// milliseconds when `budget_ms` is shorter than `timeout.as_millis()`.
    ///
    /// Defaults to delegating to [`ProcessRunner::run_with_timeout`].
    /// [`StdProcessRunner`] overrides this to enforce exact sub-second
    /// remaining budgets propagated from durable submission deadlines.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning, stream I/O, or timeout enforcement fails.
    fn run_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<ProcessOutput, ProcessError> {
        let _ = budget_ms;
        self.run_with_timeout(spec, timeout)
    }

    /// Prepare a worker-thread [`ProcessRunner`] instance for one concurrent
    /// dispatch of `spec`.
    ///
    /// Defaults to cloning `self` and delegating to
    /// [`ProcessRunner::prepare_threaded_with`] so stateless or
    /// interior-synchronized runners (such as barrier-coordinated parallel
    /// runners) execute concurrently without holding a shared lock across
    /// blocking I/O. Value-stateful scripted runners such as
    /// [`FakeProcessRunner`] override both methods to record `spec` and dequeue
    /// the next scripted outcome on `self` before returning a single-use worker
    /// runner.
    #[must_use]
    fn prepare_threaded(&mut self, spec: &CommandSpec) -> Self
    where
        Self: Clone,
    {
        let fallback = self.clone();
        self.prepare_threaded_with(spec, fallback)
    }

    /// Prepare a worker-thread [`ProcessRunner`] instance for one concurrent
    /// dispatch of `spec`, given a pre-cloned `fallback` runner.
    ///
    /// Wrappers whose `Self: Clone` bound does not directly expose `R: Clone`
    /// (such as `CurlHttpTransport<R>`) delegate here after cloning themselves
    /// so stateful runners still advance their scripted queue while non-`Clone`
    /// synchronous runners remain supported.
    #[must_use]
    fn prepare_threaded_with(&mut self, spec: &CommandSpec, fallback: Self) -> Self
    where
        Self: Sized,
    {
        let _ = spec;
        fallback
    }

    /// Execute `spec` synchronously unless `cancelled` is already set.
    ///
    /// Defaults to checking `cancelled` before delegating to
    /// [`ProcessRunner::run`]. Lock-serialized wrappers such as
    /// [`SharedProcessRunner`] override this method to re-check `cancelled` after
    /// acquiring the lock so cancelled work queued behind a busy runner never
    /// starts once the lock is released.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning or stream I/O fails.
    fn run_cancellable(
        &mut self,
        spec: &CommandSpec,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        if cancelled.load(AtomicOrdering::Acquire) {
            return Ok(None);
        }
        self.run(spec).map(Some)
    }

    /// Execute `spec` synchronously with a per-invocation wall-clock `timeout`
    /// unless `cancelled` is already set.
    ///
    /// Defaults to delegating to [`ProcessRunner::run_cancellable`] so custom
    /// runners that override `run_cancellable` preserve their cancellation
    /// checks across timed dispatches. Runners enforcing per-call timeouts
    /// (such as [`StdProcessRunner`]) override both `run_with_timeout` and
    /// `run_cancellable_with_timeout`.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning, stream I/O, or timeout enforcement fails.
    fn run_cancellable_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        let _ = timeout;
        self.run_cancellable(spec, cancelled)
    }

    /// Execute `spec` synchronously with `timeout` tightened to `budget_ms`
    /// milliseconds unless `cancelled` is already set.
    ///
    /// Defaults to delegating to [`ProcessRunner::run_cancellable_with_timeout`].
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning, stream I/O, or timeout enforcement fails.
    fn run_cancellable_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        let _ = budget_ms;
        self.run_cancellable_with_timeout(spec, timeout, cancelled)
    }

    /// Execute `spec` synchronously with optional `timeout`, exact millisecond
    /// `budget_ms`, and cooperative `cancelled` flag, returning any still-live
    /// child handle atomically alongside [`ProcessError`] across any lock boundary.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessFailure`] carrying the [`ProcessError`] and any
    /// retained [`BoxedSpawnedProcess`] handle when termination could not be
    /// confirmed synchronously.
    fn run_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        if cancelled.is_some_and(|flag| flag.load(AtomicOrdering::Acquire)) {
            return Ok(None);
        }
        if budget_ms == Some(0) {
            let limit = timeout.or_else(|| self.max_timeout()).unwrap_or(CliTimeoutSecs::DEFAULT);
            return Err(ProcessFailure::from_error(ProcessError::TimedOut { timeout: limit }));
        }
        let result = match (cancelled, timeout, budget_ms) {
            (Some(flag), Some(limit), Some(ms)) => {
                self.run_cancellable_with_budget(spec, limit, ms, flag)
            }
            (Some(flag), None, Some(ms)) => {
                let limit = timeout_secs_for_budget_ms(ms, self.max_timeout());
                self.run_cancellable_with_budget(spec, limit, ms, flag)
            }
            (Some(flag), Some(limit), None) => self.run_cancellable_with_timeout(spec, limit, flag),
            (Some(flag), None, None) => self.run_cancellable(spec, flag),
            (None, Some(limit), Some(ms)) => self.run_with_budget(spec, limit, ms).map(Some),
            (None, None, Some(ms)) => {
                let limit = timeout_secs_for_budget_ms(ms, self.max_timeout());
                self.run_with_budget(spec, limit, ms).map(Some)
            }
            (None, Some(limit), None) => self.run_with_timeout(spec, limit).map(Some),
            (None, None, None) => self.run(spec).map(Some),
        };
        result.map_err(ProcessFailure::from_error)
    }

    /// Execute `spec` synchronously under an explicit scoped [`ChildEnvPolicy`],
    /// optional `timeout`, exact millisecond `budget_ms`, and cooperative
    /// `cancelled` flag.
    ///
    /// Defaults to ignoring `env_policy` and delegating to
    /// [`ProcessRunner::run_with_stop_handle`] for custom scripted runners.
    /// [`StdProcessRunner`], [`SharedProcessRunner`], and [`FakeProcessRunner`]
    /// override this to enforce or record the scoped `env_policy`.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessFailure`] carrying the [`ProcessError`] and any
    /// retained [`BoxedSpawnedProcess`] handle when termination could not be
    /// confirmed synchronously.
    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        let _ = env_policy;
        self.run_with_stop_handle(spec, timeout, budget_ms, cancelled)
    }
}

/// Non-destructive termination confirmation status reported by [`SpawnedProcess::poll_stop_status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessStopStatus {
    /// Execution is confirmed terminated and reaped with captured output and
    /// its sealed [`ConfirmedTermination`] witness.
    ConfirmedWithOutput {
        /// Captured child process output.
        output: ProcessOutput,
        /// Sealed proof witness confirming termination completed.
        termination: ConfirmedTermination,
    },
    /// Execution is confirmed terminated and reaped without usable output
    /// (for example, already terminated by timeout or cancellation), carrying
    /// its sealed [`ConfirmedTermination`] witness.
    ConfirmedStopped(ConfirmedTermination),
    /// Execution is still running.
    StillRunning,
    /// Termination state could not be confirmed; callers must retain capacity conservatively.
    Inconclusive,
}

impl ProcessStopStatus {
    /// Construct [`Self::ConfirmedWithOutput`] carrying a witness minted from a
    /// completed [`ProcessOutput`] and its [`ContainmentTier`].
    #[inline]
    #[must_use]
    pub const fn confirmed_with_output(output: ProcessOutput) -> Self {
        let tier = output.containment_tier;
        Self::ConfirmedWithOutput {
            output,
            termination: ConfirmedTermination::from_output_reaped(tier),
        }
    }

    /// Return `true` when termination has been confirmed with a sealed
    /// [`ConfirmedTermination`] witness.
    #[inline]
    #[must_use]
    pub const fn is_confirmed(&self) -> bool {
        matches!(self, Self::ConfirmedWithOutput { .. } | Self::ConfirmedStopped(_))
    }

    /// Return the sealed [`ConfirmedTermination`] witness when termination is
    /// confirmed, or `None` while still running or inconclusive.
    #[inline]
    #[must_use]
    pub const fn termination(&self) -> Option<ConfirmedTermination> {
        match self {
            Self::ConfirmedWithOutput { termination, .. } | Self::ConfirmedStopped(termination) => {
                Some(*termination)
            }
            Self::StillRunning | Self::Inconclusive => None,
        }
    }

    /// Consume this status and return its captured [`ProcessOutput`], if any.
    #[inline]
    #[must_use]
    pub fn into_output(self) -> Option<ProcessOutput> {
        match self {
            Self::ConfirmedWithOutput { output, .. } => Some(output),
            Self::ConfirmedStopped(_) | Self::StillRunning | Self::Inconclusive => None,
        }
    }
}

/// Injectable handle to a running child process supporting non-blocking
/// completion polling and real termination on cooperative cancellation.
pub trait SpawnedProcess: Send {
    /// Poll whether the child process has terminated without blocking.
    ///
    /// Returns `Ok(None)` while the process is still executing, or
    /// `Ok(Some(output))` once it has exited and its captured streams are ready.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if polling the exit status or draining streams fails.
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError>;

    /// Terminate the executing child process (idempotent once terminated).
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if terminating the child fails unexpectedly.
    fn kill(&mut self) -> Result<(), ProcessError>;

    /// Non-destructively probe whether this handle's underlying execution has
    /// confirmed termination, without issuing additional kill signals.
    ///
    /// Defaults to delegating to [`Self::try_wait`], mapping `Ok(Some(output))`
    /// to [`ProcessStopStatus::ConfirmedWithOutput`], `Ok(None)` to
    /// [`ProcessStopStatus::StillRunning`], and `Err(_)` to
    /// [`ProcessStopStatus::Inconclusive`]. Handles whose [`Self::try_wait`]
    /// enforces deadlines via kill signals or reports errors after confirmed
    /// reaping override this method so parked polling never issues extra kills
    /// and recognizes already-reaped termination cleanly.
    #[must_use]
    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        match self.try_wait() {
            Ok(Some(output)) => ProcessStopStatus::confirmed_with_output(output),
            Ok(None) => ProcessStopStatus::StillRunning,
            Err(_) => ProcessStopStatus::Inconclusive,
        }
    }

    /// Transfer ownership of an auxiliary execution resource (such as a
    /// temporary schema file guard) to the background execution lifetime when
    /// cancellation does not wait synchronously for execution to stop.
    ///
    /// Handles that terminate execution synchronously on [`SpawnedProcess::kill`]
    /// return `Some(resource)` so the caller retains it until exit or reap.
    /// Background-thread handles such as [`ThreadedProcessHandle`] move
    /// `resource` into the worker thread and return `None` so it stays alive
    /// until the worker thread finishes.
    fn retain_resource(
        &mut self,
        resource: Box<dyn core::any::Any + Send>,
    ) -> Option<Box<dyn core::any::Any + Send>> {
        Some(resource)
    }
}

/// Owned dynamic [`SpawnedProcess`] wrapper with a concrete nominal type for
/// RTI source indexing and heterogeneous unconfirmed-stop retention.
pub struct BoxedSpawnedProcess(Box<dyn SpawnedProcess>);

impl BoxedSpawnedProcess {
    /// Wrap a boxed [`SpawnedProcess`] trait object in a concrete handle type.
    #[inline]
    #[must_use]
    pub fn new(inner: Box<dyn SpawnedProcess>) -> Self {
        Self(inner)
    }
}

impl fmt::Debug for BoxedSpawnedProcess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("BoxedSpawnedProcess").finish_non_exhaustive()
    }
}

impl SpawnedProcess for BoxedSpawnedProcess {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        self.0.try_wait()
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        self.0.kill()
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        self.0.poll_stop_status()
    }

    fn retain_resource(
        &mut self,
        resource: Box<dyn core::any::Any + Send>,
    ) -> Option<Box<dyn core::any::Any + Send>> {
        self.0.retain_resource(resource)
    }
}

/// Injectable non-blocking seam for spawning concurrent local CLI processes.
pub trait ProcessSpawner {
    /// Concrete [`SpawnedProcess`] handle returned for each spawned command.
    type Handle: SpawnedProcess;

    /// Return the spawner's upper timeout ceiling, if it clamps per-invocation
    /// timeouts.
    ///
    /// [`StdProcessRunner`] and [`ThreadedProcessSpawner`] override this so
    /// callers computing durable deadlines match the spawner's actual ceiling.
    #[must_use]
    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        None
    }

    /// Spawn `spec` without blocking on process completion.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning the executable or setting up pipes fails.
    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError>;

    /// Spawn `spec` without blocking while enforcing a per-invocation wall-clock `timeout`.
    ///
    /// Defaults to delegating to [`ProcessSpawner::spawn`] for scripted spawners.
    /// [`StdProcessRunner`] and [`ThreadedProcessSpawner`] override this so the
    /// spawned handle enforces `timeout`.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning the executable or setting up pipes fails.
    fn spawn_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<Self::Handle, ProcessError> {
        let _ = timeout;
        self.spawn(spec)
    }

    /// Spawn `spec` without blocking while enforcing `timeout` tightened to
    /// `budget_ms` milliseconds when `budget_ms` is shorter than
    /// `timeout.as_millis()`.
    ///
    /// Defaults to delegating to [`ProcessSpawner::spawn_with_timeout`].
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError`] if spawning the executable, setting up pipes,
    /// or budget validation fails.
    fn spawn_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<Self::Handle, ProcessError> {
        let _ = budget_ms;
        self.spawn_with_timeout(spec, timeout)
    }

    /// Spawn `spec` without blocking using optional `timeout` and exact
    /// millisecond `budget_ms`, returning any still-live child handle
    /// atomically alongside [`ProcessError`] if initialization cleanup fails.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessFailure`] carrying the [`ProcessError`] and any
    /// retained [`BoxedSpawnedProcess`] handle when initialization cleanup
    /// leaves an unconfirmed child running.
    fn spawn_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        if budget_ms == Some(0) {
            let limit = timeout.or_else(|| self.max_timeout()).unwrap_or(CliTimeoutSecs::DEFAULT);
            return Err(ProcessFailure::from_error(ProcessError::TimedOut { timeout: limit }));
        }
        let result = match (timeout, budget_ms) {
            (Some(limit), Some(ms)) => self.spawn_with_budget(spec, limit, ms),
            (None, Some(ms)) => {
                let limit = timeout_secs_for_budget_ms(ms, self.max_timeout());
                self.spawn_with_budget(spec, limit, ms)
            }
            (Some(limit), None) => self.spawn_with_timeout(spec, limit),
            (None, None) => self.spawn(spec),
        };
        result.map_err(ProcessFailure::from_error)
    }

    /// Spawn `spec` without blocking under an explicit scoped [`ChildEnvPolicy`],
    /// optional `timeout`, and exact millisecond `budget_ms`.
    ///
    /// Defaults to ignoring `env_policy` and delegating to
    /// [`ProcessSpawner::spawn_with_stop_handle`] for custom scripted spawners.
    /// [`StdProcessRunner`] and [`ThreadedProcessSpawner`] override this so the
    /// spawned child inherits only variables permitted by `env_policy`.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessFailure`] carrying the [`ProcessError`] and any
    /// retained [`BoxedSpawnedProcess`] handle when initialization cleanup
    /// leaves an unconfirmed child running.
    fn spawn_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        let _ = env_policy;
        self.spawn_with_stop_handle(spec, timeout, budget_ms)
    }
}

fn is_allowed_child_env_key(key: &std::ffi::OsStr, policy: &ChildEnvPolicy) -> bool {
    let Some(name) = key.to_str() else {
        return false;
    };
    policy.allows_raw_name(name)
}

fn build_std_command(spec: &CommandSpec, policy: &ChildEnvPolicy) -> Command {
    build_std_command_with_env(spec, policy, std::env::vars_os())
}

fn build_std_command_with_env<I>(
    spec: &CommandSpec,
    policy: &ChildEnvPolicy,
    parent_env: I,
) -> Command
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    let mut command = Command::new(spec.program.as_str());
    let _ = command
        .env_clear()
        .args(spec.args.as_slice())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in parent_env {
        if is_allowed_child_env_key(&key, policy) {
            let _ = command.env(key, value);
        }
    }
    if let Some(dir) = &spec.working_dir {
        let _ = command.current_dir(dir.as_str());
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        let _ = command.process_group(0);
    }
    command
}

/// Closed outcome of sending a termination signal to a child's process group.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GroupKillOutcome {
    /// Termination signal was delivered to the managed process group.
    #[verin(wire = "signaled")]
    Signaled,
    /// The original process group no longer existed (`ESRCH`); the direct child
    /// leader must still be signaled in case it moved to another process group.
    #[verin(wire = "no_such_process_group")]
    NoSuchProcessGroup,
    /// Signaling the process group returned permission denied (`EPERM`); callers
    /// must verify whether every remaining member is a zombie before treating
    /// the signal as satisfied.
    #[verin(wire = "permission_denied")]
    PermissionDenied,
}

/// Closed outcome of probing whether live members remain in a managed process group.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GroupProbeStatus {
    /// Zero live non-zombie members remain in the managed process group.
    #[verin(wire = "no_live_members")]
    NoLiveMembers,
    /// At least one live member still exists in the managed process group.
    #[verin(wire = "live_members_remain")]
    LiveMembersRemain,
    /// Host process visibility is restricted (for example `/proc` with
    /// `hidepid`), so callers must reap the leader after signaling and confirm
    /// group absence separately.
    #[verin(wire = "restricted_visibility")]
    RestrictedVisibility,
}

/// Non-destructive leader process poll state reported by [`ManagedChildPort::poll_leader_state`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LeaderPollStatus {
    /// Direct child leader is still executing.
    Running,
    /// Direct child leader has exited as a zombie and has not yet been reaped.
    ExitedUnreaped,
    /// Direct child leader was already reaped with its captured [`ProcessExit`].
    Reaped(ProcessExit),
}

verin::verus! {
    impl GroupKillOutcome {
        /// Spec predicate for [`Self::requires_direct_child_kill`].
        pub open spec fn spec_requires_direct_child_kill(self) -> bool {
            self == GroupKillOutcome::Signaled || self == GroupKillOutcome::NoSuchProcessGroup
        }

        /// Spec predicate for [`Self::requires_zombie_probe`].
        pub open spec fn spec_requires_zombie_probe(self) -> bool {
            self == GroupKillOutcome::PermissionDenied
        }

        /// Return `true` when the direct child leader must also be signaled after
        /// this process-group kill outcome.
        #[inline]
        #[must_use]
        pub const fn requires_direct_child_kill(self) -> (out: bool)
            ensures
                out == self.spec_requires_direct_child_kill(),
        {
            matches!(self, Self::Signaled | Self::NoSuchProcessGroup)
        }

        /// Return `true` when a zombie-only group inspection is required before
        /// accepting this outcome.
        #[inline]
        #[must_use]
        pub const fn requires_zombie_probe(self) -> (out: bool)
            ensures
                out == self.spec_requires_zombie_probe(),
        {
            matches!(self, Self::PermissionDenied)
        }
    }

    /// Formal proof that [`GroupKillOutcome::requires_direct_child_kill`] and
    /// [`GroupKillOutcome::requires_zombie_probe`] cleanly partition all
    /// process-group kill outcomes.
    pub proof fn lemma_group_kill_outcome_partition(outcome: GroupKillOutcome)
        ensures
            outcome.spec_requires_direct_child_kill() != outcome.spec_requires_zombie_probe(),
    {
    }

    impl GroupProbeStatus {
        /// Spec predicate for [`Self::confirms_no_live_members`].
        pub open spec fn spec_confirms_no_live_members(self) -> bool {
            self == GroupProbeStatus::NoLiveMembers
        }

        /// Spec predicate for [`Self::requires_post_reap_absence_probe`].
        pub open spec fn spec_requires_post_reap_absence_probe(self) -> bool {
            self == GroupProbeStatus::RestrictedVisibility
        }

        /// Return `true` if and only if the probe proved zero live members remain.
        #[inline]
        #[must_use]
        pub const fn confirms_no_live_members(self) -> (out: bool)
            ensures
                out == self.spec_confirms_no_live_members(),
        {
            matches!(self, Self::NoLiveMembers)
        }

        /// Return `true` when restricted process visibility requires reaping the
        /// leader and running a post-reap group-absence probe.
        #[inline]
        #[must_use]
        pub const fn requires_post_reap_absence_probe(self) -> (out: bool)
            ensures
                out == self.spec_requires_post_reap_absence_probe(),
        {
            matches!(self, Self::RestrictedVisibility)
        }
    }

    /// Formal proof that direct confirmation and restricted-visibility fallback
    /// are mutually exclusive states of [`GroupProbeStatus`].
    pub proof fn lemma_group_probe_status_disjoint(status: GroupProbeStatus)
        ensures
            !(status.spec_confirms_no_live_members()
                && status.spec_requires_post_reap_absence_probe()),
    {
    }
}

#[cfg(unix)]
fn kill_process_group(pgid: u32) -> io::Result<GroupKillOutcome> {
    let target = format!("-{pgid}");
    let output = Command::new("/bin/kill")
        .env_clear()
        .args(["-s", "KILL", "--", &target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()?;
    if output.status.success() {
        return Ok(GroupKillOutcome::Signaled);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("No such process") {
        return Ok(GroupKillOutcome::NoSuchProcessGroup);
    }
    if stderr.contains("Operation not permitted") {
        return Ok(GroupKillOutcome::PermissionDenied);
    }
    Err(io::Error::other("process group kill exited unsuccessfully"))
}

#[cfg(any(target_os = "macos", test))]
fn parse_ps_group_has_only_zombies(stdout: &str, leader_pid: u32) -> Option<bool> {
    let mut saw_leader_zombie = false;
    let mut saw_any_row = false;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let member_pid = parts.next()?.parse::<u32>().ok()?;
        let group_id = parts.next()?.parse::<u32>().ok()?;
        let stat = parts.next()?;
        if parts.next().is_some() || group_id != leader_pid {
            return None;
        }
        saw_any_row = true;
        if !stat.starts_with('Z') {
            return Some(false);
        }
        if member_pid == leader_pid {
            saw_leader_zombie = true;
        }
    }
    Some(saw_any_row && saw_leader_zombie)
}

#[cfg(any(target_os = "macos", test))]
fn parse_ps_group_stop_state(stdout: &str, pgid: u32) -> Option<GroupProbeStatus> {
    let mut saw_any_row = false;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let _member_pid = parts.next()?.parse::<u32>().ok()?;
        let group_id = parts.next()?.parse::<u32>().ok()?;
        let stat = parts.next()?;
        if parts.next().is_some() || group_id != pgid {
            return None;
        }
        saw_any_row = true;
        if !stat.starts_with('Z') {
            return Some(GroupProbeStatus::LiveMembersRemain);
        }
    }
    saw_any_row.then_some(GroupProbeStatus::NoLiveMembers)
}

#[cfg(unix)]
fn process_group_is_absent_via_kill_zero(pgid: u32) -> io::Result<bool> {
    let target = format!("-{pgid}");
    let output = Command::new("/bin/kill")
        .env_clear()
        .args(["-0", "--", &target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()?;
    if output.status.success() {
        return Ok(false);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("No such process") {
        return Ok(true);
    }
    Err(io::Error::other("inconclusive process group existence check"))
}

#[cfg(target_os = "macos")]
fn process_group_has_only_zombies(leader_pid: u32) -> io::Result<bool> {
    let pgid_arg = leader_pid.to_string();
    let output = Command::new("/bin/ps")
        .env_clear()
        .args(["-o", "pid=,pgid=,stat=", "-g", &pgid_arg])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Ok(false);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_ps_group_has_only_zombies(&stdout, leader_pid).unwrap_or(false))
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_pgid(stat: &[u8]) -> Option<u32> {
    let close_paren = stat.iter().rposition(|&byte| byte == b')')?;
    let (_, after_comm_bytes) = stat.split_at(close_paren + 1);
    let after_comm = core::str::from_utf8(after_comm_bytes).ok()?;
    let mut fields = after_comm.split_whitespace();
    let _state = fields.next()?;
    let _ppid = fields.next()?;
    fields.next()?.parse::<u32>().ok()
}

#[cfg(any(target_os = "linux", test))]
fn proc_mountinfo_has_unrestricted_visibility(mountinfo: &str) -> bool {
    let mut mounts: std::collections::BTreeMap<u64, (u64, bool)> =
        std::collections::BTreeMap::new();
    for line in mountinfo.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let mut left_fields = left.split_whitespace();
        let Some(mount_id_raw) = left_fields.next() else {
            continue;
        };
        let Some(parent_id_raw) = left_fields.next() else {
            continue;
        };
        let _major_minor = left_fields.next();
        let _root = left_fields.next();
        let Some(mount_point) = left_fields.next() else {
            continue;
        };
        if mount_point != "/proc" {
            continue;
        }
        let Ok(mount_id) = mount_id_raw.parse::<u64>() else {
            return false;
        };
        let Ok(parent_id) = parent_id_raw.parse::<u64>() else {
            return false;
        };
        let Some(mount_opts) = left_fields.next() else {
            return false;
        };
        let mut right_fields = right.split_whitespace();
        let Some(fstype) = right_fields.next() else {
            return false;
        };
        let _source = right_fields.next();
        let unrestricted = if fstype == "proc" {
            right_fields.next().is_some_and(|super_opts| {
                mount_opts
                    .split(',')
                    .chain(super_opts.split(','))
                    .filter_map(|opt| opt.strip_prefix("hidepid="))
                    .all(|value| matches!(value, "0" | "off"))
            })
        } else {
            false
        };
        if mounts.insert(mount_id, (parent_id, unrestricted)).is_some() {
            return false;
        }
    }
    if mounts.is_empty() {
        return false;
    }

    let parent_ids: std::collections::BTreeSet<u64> =
        mounts.values().map(|&(parent_id, _)| parent_id).collect();
    let mut active: Option<(u64, bool)> = None;
    for (&mount_id, &(parent_id, unrestricted)) in &mounts {
        if !parent_ids.contains(&mount_id) {
            if active.is_some() {
                return false;
            }
            active = Some((parent_id, unrestricted));
        }
    }
    let Some((mut cursor, active_unrestricted)) = active else {
        return false;
    };

    let mut visited = 1usize;
    while let Some(&(next_parent, _)) = mounts.get(&cursor) {
        visited += 1;
        if visited > mounts.len() {
            return false;
        }
        cursor = next_parent;
    }
    visited == mounts.len() && active_unrestricted
}

#[cfg(unix)]
fn probe_process_group_stopped(pgid: u32) -> io::Result<GroupProbeStatus> {
    #[cfg(target_os = "macos")]
    {
        let pgid_arg = pgid.to_string();
        let output = Command::new("/bin/ps")
            .env_clear()
            .args(["-o", "pid=,pgid=,stat=", "-g", &pgid_arg])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()?;
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            return parse_ps_group_stop_state(&stdout, pgid)
                .ok_or_else(|| io::Error::other("inconclusive process group inspection"));
        }
        if process_group_is_absent_via_kill_zero(pgid)? {
            return Ok(GroupProbeStatus::NoLiveMembers);
        }
        Err(io::Error::other("inconclusive process group inspection"))
    }
    #[cfg(target_os = "linux")]
    {
        if process_group_is_absent_via_kill_zero(pgid)? {
            return Ok(GroupProbeStatus::NoLiveMembers);
        }
        let mountinfo = std::fs::read_to_string("/proc/self/mountinfo")?;
        if !proc_mountinfo_has_unrestricted_visibility(&mountinfo) {
            return Ok(GroupProbeStatus::RestrictedVisibility);
        }
        for entry in std::fs::read_dir("/proc")? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(pid_str) = name.to_str() else {
                continue;
            };
            let Ok(member_pid) = pid_str.parse::<u32>() else {
                continue;
            };
            let stat = match std::fs::read(format!("/proc/{member_pid}/stat")) {
                Ok(content) => content,
                Err(err)
                    if err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(3) =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            };
            let Some(group_id) = parse_proc_stat_pgid(&stat) else {
                return Err(io::Error::other("malformed /proc stat during group inspection"));
            };
            if group_id != pgid {
                continue;
            }
            let status_bytes = match std::fs::read(format!("/proc/{member_pid}/status")) {
                Ok(content) => content,
                Err(err)
                    if err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(3) =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            };
            let status = String::from_utf8_lossy(&status_bytes);
            match parse_proc_status_is_waitable_zombie(&status) {
                Some(true) => {}
                Some(false) => return Ok(GroupProbeStatus::LiveMembersRemain),
                None => {
                    return Err(io::Error::other("malformed /proc status during group inspection"));
                }
            }
        }
        Ok(GroupProbeStatus::NoLiveMembers)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        if process_group_is_absent_via_kill_zero(pgid)? {
            Ok(GroupProbeStatus::NoLiveMembers)
        } else {
            Err(io::Error::other("inconclusive process group inspection"))
        }
    }
}

#[cfg(any(all(unix, not(target_os = "linux")), test))]
fn parse_ps_leader_is_zombie(stdout: &str) -> Option<bool> {
    let mut lines = stdout.lines().map(str::trim).filter(|line| !line.is_empty());
    let stat = lines.next()?;
    if lines.next().is_some() {
        return None;
    }
    Some(stat.starts_with('Z'))
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_status_is_waitable_zombie(status: &str) -> Option<bool> {
    let mut state_char: Option<char> = None;
    let mut thread_count: Option<u32> = None;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("State:") {
            state_char = rest.trim().chars().next();
        } else if let Some(rest) = line.strip_prefix("Threads:") {
            thread_count = rest.trim().parse::<u32>().ok().filter(|&count| count > 0);
        }
    }
    let state = state_char?;
    let threads = thread_count?;
    Some((state == 'Z' || state == 'X') && threads == 1)
}

#[cfg(any(target_os = "linux", test))]
fn parse_ps_linux_is_waitable_zombie(stdout: &str) -> Option<bool> {
    let mut lines = stdout.lines().map(str::trim).filter(|line| !line.is_empty());
    let row = lines.next()?;
    if lines.next().is_some() {
        return None;
    }
    let mut parts = row.split_whitespace();
    let stat = parts.next()?;
    let nlwp = parts.next()?.parse::<u32>().ok().filter(|&count| count > 0)?;
    if parts.next().is_some() {
        return None;
    }
    Some(stat.starts_with('Z') && nlwp == 1)
}

#[cfg(unix)]
fn probe_leader_is_zombie(pid: u32) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status_bytes) = std::fs::read(format!("/proc/{pid}/status")) {
            let status = String::from_utf8_lossy(&status_bytes);
            return parse_proc_status_is_waitable_zombie(&status)
                .ok_or_else(|| io::Error::other("failed to parse /proc child process status"));
        }
        let pid_arg = pid.to_string();
        let output = Command::new("/bin/ps")
            .env_clear()
            .args(["-o", "stat=,nlwp=", "-p", &pid_arg])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other("failed to inspect child process state"));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_ps_linux_is_waitable_zombie(&stdout)
            .ok_or_else(|| io::Error::other("malformed ps output while probing child state"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let pid_arg = pid.to_string();
        let output = Command::new("/bin/ps")
            .env_clear()
            .args(["-o", "stat=", "-p", &pid_arg])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other("failed to inspect child process state"));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(parse_ps_leader_is_zombie(&stdout).unwrap_or(false))
    }
}

fn status_to_process_exit(status: ExitStatus) -> ProcessExit {
    status
        .code()
        .and_then(|raw| u8::try_from(raw).ok())
        .map_or(ProcessExit::Signaled, |byte| ProcessExit::Exited(ExitCode::new(byte)))
}

/// Bounded grace period waited after the direct child exits when a background
/// descendant still holds `stdout` or `stderr` pipes open (`750 ms`).
const POST_EXIT_STREAM_DRAIN_GRACE_MS: u64 = 750;

/// Minimum interval between non-reaping leader zombie probes while output
/// streams remain open (`25 ms`).
const LEADER_STATE_PROBE_INTERVAL_MS: u64 = 25;

enum StreamChunk {
    Data(Vec<u8>),
    Eof,
    Err(io::Error),
}

fn read_bounded_stream_chunks<R: io::Read>(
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
                        format!("process output stream exceeded {max_bytes} byte limit"),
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

enum StreamSlot<T> {
    Pending(mpsc::Receiver<io::Result<T>>),
    Ready(io::Result<T>),
}

struct OutputStreamSlot {
    rx: Option<mpsc::Receiver<StreamChunk>>,
    bytes: Vec<u8>,
    error: Option<String>,
}

impl OutputStreamSlot {
    const fn pending(rx: mpsc::Receiver<StreamChunk>) -> Self {
        Self { rx: Some(rx), bytes: Vec::new(), error: None }
    }

    const fn ready_ok(bytes: Vec<u8>) -> Self {
        Self { rx: None, bytes, error: None }
    }

    const fn ready_err(detail: String) -> Self {
        Self { rx: None, bytes: Vec::new(), error: Some(detail) }
    }

    fn poll(&mut self, stream_name: &str) -> Result<bool, ProcessError> {
        if let Some(detail) = &self.error {
            return Err(ProcessError::IoFailed(detail.clone()));
        }
        let Some(rx) = self.rx.as_ref() else {
            return Ok(true);
        };
        loop {
            match rx.try_recv() {
                Ok(StreamChunk::Data(chunk)) => self.bytes.extend_from_slice(&chunk),
                Ok(StreamChunk::Eof) => {
                    self.rx = None;
                    return Ok(true);
                }
                Ok(StreamChunk::Err(err)) => {
                    let detail = err.to_string();
                    self.rx = None;
                    self.error = Some(detail.clone());
                    return Err(ProcessError::IoFailed(detail));
                }
                Err(TryRecvError::Empty) => return Ok(false),
                Err(TryRecvError::Disconnected) => {
                    self.rx = None;
                    let detail = format!("{stream_name} stream thread disconnected");
                    self.error = Some(detail.clone());
                    return Err(ProcessError::IoFailed(detail));
                }
            }
        }
    }

    fn take_bytes(&mut self) -> Vec<u8> {
        self.rx = None;
        core::mem::take(&mut self.bytes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StdinPoll {
    Pending,
    Resolved(StdinDeliveryState),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StreamPollStatus {
    stdin: StdinPoll,
    outputs_ready: bool,
}

impl StreamPollStatus {
    const fn all_ready(self) -> bool {
        matches!(self.stdin, StdinPoll::Resolved(_)) && self.outputs_ready
    }
}

struct StreamSlots {
    stdin: Option<StreamSlot<()>>,
    stdout: Option<OutputStreamSlot>,
    stderr: Option<OutputStreamSlot>,
}

impl StreamSlots {
    const fn empty() -> Self {
        Self { stdin: None, stdout: None, stderr: None }
    }

    fn clear(&mut self) {
        self.stdin = None;
        self.stdout = None;
        self.stderr = None;
    }

    fn poll_all(&mut self) -> Result<StreamPollStatus, ProcessError> {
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

    fn take_ready_outputs(&mut self) -> (Vec<u8>, Vec<u8>) {
        self.stdin = None;
        let stdout = self.stdout.take().map_or_else(Vec::new, |mut slot| slot.take_bytes());
        let stderr = self.stderr.take().map_or_else(Vec::new, |mut slot| slot.take_bytes());
        (stdout, stderr)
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

    fn into_slot(self) -> StreamSlot<()> {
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
            .field("pending", &self.0.rx.is_some())
            .field("buffered_bytes", &self.0.bytes.len())
            .field("has_error", &self.0.error.is_some())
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

    /// Construct an already-completed [`ChildOutputStream`] containing `bytes`.
    #[inline]
    #[must_use]
    pub const fn ready(bytes: Vec<u8>) -> Self {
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

    fn into_slot(self) -> OutputStreamSlot {
        self.0
    }
}

/// Injectable handle to one spawned child process under [`StdProcessRunner`].
///
/// Abstracts leader polling, reaping, process-group signaling, and group
/// membership probes so deterministic simulators can inject exact OS
/// process-control faults across clock and scheduler interleavings.
pub trait ManagedChildPort: Send {
    /// Non-destructively poll whether the direct child leader is still running,
    /// has exited as an unreaped zombie, or was already reaped.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if inspecting the leader process state fails.
    fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus>;

    /// Attempt a non-blocking reap of the direct child leader.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if reaping the child process fails.
    fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>>;

    /// Send a termination signal to the child's managed process group.
    ///
    /// Returning [`GroupKillOutcome::PermissionDenied`] triggers a
    /// [`Self::probe_group_has_only_zombies`] inspection so macOS/XNU
    /// zombie-only `EPERM` responses can be distinguished from living
    /// unkillable members.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if issuing the process-group kill fails.
    fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome>;

    /// Send a direct termination signal to the child leader itself.
    ///
    /// Invoked after [`GroupKillOutcome::Signaled`] and
    /// [`GroupKillOutcome::NoSuchProcessGroup`] so a child that left its
    /// original process group is still terminated.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if signaling the direct child fails.
    fn kill_direct_child(&mut self) -> io::Result<()>;

    /// Probe whether every remaining member of the child's process group is a
    /// zombie (including the unreaped leader) after
    /// [`GroupKillOutcome::PermissionDenied`].
    ///
    /// Defaults to `Ok(false)` (fail-closed).
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if inspecting the process group fails.
    fn probe_group_has_only_zombies(&mut self) -> io::Result<bool> {
        Ok(false)
    }

    /// Probe whether live members remain in the child's managed process group.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if probing the process group fails or is
    /// inconclusive.
    fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
        Ok(GroupProbeStatus::NoLiveMembers)
    }

    /// Probe whether the process group is completely absent after reaping the
    /// direct child leader under [`GroupProbeStatus::RestrictedVisibility`].
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if the absence probe fails or is inconclusive.
    fn probe_reaped_group_absent(&mut self) -> io::Result<bool> {
        Ok(true)
    }

    /// Return `true` if dropping an active handle whose synchronous kill fails
    /// should hand the child to a background orphan-reaper thread.
    ///
    /// Real OS child handles return `true`; deterministic in-memory simulator
    /// handles override this to `false` so dropping unreapable simulated
    /// handles never spawns real-clock background threads.
    #[must_use]
    fn adopt_orphan_on_drop(&self) -> bool {
        true
    }

    /// Return the [`ContainmentTier`] enforced for this spawned child process.
    ///
    /// Defaults fail-closed to [`ContainmentTier::ProcessGroupOnly`].
    #[must_use]
    fn containment_tier(&self) -> ContainmentTier {
        ContainmentTier::ProcessGroupOnly
    }

    /// Return the observed [`SessionEscapeStatus`] for this child process.
    ///
    /// Defaults fail-closed to [`SessionEscapeStatus::Contained`] when
    /// [`Self::containment_tier`] is [`ContainmentTier::FullContainment`], and
    /// [`SessionEscapeStatus::UnverifiedProcessGroupOnly`] otherwise.
    #[must_use]
    fn session_escape_status(&self) -> SessionEscapeStatus {
        match self.containment_tier() {
            ContainmentTier::FullContainment => SessionEscapeStatus::Contained,
            ContainmentTier::ProcessGroupOnly => SessionEscapeStatus::UnverifiedProcessGroupOnly,
        }
    }

    /// Finalize containment teardown (such as removing an empty Linux delegated
    /// cgroup v2 leaf directory) after termination and leader reaping complete.
    ///
    /// Defaults to `Ok(())` for process-group-only child handles.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if containment teardown fails.
    fn finalize_containment(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Injectable process-control seam under [`StdProcessRunner`].
///
/// Abstracts child spawning and stream pump initialization while reusing
/// [`StdProcessRunner`]'s exact deadline, drain, group-kill, reap, and
/// init-cleanup state machines.
pub trait ProcessControlPort {
    /// Concrete [`ManagedChildPort`] handle returned by [`Self::spawn_child`].
    type Child: ManagedChildPort + Send + 'static;

    /// Return the [`ContainmentTier`] enforced for children spawned by this port.
    ///
    /// Defaults fail-closed to [`ContainmentTier::ProcessGroupOnly`].
    #[must_use]
    fn containment_tier(&self) -> ContainmentTier {
        ContainmentTier::ProcessGroupOnly
    }

    /// Spawn a child process for `spec` under scoped `env_policy`.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if spawning the executable fails.
    fn spawn_child(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
    ) -> io::Result<Self::Child>;

    /// Initialize standard-input delivery for `child` using `stdin`.
    ///
    /// When `stdin` is empty, implementations should close the child's standard
    /// input pipe immediately and return `Ok(None)`.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if initializing standard-input delivery fails;
    /// callers clean up `child` via the bounded init-abort path.
    fn start_stdin(
        &mut self,
        child: &mut Self::Child,
        stdin: &CommandStdin,
    ) -> io::Result<Option<ChildStdinStream>>;

    /// Initialize standard-output capture for `child`.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if initializing standard-output capture fails;
    /// callers clean up `child` via the bounded init-abort path.
    fn start_stdout(&mut self, child: &mut Self::Child) -> io::Result<Option<ChildOutputStream>>;

    /// Initialize standard-error capture for `child`.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if initializing standard-error capture fails;
    /// callers clean up `child` via the bounded init-abort path.
    fn start_stderr(&mut self, child: &mut Self::Child) -> io::Result<Option<ChildOutputStream>>;
}

/// Production [`ManagedChildPort`] backed by [`std::process::Child`] and an
/// optional Linux delegated cgroup v2 leaf ([`crate::cgroup::CgroupV2Leaf`]).
pub struct OsManagedChild {
    child: Child,
    #[cfg(target_os = "linux")]
    cgroup: Option<CgroupV2Leaf<OsCgroupV2Fs>>,
}

impl fmt::Debug for OsManagedChild {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OsManagedChild")
            .field("id", &self.child.id())
            .field("containment_tier", &self.containment_tier())
            .finish_non_exhaustive()
    }
}

impl ManagedChildPort for OsManagedChild {
    fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
        #[cfg(unix)]
        {
            if probe_leader_is_zombie(self.child.id())? {
                Ok(LeaderPollStatus::ExitedUnreaped)
            } else {
                Ok(LeaderPollStatus::Running)
            }
        }
        #[cfg(not(unix))]
        {
            match self.try_wait_exit()? {
                Some(exit) => Ok(LeaderPollStatus::Reaped(exit)),
                None => Ok(LeaderPollStatus::Running),
            }
        }
    }

    fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
        self.child.try_wait().map(|status| status.map(status_to_process_exit))
    }

    fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
        #[cfg(target_os = "linux")]
        if let Some(leaf) = self.cgroup.as_mut() {
            leaf.kill_cgroup().map_err(crate::cgroup::CgroupV2Error::into_io_error)?;
            return Ok(GroupKillOutcome::Signaled);
        }
        #[cfg(unix)]
        {
            kill_process_group(self.child.id())
        }
        #[cfg(not(unix))]
        {
            Ok(GroupKillOutcome::Signaled)
        }
    }

    fn kill_direct_child(&mut self) -> io::Result<()> {
        self.child.kill()
    }

    fn probe_group_has_only_zombies(&mut self) -> io::Result<bool> {
        #[cfg(target_os = "macos")]
        {
            process_group_has_only_zombies(self.child.id())
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(false)
        }
    }

    fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
        #[cfg(target_os = "linux")]
        if let Some(leaf) = self.cgroup.as_ref() {
            return match leaf.probe_empty().map_err(crate::cgroup::CgroupV2Error::into_io_error)? {
                CgroupProcsState::Empty => Ok(GroupProbeStatus::NoLiveMembers),
                CgroupProcsState::Populated => Ok(GroupProbeStatus::LiveMembersRemain),
            };
        }
        #[cfg(unix)]
        {
            probe_process_group_stopped(self.child.id())
        }
        #[cfg(not(unix))]
        {
            Ok(GroupProbeStatus::NoLiveMembers)
        }
    }

    fn probe_reaped_group_absent(&mut self) -> io::Result<bool> {
        #[cfg(unix)]
        {
            process_group_is_absent_via_kill_zero(self.child.id())
        }
        #[cfg(not(unix))]
        {
            Ok(true)
        }
    }

    fn containment_tier(&self) -> ContainmentTier {
        #[cfg(target_os = "linux")]
        {
            if self.cgroup.is_some() {
                return ContainmentTier::FullContainment;
            }
        }
        ContainmentTier::ProcessGroupOnly
    }

    fn finalize_containment(&mut self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(leaf) = self.cgroup.as_mut() {
            return leaf.cleanup_leaf().map_err(crate::cgroup::CgroupV2Error::into_io_error);
        }
        Ok(())
    }
}

/// Production [`ProcessControlPort`] backed by [`std::process::Command`],
/// bounded pipe reader/writer threads, and optional Linux delegated cgroup v2
/// containment.
///
/// ## Platform Containment Boundary
///
/// - **Linux with delegated cgroup v2 (`cgroup.kill` + writable `cgroup.procs`)**:
///   When constructed via [`Self::with_cgroup_v2_root`] on a Linux host whose
///   delegated cgroup v2 root exposes `cgroup.kill` (Linux 5.14+), each spawned
///   child is attached to a dedicated leaf cgroup directory. Termination writes
///   `1` to `<leaf>/cgroup.kill`, confirms `<leaf>/cgroup.procs` is empty,
///   removes the leaf directory, and reports
///   [`ContainmentTier::FullContainment`] with
///   [`SessionEscapeStatus::Contained`] — terminating descendants even after
///   `setsid()` without racy PID-tree walking. If delegated cgroup preparation
///   or PID attachment fails, spawning falls back honestly to
///   [`ContainmentTier::ProcessGroupOnly`] rather than fabricating full
///   containment.
/// - **Linux without delegated cgroup v2, and macOS**:
///   Spawns each child in its own POSIX process group (`process_group(0)`) and
///   terminates via `kill(-pgid, SIGKILL)` plus direct leader termination.
///   Because macOS provides neither cgroup v2 nor `PR_SET_CHILD_SUBREAPER` and
///   Symbiote strictly rejects racy `/proc` or `ps` parent-PID walking,
///   descendants invoking `setsid()` leave the managed process group and cannot
///   be reliably terminated. These platforms always report
///   [`ContainmentTier::ProcessGroupOnly`] and
///   [`SessionEscapeStatus::UnverifiedProcessGroupOnly`]. Untrusted
///   daemon-spawning workloads on macOS require OS sandboxing or native API
///   providers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OsProcessControl {
    cgroup_v2_root: Option<CgroupV2Root>,
}

impl OsProcessControl {
    /// Construct the production [`OsProcessControl`] port using POSIX
    /// process-group containment ([`ContainmentTier::ProcessGroupOnly`]).
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { cgroup_v2_root: None }
    }

    /// Construct an [`OsProcessControl`] port configured with a delegated Linux
    /// cgroup v2 root directory ([`CgroupV2Root`]).
    ///
    /// On Linux hosts where `cgroup_v2_root` exposes `cgroup.procs` and
    /// `cgroup.kill` and accepts leaf creation plus PID attachment, spawned
    /// children run under [`ContainmentTier::FullContainment`]. On macOS or on
    /// Linux hosts lacking writable delegated cgroup v2 `cgroup.kill`, this
    /// port honestly reports [`ContainmentTier::ProcessGroupOnly`].
    #[inline]
    #[must_use]
    pub const fn with_cgroup_v2_root(cgroup_v2_root: CgroupV2Root) -> Self {
        Self { cgroup_v2_root: Some(cgroup_v2_root) }
    }

    /// Borrow the configured delegated Linux [`CgroupV2Root`], if any.
    #[inline]
    #[must_use]
    pub const fn cgroup_v2_root(&self) -> Option<&CgroupV2Root> {
        self.cgroup_v2_root.as_ref()
    }
}

impl ProcessControlPort for OsProcessControl {
    type Child = OsManagedChild;

    fn containment_tier(&self) -> ContainmentTier {
        #[cfg(target_os = "linux")]
        if let Some(root) = &self.cgroup_v2_root
            && is_os_cgroup_v2_root_ready(root)
        {
            return ContainmentTier::FullContainment;
        }
        ContainmentTier::ProcessGroupOnly
    }

    fn spawn_child(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
    ) -> io::Result<Self::Child> {
        #[cfg(target_os = "linux")]
        let prepared_leaf = self.cgroup_v2_root.as_ref().and_then(prepare_os_cgroup_leaf);

        let mut command = build_std_command(spec, env_policy);
        let child = command.spawn()?;

        #[cfg(target_os = "linux")]
        let cgroup = prepared_leaf.and_then(|mut leaf| {
            let pid = core::num::NonZeroU32::new(child.id())?;
            leaf.attach_pid(pid).ok()?;
            Some(leaf)
        });

        Ok(OsManagedChild {
            child,
            #[cfg(target_os = "linux")]
            cgroup,
        })
    }

    fn start_stdin(
        &mut self,
        child: &mut Self::Child,
        stdin: &CommandStdin,
    ) -> io::Result<Option<ChildStdinStream>> {
        let Some(pipe) = child.child.stdin.take() else {
            return Ok(None);
        };
        if stdin.is_empty() {
            drop(pipe);
            return Ok(None);
        }
        ChildStdinStream::from_writer(pipe, stdin.as_bytes().to_vec()).map(Some)
    }

    fn start_stdout(&mut self, child: &mut Self::Child) -> io::Result<Option<ChildOutputStream>> {
        match child.child.stdout.take() {
            Some(pipe) => ChildOutputStream::from_reader(pipe).map(Some),
            None => Ok(None),
        }
    }

    fn start_stderr(&mut self, child: &mut Self::Child) -> io::Result<Option<ChildOutputStream>> {
        match child.child.stderr.take() {
            Some(pipe) => ChildOutputStream::from_reader(pipe).map(Some),
            None => Ok(None),
        }
    }
}

fn execute_group_kill<C: ManagedChildPort>(child: &mut C) -> io::Result<()> {
    match child.kill_process_group()? {
        GroupKillOutcome::Signaled | GroupKillOutcome::NoSuchProcessGroup => {
            // Also signal the direct child in case it moved to another process
            // group via setpgid while still alive.
            child.kill_direct_child()
        }
        GroupKillOutcome::PermissionDenied => {
            // On macOS/XNU, kill(-pgid, SIGKILL) returns EPERM both when only
            // zombie processes remain in the group AND when living group
            // members cannot be signaled. Never trust leader exit alone;
            // confirm every member in the process group is a zombie without
            // reaping the leader.
            if child.probe_group_has_only_zombies().unwrap_or(false) {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "process group kill not permitted",
                ))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChildReapState {
    Unreaped,
    GroupKillSentUnreaped,
    LeaderReapedAwaitingGroup(ProcessExit),
    FullyReaped(ProcessExit),
}

enum ActiveChild<C> {
    Running(C),
    RunningAfterGroupKill(C),
    Draining { child: C, exited_at: MonotonicInstant, reap_state: ChildReapState },
}

impl<C> ActiveChild<C> {
    const fn child(&self) -> &C {
        match self {
            Self::Running(child)
            | Self::RunningAfterGroupKill(child)
            | Self::Draining { child, .. } => child,
        }
    }

    const fn child_mut(&mut self) -> &mut C {
        match self {
            Self::Running(child)
            | Self::RunningAfterGroupKill(child)
            | Self::Draining { child, .. } => child,
        }
    }
}

fn mint_reaped_group_witness<C: ManagedChildPort>(child: &C) -> ConfirmedTermination {
    ConfirmedTermination::from_reaped_group(child.containment_tier(), child.session_escape_status())
}

fn mint_reaped_group_absent_witness<C: ManagedChildPort>(child: &C) -> ConfirmedTermination {
    ConfirmedTermination::from_reaped_group_absent(
        child.containment_tier(),
        child.session_escape_status(),
    )
}

fn finalize_and_confirm_group<C: ManagedChildPort>(child: &mut C) -> ProcessStopStatus {
    match child.finalize_containment() {
        Ok(()) => ProcessStopStatus::ConfirmedStopped(mint_reaped_group_witness(child)),
        Err(_) => ProcessStopStatus::Inconclusive,
    }
}

fn finalize_and_confirm_absent<C: ManagedChildPort>(child: &mut C) -> ProcessStopStatus {
    match child.finalize_containment() {
        Ok(()) => ProcessStopStatus::ConfirmedStopped(mint_reaped_group_absent_witness(child)),
        Err(_) => ProcessStopStatus::Inconclusive,
    }
}

enum ManagedLifecycle<C> {
    Active(ActiveChild<C>),
    Confirmed(ConfirmedTermination),
    OrphanAdopted,
}

impl<C> ManagedLifecycle<C> {
    const fn is_active(&self) -> bool {
        matches!(self, Self::Active(_))
    }

    const fn as_active(&self) -> Option<&ActiveChild<C>> {
        match self {
            Self::Active(active) => Some(active),
            Self::Confirmed(_) | Self::OrphanAdopted => None,
        }
    }

    const fn as_active_mut(&mut self) -> Option<&mut ActiveChild<C>> {
        match self {
            Self::Active(active) => Some(active),
            Self::Confirmed(_) | Self::OrphanAdopted => None,
        }
    }

    fn take_active(&mut self) -> Option<ActiveChild<C>> {
        if !self.is_active() {
            return None;
        }
        match core::mem::replace(self, Self::OrphanAdopted) {
            Self::Active(active) => Some(active),
            Self::Confirmed(_) | Self::OrphanAdopted => None,
        }
    }
}

struct ManagedProcess<C, Clk = SystemClock> {
    lifecycle: ManagedLifecycle<C>,
    streams: StreamSlots,
    clock: Clk,
    deadline: MonotonicInstant,
    timeout: CliTimeoutSecs,
    post_exit_grace_ms: u64,
    leader_probe_interval_ms: u64,
    last_leader_probe: Option<MonotonicInstant>,
}

impl<C, Clk> ManagedProcess<C, Clk> {
    const fn is_active(&self) -> bool {
        self.lifecycle.is_active()
    }
}

impl<C: ManagedChildPort, Clk: ClockPort> ManagedProcess<C, Clk> {
    fn persist_reap_state(&mut self, updated: ChildReapState) {
        match self.lifecycle.as_active_mut() {
            Some(ActiveChild::Draining { reap_state, .. }) => *reap_state = updated,
            Some(ActiveChild::Running(_)) => match updated {
                ChildReapState::Unreaped => {}
                ChildReapState::GroupKillSentUnreaped => {
                    if let Some(ActiveChild::Running(child)) = self.lifecycle.take_active() {
                        self.lifecycle =
                            ManagedLifecycle::Active(ActiveChild::RunningAfterGroupKill(child));
                    }
                }
                ChildReapState::LeaderReapedAwaitingGroup(_) | ChildReapState::FullyReaped(_) => {
                    let exited_at = self.clock.now();
                    if let Some(ActiveChild::Running(child)) = self.lifecycle.take_active() {
                        self.lifecycle = ManagedLifecycle::Active(ActiveChild::Draining {
                            child,
                            exited_at,
                            reap_state: updated,
                        });
                    }
                }
            },
            Some(ActiveChild::RunningAfterGroupKill(_)) => {
                if matches!(
                    updated,
                    ChildReapState::LeaderReapedAwaitingGroup(_) | ChildReapState::FullyReaped(_)
                ) {
                    let exited_at = self.clock.now();
                    if let Some(ActiveChild::RunningAfterGroupKill(child)) =
                        self.lifecycle.take_active()
                    {
                        self.lifecycle = ManagedLifecycle::Active(ActiveChild::Draining {
                            child,
                            exited_at,
                            reap_state: updated,
                        });
                    }
                }
            }
            None => {}
        }
    }

    fn try_abort_active(&mut self) -> Result<(), ProcessError> {
        let Some(active) = self.lifecycle.as_active_mut() else {
            self.streams.clear();
            return Ok(());
        };
        let mut reap_state = match active {
            ActiveChild::Running(_) => ChildReapState::Unreaped,
            ActiveChild::RunningAfterGroupKill(_) => ChildReapState::GroupKillSentUnreaped,
            ActiveChild::Draining { reap_state, .. } => *reap_state,
        };
        let child = active.child_mut();
        if matches!(reap_state, ChildReapState::FullyReaped(_)) {
            child.finalize_containment().map_err(|err| ProcessError::IoFailed(err.to_string()))?;
            let witness = mint_reaped_group_witness(child);
            self.lifecycle = ManagedLifecycle::Confirmed(witness);
            self.streams.clear();
            return Ok(());
        }
        let outcome = reap_after_group_kill(child, &mut reap_state, &self.clock);
        match outcome {
            Ok((_, witness)) => {
                self.lifecycle = ManagedLifecycle::Confirmed(witness);
                self.streams.clear();
                Ok(())
            }
            Err(err) => {
                self.persist_reap_state(reap_state);
                Err(err)
            }
        }
    }

    fn abort_on_timeout(&mut self) -> ProcessError {
        match self.try_abort_active() {
            Ok(()) => ProcessError::TimedOut { timeout: self.timeout },
            Err(kill_err) => kill_err,
        }
    }

    fn advance_running_leader(
        &mut self,
        stream_status: &mut StreamPollStatus,
    ) -> Result<bool, ProcessError> {
        let now = self.clock.now();
        let should_probe = stream_status.all_ready()
            || self.last_leader_probe.is_none_or(|last| {
                now.saturating_duration_since(last) >= self.leader_probe_interval_ms
            });
        let leader_state = if should_probe {
            self.last_leader_probe = Some(now);
            match self.lifecycle.as_active_mut() {
                Some(ActiveChild::Running(child) | ActiveChild::RunningAfterGroupKill(child)) => {
                    child
                        .poll_leader_state()
                        .map_err(|err| ProcessError::IoFailed(err.to_string()))?
                }
                _ => LeaderPollStatus::Running,
            }
        } else {
            LeaderPollStatus::Running
        };

        match leader_state {
            LeaderPollStatus::Running => {
                if self.clock.now().has_reached(self.deadline) {
                    return Err(self.abort_on_timeout());
                }
                return Ok(false);
            }
            LeaderPollStatus::ExitedUnreaped => {
                let exited_at = self.clock.now();
                match self.lifecycle.take_active() {
                    Some(ActiveChild::Running(child)) => {
                        self.lifecycle = ManagedLifecycle::Active(ActiveChild::Draining {
                            child,
                            exited_at,
                            reap_state: ChildReapState::Unreaped,
                        });
                    }
                    Some(ActiveChild::RunningAfterGroupKill(child)) => {
                        self.lifecycle = ManagedLifecycle::Active(ActiveChild::Draining {
                            child,
                            exited_at,
                            reap_state: ChildReapState::GroupKillSentUnreaped,
                        });
                    }
                    Some(other) => self.lifecycle = ManagedLifecycle::Active(other),
                    None => {}
                }
            }
            LeaderPollStatus::Reaped(exit) => {
                let exited_at = self.clock.now();
                match self.lifecycle.take_active() {
                    Some(
                        ActiveChild::Running(child) | ActiveChild::RunningAfterGroupKill(child),
                    ) => {
                        self.lifecycle = ManagedLifecycle::Active(ActiveChild::Draining {
                            child,
                            exited_at,
                            reap_state: ChildReapState::FullyReaped(exit),
                        });
                    }
                    Some(other) => self.lifecycle = ManagedLifecycle::Active(other),
                    None => {}
                }
            }
        }

        if !stream_status.all_ready() {
            *stream_status = match self.streams.poll_all() {
                Ok(status) => status,
                Err(err) => {
                    if let Err(abort_err) = self.try_abort_active() {
                        return Err(ProcessError::IoFailed(format!(
                            "{err}; cleanup failed: {abort_err}"
                        )));
                    }
                    return Err(err);
                }
            };
        }
        Ok(true)
    }

    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        if !self.is_active() {
            return Err(ProcessError::IoFailed("process handle already completed".to_owned()));
        }

        if self.clock.now().has_reached(self.deadline) {
            return Err(self.abort_on_timeout());
        }

        let mut stream_status = match self.streams.poll_all() {
            Ok(status) => status,
            Err(err) => {
                if let Err(abort_err) = self.try_abort_active() {
                    return Err(ProcessError::IoFailed(format!(
                        "{err}; cleanup failed: {abort_err}"
                    )));
                }
                return Err(err);
            }
        };

        let is_running = matches!(
            self.lifecycle.as_active(),
            Some(ActiveChild::Running(_) | ActiveChild::RunningAfterGroupKill(_))
        );
        if is_running && !self.advance_running_leader(&mut stream_status)? {
            return Ok(None);
        }

        if self.clock.now().has_reached(self.deadline) {
            return Err(self.abort_on_timeout());
        }

        let Some(ActiveChild::Draining { child, exited_at, reap_state }) =
            self.lifecycle.as_active_mut()
        else {
            return Ok(None);
        };

        if !stream_status.all_ready()
            && self.clock.now().saturating_duration_since(*exited_at) < self.post_exit_grace_ms
        {
            return Ok(None);
        }

        // Terminate any lingering descendants while the zombie leader still pins its PGID,
        // then reap the leader so neither descendants nor blocked reader threads survive.
        let (exit, witness) = match *reap_state {
            ChildReapState::FullyReaped(already_reaped) => {
                child
                    .finalize_containment()
                    .map_err(|err| ProcessError::IoFailed(err.to_string()))?;
                (already_reaped, mint_reaped_group_witness(child))
            }
            ChildReapState::Unreaped
            | ChildReapState::GroupKillSentUnreaped
            | ChildReapState::LeaderReapedAwaitingGroup(_) => {
                reap_after_group_kill(child, reap_state, &self.clock)?
            }
        };

        self.lifecycle = ManagedLifecycle::Confirmed(witness);
        if self.clock.now().has_reached(self.deadline) {
            self.streams.clear();
            return Err(ProcessError::TimedOut { timeout: self.timeout });
        }
        let StdinPoll::Resolved(stdin_delivery) = stream_status.stdin else {
            self.streams.clear();
            return Err(ProcessError::IoFailed(
                "stdin write did not complete before post-exit drain deadline".to_owned(),
            ));
        };
        let (stdout_bytes, stderr_bytes) = self.streams.take_ready_outputs();

        Ok(Some(ProcessOutput {
            exit,
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
            stdin_delivery,
            containment_tier: witness.containment_tier(),
        }))
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        self.try_abort_active()
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        let mut newly_reaped: Option<ChildReapState> = None;
        let confirmed = match &mut self.lifecycle {
            ManagedLifecycle::Confirmed(witness) => ProcessStopStatus::ConfirmedStopped(*witness),
            ManagedLifecycle::OrphanAdopted => ProcessStopStatus::Inconclusive,
            ManagedLifecycle::Active(ActiveChild::Draining {
                child,
                reap_state: ChildReapState::FullyReaped(_),
                ..
            }) => finalize_and_confirm_group(child),
            ManagedLifecycle::Active(ActiveChild::Draining {
                child,
                reap_state: ChildReapState::LeaderReapedAwaitingGroup(_),
                ..
            }) => match child.probe_reaped_group_absent() {
                Ok(true) => finalize_and_confirm_absent(child),
                Ok(false) => ProcessStopStatus::StillRunning,
                Err(_) => ProcessStopStatus::Inconclusive,
            },
            ManagedLifecycle::Active(active) => {
                let can_reap_restricted = matches!(
                    active,
                    ActiveChild::RunningAfterGroupKill(_)
                        | ActiveChild::Draining {
                            reap_state: ChildReapState::GroupKillSentUnreaped,
                            ..
                        }
                );
                let child = active.child_mut();
                match child.poll_leader_state() {
                    Ok(LeaderPollStatus::Running) => ProcessStopStatus::StillRunning,
                    Ok(LeaderPollStatus::ExitedUnreaped) => match child.probe_group_stopped() {
                        Ok(GroupProbeStatus::NoLiveMembers) => match child.try_wait_exit() {
                            Ok(Some(exit)) => {
                                newly_reaped = Some(ChildReapState::FullyReaped(exit));
                                finalize_and_confirm_group(child)
                            }
                            Ok(None) => ProcessStopStatus::StillRunning,
                            Err(_) => ProcessStopStatus::Inconclusive,
                        },
                        Ok(GroupProbeStatus::LiveMembersRemain) => ProcessStopStatus::StillRunning,
                        Ok(GroupProbeStatus::RestrictedVisibility) if can_reap_restricted => {
                            match child.try_wait_exit() {
                                Ok(Some(exit)) => {
                                    newly_reaped =
                                        Some(ChildReapState::LeaderReapedAwaitingGroup(exit));
                                    match child.probe_reaped_group_absent() {
                                        Ok(true) => finalize_and_confirm_absent(child),
                                        Ok(false) => ProcessStopStatus::StillRunning,
                                        Err(_) => ProcessStopStatus::Inconclusive,
                                    }
                                }
                                Ok(None) => ProcessStopStatus::StillRunning,
                                Err(_) => ProcessStopStatus::Inconclusive,
                            }
                        }
                        Ok(GroupProbeStatus::RestrictedVisibility) => {
                            ProcessStopStatus::Inconclusive
                        }
                        Err(_) => ProcessStopStatus::Inconclusive,
                    },
                    Ok(LeaderPollStatus::Reaped(exit)) => {
                        newly_reaped = Some(ChildReapState::FullyReaped(exit));
                        finalize_and_confirm_group(child)
                    }
                    Err(_) => ProcessStopStatus::Inconclusive,
                }
            }
        };
        if let ProcessStopStatus::ConfirmedStopped(witness) = confirmed {
            self.lifecycle = ManagedLifecycle::Confirmed(witness);
            self.streams.clear();
        } else if let Some(reap_state) = newly_reaped {
            self.persist_reap_state(reap_state);
        }
        confirmed
    }
}

const BOUNDED_REAP_ATTEMPTS: usize = 50;
const BOUNDED_REAP_YIELD_ATTEMPTS: usize = 4;
const BOUNDED_REAP_SLEEP_MS: u64 = 5;

fn pause_reap_attempt<Clk: ClockPort>(attempt: usize, clock: &Clk) {
    if attempt < BOUNDED_REAP_YIELD_ATTEMPTS {
        thread::yield_now();
    } else {
        clock.sleep(Duration::from_millis(BOUNDED_REAP_SLEEP_MS));
    }
}

fn reap_after_group_kill<C: ManagedChildPort, Clk: ClockPort>(
    child: &mut C,
    reap_state: &mut ChildReapState,
    clock: &Clk,
) -> Result<(ProcessExit, ConfirmedTermination), ProcessError> {
    let needs_group_kill = !matches!(*reap_state, ChildReapState::LeaderReapedAwaitingGroup(_));
    if needs_group_kill {
        execute_group_kill(child).map_err(|err| ProcessError::IoFailed(err.to_string()))?;
        *reap_state = ChildReapState::GroupKillSentUnreaped;
    }
    let mut group_confirmed = false;
    for attempt in 0..BOUNDED_REAP_ATTEMPTS {
        let leader_unreaped = !matches!(*reap_state, ChildReapState::LeaderReapedAwaitingGroup(_));
        if !group_confirmed && leader_unreaped {
            match child.probe_group_stopped() {
                Ok(GroupProbeStatus::NoLiveMembers) => {
                    group_confirmed = true;
                }
                Ok(GroupProbeStatus::LiveMembersRemain) => {
                    pause_reap_attempt(attempt, clock);
                    continue;
                }
                Ok(GroupProbeStatus::RestrictedVisibility) => match child.try_wait_exit() {
                    Ok(Some(exit)) => {
                        *reap_state = ChildReapState::LeaderReapedAwaitingGroup(exit);
                    }
                    Ok(None) => {
                        pause_reap_attempt(attempt, clock);
                        continue;
                    }
                    Err(err) => return Err(ProcessError::IoFailed(err.to_string())),
                },
                Err(err) => return Err(ProcessError::IoFailed(err.to_string())),
            }
        }
        if let ChildReapState::LeaderReapedAwaitingGroup(exit) = *reap_state {
            match child.probe_reaped_group_absent() {
                Ok(true) => {
                    child
                        .finalize_containment()
                        .map_err(|err| ProcessError::IoFailed(err.to_string()))?;
                    return Ok((exit, mint_reaped_group_absent_witness(child)));
                }
                Ok(false) => {
                    pause_reap_attempt(attempt, clock);
                    continue;
                }
                Err(err) => return Err(ProcessError::IoFailed(err.to_string())),
            }
        }
        match child.try_wait_exit() {
            Ok(Some(exit)) => {
                *reap_state = ChildReapState::FullyReaped(exit);
                child
                    .finalize_containment()
                    .map_err(|err| ProcessError::IoFailed(err.to_string()))?;
                return Ok((exit, mint_reaped_group_witness(child)));
            }
            Ok(None) => pause_reap_attempt(attempt, clock),
            Err(err) => return Err(ProcessError::IoFailed(err.to_string())),
        }
    }
    if !group_confirmed {
        return Err(ProcessError::IoFailed(
            "live process group members remained after termination signal".to_owned(),
        ));
    }
    Err(ProcessError::IoFailed(
        "child process did not exit within bounded reap window after termination signal".to_owned(),
    ))
}

const MAX_SYNC_CLEANUP_RETRIES: usize = 16;

fn confirm_managed_abort<C: ManagedChildPort, Clk: ClockPort>(
    managed: &mut ManagedProcess<C, Clk>,
    primary_err: Option<&ProcessError>,
) -> Result<(), String> {
    let mut last_err = primary_err.cloned();
    for attempt in 0..=MAX_SYNC_CLEANUP_RETRIES {
        if !managed.is_active() {
            return Ok(());
        }
        match managed.kill() {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if managed.poll_stop_status().is_confirmed() {
                    return Ok(());
                }
                if attempt < MAX_SYNC_CLEANUP_RETRIES {
                    managed.clock.sleep(Duration::from_millis(BOUNDED_REAP_SLEEP_MS));
                }
            }
        }
    }
    let detail = last_err.map_or_else(|| "unknown error".to_owned(), |err| err.to_string());
    Err(format!("cleanup retries exhausted: {detail}"))
}

fn drive_managed_to_completion<C: ManagedChildPort, Clk: ClockPort>(
    managed: &mut ManagedProcess<C, Clk>,
    cancelled: Option<&AtomicBool>,
) -> Result<Option<ProcessOutput>, ProcessError> {
    let mut yields = 0u8;
    loop {
        if cancelled.is_some_and(|flag| flag.load(AtomicOrdering::Acquire)) {
            confirm_managed_abort(managed, None).map_err(ProcessError::UnconfirmedTermination)?;
            return Ok(None);
        }
        match managed.try_wait() {
            Ok(Some(output)) => return Ok(Some(output)),
            Ok(None) => {
                if yields < 8 {
                    yields += 1;
                    thread::yield_now();
                } else {
                    managed.clock.sleep(Duration::from_millis(1));
                }
            }
            Err(err) => {
                if !managed.is_active() {
                    return Err(err);
                }
                let hit_deadline = managed.clock.now().has_reached(managed.deadline);
                confirm_managed_abort(managed, Some(&err))
                    .map_err(ProcessError::UnconfirmedTermination)?;
                if hit_deadline {
                    return Err(ProcessError::TimedOut { timeout: managed.timeout });
                }
                return Err(err);
            }
        }
    }
}

fn cleanup_managed_on_init_error<C: ManagedChildPort, Clk: ClockPort>(
    managed: &mut ManagedProcess<C, Clk>,
    init_err: &io::Error,
) -> ProcessError {
    match confirm_managed_abort(managed, None) {
        Ok(()) => ProcessError::IoFailed(init_err.to_string()),
        Err(detail) => ProcessError::UnconfirmedTermination(format!("{init_err}; {detail}")),
    }
}

#[cfg(test)]
fn kill_and_reap<C: ManagedChildPort, Clk: ClockPort>(child: &mut C, clock: &Clk) {
    let mut state = ChildReapState::Unreaped;
    drop(reap_after_group_kill(child, &mut state, clock));
}

/// Production [`ProcessRunner`] and [`ProcessSpawner`] backed by an injectable
/// [`ProcessControlPort`] (defaulting to [`OsProcessControl`]).
///
/// Pipes `stdin`, captures `stdout` and `stderr`, enforces a bounded per-process
/// wall-clock timeout driven by its injected [`ClockPort`], and closes `stdin`
/// before waiting so headless CLIs never hang reading terminal input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdProcessRunner<C = SystemClock, P = OsProcessControl> {
    clock: C,
    control: P,
    timeout: CliTimeoutSecs,
    env_policy: ChildEnvPolicy,
}

impl Default for StdProcessRunner<SystemClock, OsProcessControl> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl StdProcessRunner<SystemClock, OsProcessControl> {
    /// Construct a new [`StdProcessRunner`] using [`SystemClock`],
    /// [`OsProcessControl`], [`CliTimeoutSecs::DEFAULT`], and
    /// [`ChildEnvPolicy::minimal`].
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self {
            clock: SystemClock::new(),
            control: OsProcessControl::new(),
            timeout: CliTimeoutSecs::DEFAULT,
            env_policy: ChildEnvPolicy::minimal(),
        }
    }
}

impl<C> StdProcessRunner<C, OsProcessControl> {
    /// Construct a [`StdProcessRunner`] with an explicit [`ClockPort`],
    /// [`OsProcessControl`], [`CliTimeoutSecs::DEFAULT`], and
    /// [`ChildEnvPolicy::minimal`].
    #[inline]
    #[must_use]
    pub fn with_clock(clock: C) -> Self {
        Self {
            clock,
            control: OsProcessControl::new(),
            timeout: CliTimeoutSecs::DEFAULT,
            env_policy: ChildEnvPolicy::minimal(),
        }
    }

    /// Construct a [`StdProcessRunner`] with an explicit [`ClockPort`],
    /// [`OsProcessControl`], wall-clock timeout, and [`ChildEnvPolicy::minimal`].
    #[inline]
    #[must_use]
    pub fn with_clock_and_timeout(clock: C, timeout: CliTimeoutSecs) -> Self {
        Self {
            clock,
            control: OsProcessControl::new(),
            timeout,
            env_policy: ChildEnvPolicy::minimal(),
        }
    }
}

impl<C, P> StdProcessRunner<C, P> {
    /// Construct a [`StdProcessRunner`] with explicit [`ClockPort`] and
    /// [`ProcessControlPort`] seams, [`CliTimeoutSecs::DEFAULT`], and
    /// [`ChildEnvPolicy::minimal`].
    #[inline]
    #[must_use]
    pub fn with_clock_and_control(clock: C, control: P) -> Self {
        Self {
            clock,
            control,
            timeout: CliTimeoutSecs::DEFAULT,
            env_policy: ChildEnvPolicy::minimal(),
        }
    }

    /// Construct a [`StdProcessRunner`] with explicit [`ClockPort`],
    /// [`ProcessControlPort`], wall-clock timeout, and
    /// [`ChildEnvPolicy::minimal`].
    #[inline]
    #[must_use]
    pub fn with_clock_control_and_timeout(clock: C, control: P, timeout: CliTimeoutSecs) -> Self {
        Self { clock, control, timeout, env_policy: ChildEnvPolicy::minimal() }
    }

    /// Override the bounded wall-clock timeout enforced by this runner.
    #[inline]
    #[must_use]
    pub fn with_timeout(mut self, timeout: CliTimeoutSecs) -> Self {
        self.timeout = timeout;
        self
    }

    /// Override the default [`ChildEnvPolicy`] used when callers invoke
    /// [`ProcessRunner::run`] or [`ProcessSpawner::spawn`] without a scoped
    /// policy override.
    #[inline]
    #[must_use]
    pub fn with_env_policy(mut self, env_policy: ChildEnvPolicy) -> Self {
        self.env_policy = env_policy;
        self
    }

    /// Return the configured bounded wall-clock timeout.
    #[inline]
    #[must_use]
    pub const fn timeout(&self) -> CliTimeoutSecs {
        self.timeout
    }

    /// Borrow the default [`ChildEnvPolicy`] enforced by this runner.
    #[inline]
    #[must_use]
    pub const fn env_policy(&self) -> &ChildEnvPolicy {
        &self.env_policy
    }

    /// Borrow the injected [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }

    /// Borrow the injected [`ProcessControlPort`].
    #[inline]
    #[must_use]
    pub const fn control(&self) -> &P {
        &self.control
    }

    /// Mutably borrow the injected [`ProcessControlPort`].
    #[inline]
    #[must_use]
    pub const fn control_mut(&mut self) -> &mut P {
        &mut self.control
    }

    /// Return the [`ContainmentTier`] reported by the injected
    /// [`ProcessControlPort`].
    #[inline]
    #[must_use]
    pub fn containment_tier(&self) -> ContainmentTier
    where
        P: ProcessControlPort,
    {
        self.control.containment_tier()
    }
}

impl<C: ClockPort + Clone + Send + 'static, P: ProcessControlPort> ProcessRunner
    for StdProcessRunner<C, P>
{
    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        Some(self.timeout)
    }

    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.run_with_timeout(spec, self.timeout)
    }

    fn run_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<ProcessOutput, ProcessError> {
        let effective = if timeout < self.timeout { timeout } else { self.timeout };
        self.run_with_budget(spec, effective, effective.as_millis())
    }

    fn run_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<ProcessOutput, ProcessError> {
        self.run_with_stop_handle(spec, Some(timeout), Some(budget_ms), None)
            .map_err(adopt_failure_stop_handle)?
            .ok_or_else(|| {
                ProcessError::IoFailed("process completed without captured output".to_owned())
            })
    }

    fn run_cancellable(
        &mut self,
        spec: &CommandSpec,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.run_cancellable_with_timeout(spec, self.timeout, cancelled)
    }

    fn run_cancellable_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        let effective = if timeout < self.timeout { timeout } else { self.timeout };
        self.run_cancellable_with_budget(spec, effective, effective.as_millis(), cancelled)
    }

    fn run_cancellable_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.run_with_stop_handle(spec, Some(timeout), Some(budget_ms), Some(cancelled))
            .map_err(adopt_failure_stop_handle)
    }

    fn run_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        let policy = self.env_policy.clone();
        self.run_with_env_policy(spec, &policy, timeout, budget_ms, cancelled)
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        if cancelled.is_some_and(|flag| flag.load(AtomicOrdering::Acquire)) {
            return Ok(None);
        }
        let effective = timeout.map_or(self.timeout, |limit| limit.min(self.timeout));
        let clamped_ms = match budget_ms {
            Some(0) => {
                return Err(ProcessFailure::from_error(ProcessError::TimedOut {
                    timeout: effective,
                }));
            }
            Some(ms) => effective.as_millis().min(ms),
            None => effective.as_millis(),
        };
        let mut handle =
            self.spawn_with_effective_budget(spec, env_policy, effective, clamped_ms)?;
        match drive_managed_to_completion(&mut handle.inner, cancelled) {
            Ok(output) => Ok(output),
            Err(err) => {
                if handle.inner.is_active() {
                    Err(ProcessFailure::with_unconfirmed_stop(
                        err,
                        BoxedSpawnedProcess::new(Box::new(handle)),
                    ))
                } else {
                    Err(ProcessFailure::from_error(err))
                }
            }
        }
    }
}

/// Live child process handle returned by [`StdProcessRunner::spawn`].
///
/// Drains `stdout` and `stderr` into bounded buffers capped at
/// [`MAX_PROCESS_OUTPUT_BYTES`] to prevent pipe-buffer deadlocks and unbounded
/// buffer growth, enforces its bounded wall-clock deadline via its injected
/// [`ClockPort`], polls both exit status and stream completion without blocking
/// via [`SpawnedProcess::try_wait`], and terminates plus reaps the child
/// process group on [`SpawnedProcess::kill`] or drop.
pub struct StdSpawnedProcess<
    C: ClockPort = SystemClock,
    M: ManagedChildPort + Send + 'static = OsManagedChild,
> {
    inner: ManagedProcess<M, C>,
}

impl<C: ClockPort, M: ManagedChildPort + Send + 'static> fmt::Debug for StdSpawnedProcess<C, M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StdSpawnedProcess")
            .field("active", &self.inner.is_active())
            .finish_non_exhaustive()
    }
}

impl<C: ClockPort + Send, M: ManagedChildPort + Send + 'static> SpawnedProcess
    for StdSpawnedProcess<C, M>
{
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        self.inner.try_wait()
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        self.inner.kill()
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        self.inner.poll_stop_status()
    }
}

impl<C: ManagedChildPort + Send + 'static, Clk: ClockPort> ManagedProcess<C, Clk> {
    fn abort_or_adopt_on_drop(&mut self) {
        let Some(active) = self.lifecycle.as_active() else {
            return;
        };
        let should_adopt = active.child().adopt_orphan_on_drop();
        if self.kill().is_err() {
            self.streams.clear();
            let lifecycle =
                core::mem::replace(&mut self.lifecycle, ManagedLifecycle::OrphanAdopted);
            if should_adopt {
                let orphan = ManagedProcess {
                    lifecycle,
                    streams: StreamSlots::empty(),
                    clock: SystemClock::new(),
                    deadline: MonotonicInstant::ZERO,
                    timeout: self.timeout,
                    post_exit_grace_ms: self.post_exit_grace_ms,
                    leader_probe_interval_ms: self.leader_probe_interval_ms,
                    last_leader_probe: None,
                };
                adopt_orphan_stop_handle(orphan);
            }
        }
    }
}

impl<C: ClockPort, M: ManagedChildPort + Send + 'static> Drop for StdSpawnedProcess<C, M> {
    fn drop(&mut self) {
        self.inner.abort_or_adopt_on_drop();
    }
}

impl<C: ClockPort + Clone + Send + 'static, P: ProcessControlPort> StdProcessRunner<C, P> {
    fn build_handle(
        &self,
        child: P::Child,
        streams: StreamSlots,
        deadline: MonotonicInstant,
        timeout: CliTimeoutSecs,
    ) -> StdSpawnedProcess<C, P::Child> {
        StdSpawnedProcess {
            inner: ManagedProcess {
                lifecycle: ManagedLifecycle::Active(ActiveChild::Running(child)),
                streams,
                clock: self.clock.clone(),
                deadline,
                timeout,
                post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                leader_probe_interval_ms: LEADER_STATE_PROBE_INTERVAL_MS,
                last_leader_probe: None,
            },
        }
    }

    fn abort_init_handle(
        mut handle: StdSpawnedProcess<C, P::Child>,
        init_err: &io::Error,
    ) -> ProcessFailure {
        let err = cleanup_managed_on_init_error(&mut handle.inner, init_err);
        if handle.inner.is_active() {
            ProcessFailure::with_unconfirmed_stop(err, BoxedSpawnedProcess::new(Box::new(handle)))
        } else {
            ProcessFailure::from_error(err)
        }
    }

    fn spawn_with_effective_budget(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        effective: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<StdSpawnedProcess<C, P::Child>, ProcessFailure> {
        let deadline = self.clock.now().saturating_add_millis(budget_ms);
        let mut child = self.control.spawn_child(spec, env_policy).map_err(|err| {
            ProcessFailure::from_error(ProcessError::SpawnFailed {
                program: spec.program.as_str().to_owned(),
                detail: err.to_string(),
            })
        })?;

        let stdin = match self.control.start_stdin(&mut child, &spec.stdin) {
            Ok(stream) => stream.map(ChildStdinStream::into_slot),
            Err(err) => {
                return Err(Self::abort_init_handle(
                    self.build_handle(child, StreamSlots::empty(), deadline, effective),
                    &err,
                ));
            }
        };

        let stdout = match self.control.start_stdout(&mut child) {
            Ok(stream) => stream.map(ChildOutputStream::into_slot),
            Err(err) => {
                return Err(Self::abort_init_handle(
                    self.build_handle(child, StreamSlots::empty(), deadline, effective),
                    &err,
                ));
            }
        };

        let stderr = match self.control.start_stderr(&mut child) {
            Ok(stream) => stream.map(ChildOutputStream::into_slot),
            Err(err) => {
                return Err(Self::abort_init_handle(
                    self.build_handle(child, StreamSlots::empty(), deadline, effective),
                    &err,
                ));
            }
        };

        Ok(self.build_handle(child, StreamSlots { stdin, stdout, stderr }, deadline, effective))
    }
}

impl<C: ClockPort + Clone + Send + 'static, P: ProcessControlPort> ProcessSpawner
    for StdProcessRunner<C, P>
{
    type Handle = StdSpawnedProcess<C, P::Child>;

    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        Some(self.timeout)
    }

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        self.spawn_with_timeout(spec, self.timeout)
    }

    fn spawn_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<Self::Handle, ProcessError> {
        self.spawn_with_stop_handle(spec, Some(timeout), None).map_err(adopt_failure_stop_handle)
    }

    fn spawn_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<Self::Handle, ProcessError> {
        self.spawn_with_stop_handle(spec, Some(timeout), Some(budget_ms))
            .map_err(adopt_failure_stop_handle)
    }

    fn spawn_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        let policy = self.env_policy.clone();
        self.spawn_with_env_policy(spec, &policy, timeout, budget_ms)
    }

    fn spawn_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        let effective = timeout.map_or(self.timeout, |limit| limit.min(self.timeout));
        let clamped_ms = match budget_ms {
            Some(0) => {
                return Err(ProcessFailure::from_error(ProcessError::TimedOut {
                    timeout: effective,
                }));
            }
            Some(ms) => effective.as_millis().min(ms),
            None => effective.as_millis(),
        };
        self.spawn_with_effective_budget(spec, env_policy, effective, clamped_ms)
    }
}

struct ThreadedProcessOutcome {
    result: Result<ProcessOutput, ProcessError>,
    unconfirmed_stop: Option<BoxedSpawnedProcess>,
}

fn reap_joined_worker(
    handle_rx: &mpsc::Receiver<thread::JoinHandle<()>>,
    exited_tx: &mpsc::SyncSender<()>,
) {
    if let Ok(worker) = handle_rx.recv() {
        drop(worker.join());
        let _ = exited_tx.send(());
    }
}

enum ThreadedStopState {
    Running,
    ConfirmedStopped(ConfirmedTermination),
    UnconfirmedWithHandle(BoxedSpawnedProcess),
    UnconfirmedPermanent,
}

/// Non-blocking [`SpawnedProcess`] handle backed by a background thread executing a [`ProcessRunner`].
///
/// [`SpawnedProcess::kill`] marks the handle cancelled so work that has not yet
/// entered [`ProcessRunner::run`] (including work waiting on a
/// [`SharedProcessRunner`] lock) is skipped, and retains its completion signal until
/// the background thread has actually exited so callers never release scheduler
/// capacity while execution remains active. Prefer [`StdProcessRunner`]
/// (`ProcessSpawner`) when real OS process termination is required.
pub struct ThreadedProcessHandle {
    receiver: Option<mpsc::Receiver<ThreadedProcessOutcome>>,
    state: ThreadedStopState,
    exited_rx: Option<mpsc::Receiver<()>>,
    resource_tx: Option<mpsc::Sender<Box<dyn core::any::Any + Send>>>,
    cancelled: Arc<AtomicBool>,
}

impl fmt::Debug for ThreadedProcessHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadedProcessHandle")
            .field("cancelled", &self.is_cancelled())
            .field("completed", &matches!(self.state, ThreadedStopState::ConfirmedStopped(_)))
            .field(
                "has_unconfirmed_stop",
                &matches!(
                    self.state,
                    ThreadedStopState::UnconfirmedWithHandle(_)
                        | ThreadedStopState::UnconfirmedPermanent
                ),
            )
            .finish_non_exhaustive()
    }
}

impl ThreadedProcessHandle {
    /// Return `true` if [`SpawnedProcess::kill`] has marked this handle cancelled.
    #[inline]
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(AtomicOrdering::Acquire)
    }

    fn check_thread_exited(&mut self) -> bool {
        let Some(exited_rx) = self.exited_rx.as_ref() else {
            return true;
        };
        if exited_rx.try_recv().is_ok() {
            self.exited_rx = None;
            self.resource_tx = None;
            true
        } else {
            false
        }
    }

    fn absorb_outcome_from_receiver(&mut self) -> Option<Result<ProcessOutput, ProcessError>> {
        match self.receiver.take().and_then(|rx| rx.try_recv().ok()) {
            Some(ThreadedProcessOutcome { result, unconfirmed_stop: Some(stop) }) => {
                self.state = ThreadedStopState::UnconfirmedWithHandle(stop);
                Some(result)
            }
            Some(ThreadedProcessOutcome {
                result: err @ Err(ProcessError::UnconfirmedTermination(_)),
                unconfirmed_stop: None,
            }) => {
                self.state = ThreadedStopState::UnconfirmedPermanent;
                Some(err)
            }
            Some(ThreadedProcessOutcome { result, unconfirmed_stop: None }) => {
                self.state = ThreadedStopState::ConfirmedStopped(
                    ConfirmedTermination::from_threaded_worker_exit(),
                );
                Some(result)
            }
            None => {
                self.state = ThreadedStopState::ConfirmedStopped(
                    ConfirmedTermination::from_threaded_worker_exit(),
                );
                None
            }
        }
    }
}

impl SpawnedProcess for ThreadedProcessHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        match self.state {
            ThreadedStopState::ConfirmedStopped(_) => {
                return Err(ProcessError::IoFailed("process handle already completed".to_owned()));
            }
            ThreadedStopState::UnconfirmedWithHandle(_)
            | ThreadedStopState::UnconfirmedPermanent => {
                return Err(ProcessError::UnconfirmedTermination(
                    "process termination remains unconfirmed".to_owned(),
                ));
            }
            ThreadedStopState::Running => {}
        }
        if !self.check_thread_exited() {
            return Ok(None);
        }
        match self.absorb_outcome_from_receiver() {
            Some(result) => result.map(Some),
            None => Err(ProcessError::IoFailed("worker thread exited without output".to_owned())),
        }
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        self.cancelled.store(true, AtomicOrdering::Release);
        if matches!(self.state, ThreadedStopState::Running) {
            if !self.check_thread_exited() {
                return Err(ProcessError::IoFailed(
                    "cooperative cancellation requested while background thread is still executing"
                        .to_owned(),
                ));
            }
            drop(self.absorb_outcome_from_receiver());
        }
        match &mut self.state {
            ThreadedStopState::ConfirmedStopped(_) => Ok(()),
            ThreadedStopState::UnconfirmedWithHandle(stop) => {
                stop.kill()?;
                let witness = match stop.poll_stop_status() {
                    ProcessStopStatus::ConfirmedStopped(witness)
                    | ProcessStopStatus::ConfirmedWithOutput { termination: witness, .. } => {
                        witness
                    }
                    ProcessStopStatus::StillRunning | ProcessStopStatus::Inconclusive => {
                        ConfirmedTermination::from_threaded_worker_exit()
                    }
                };
                self.state = ThreadedStopState::ConfirmedStopped(witness);
                Ok(())
            }
            ThreadedStopState::UnconfirmedPermanent | ThreadedStopState::Running => {
                Err(ProcessError::UnconfirmedTermination(
                    "process termination remains unconfirmed without a stop handle".to_owned(),
                ))
            }
        }
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        if matches!(self.state, ThreadedStopState::Running) {
            if !self.check_thread_exited() {
                return ProcessStopStatus::StillRunning;
            }
            drop(self.absorb_outcome_from_receiver());
        }
        match &mut self.state {
            ThreadedStopState::ConfirmedStopped(witness) => {
                ProcessStopStatus::ConfirmedStopped(*witness)
            }
            ThreadedStopState::UnconfirmedWithHandle(stop) => match stop.poll_stop_status() {
                ProcessStopStatus::ConfirmedStopped(witness)
                | ProcessStopStatus::ConfirmedWithOutput { termination: witness, .. } => {
                    self.state = ThreadedStopState::ConfirmedStopped(witness);
                    ProcessStopStatus::ConfirmedStopped(witness)
                }
                ProcessStopStatus::StillRunning => ProcessStopStatus::StillRunning,
                ProcessStopStatus::Inconclusive => ProcessStopStatus::Inconclusive,
            },
            ThreadedStopState::UnconfirmedPermanent | ThreadedStopState::Running => {
                ProcessStopStatus::Inconclusive
            }
        }
    }

    fn retain_resource(
        &mut self,
        resource: Box<dyn core::any::Any + Send>,
    ) -> Option<Box<dyn core::any::Any + Send>> {
        match self.resource_tx.as_ref() {
            Some(tx) => tx.send(resource).err().map(|err| err.0),
            None => Some(resource),
        }
    }
}

impl Drop for ThreadedProcessHandle {
    fn drop(&mut self) {
        self.cancelled.store(true, AtomicOrdering::Release);
    }
}

/// Concurrent [`ProcessSpawner`] executing each command on a background thread
/// via a [`ProcessRunner`].
///
/// Each [`ProcessSpawner::spawn`] call prepares a per-thread worker via
/// [`ProcessRunner::prepare_threaded`] so barrier-synchronized and stateless
/// runners run concurrently without holding a shared lock across blocking I/O,
/// while [`FakeProcessRunner`] records every dispatch and advances through its
/// scripted response queue in order. For custom stateful runners that do not
/// override `prepare_threaded`, wrap them in [`SharedProcessRunner`] (which
/// stores timeout ceilings lock-free outside the execution mutex) or use
/// interior synchronization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadedProcessSpawner<R, C = SystemClock> {
    runner: R,
    clock: C,
}

impl<R> ThreadedProcessSpawner<R, SystemClock> {
    /// Wrap a cloneable [`ProcessRunner`] for concurrent background execution
    /// using [`SystemClock`] for worker scheduling budget deduction.
    #[inline]
    #[must_use]
    pub const fn new(runner: R) -> Self {
        Self { runner, clock: SystemClock::new() }
    }
}

impl<R, C> ThreadedProcessSpawner<R, C> {
    /// Wrap a cloneable [`ProcessRunner`] with an explicit [`ClockPort`] for
    /// deterministic worker scheduling budget deduction.
    #[inline]
    #[must_use]
    pub const fn with_clock(runner: R, clock: C) -> Self {
        Self { runner, clock }
    }

    /// Borrow the underlying [`ProcessRunner`].
    #[inline]
    #[must_use]
    pub const fn runner(&self) -> &R {
        &self.runner
    }

    /// Mutably borrow the underlying [`ProcessRunner`].
    #[inline]
    #[must_use]
    pub const fn runner_mut(&mut self) -> &mut R {
        &mut self.runner
    }

    /// Borrow the injected [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &C {
        &self.clock
    }
}

impl<R: ProcessRunner + Clone + Send + 'static, C: ClockPort + Clone + Send + 'static>
    ProcessSpawner for ThreadedProcessSpawner<R, C>
{
    type Handle = ThreadedProcessHandle;

    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        self.runner.max_timeout()
    }

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        self.spawn_inner(spec, None, None, None)
    }

    fn spawn_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<Self::Handle, ProcessError> {
        self.spawn_inner(spec, None, Some(timeout), None)
    }

    fn spawn_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<Self::Handle, ProcessError> {
        self.spawn_inner(spec, None, Some(timeout), Some(budget_ms))
    }

    fn spawn_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        self.spawn_inner(spec, None, timeout, budget_ms).map_err(ProcessFailure::from_error)
    }

    fn spawn_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, ProcessFailure> {
        self.spawn_inner(spec, Some(env_policy), timeout, budget_ms)
            .map_err(ProcessFailure::from_error)
    }
}

fn dispatch_runner_with_optional_env_policy<R: ProcessRunner>(
    runner: &mut R,
    spec: &CommandSpec,
    env_policy: Option<&ChildEnvPolicy>,
    timeout: Option<CliTimeoutSecs>,
    budget_ms: Option<u64>,
    cancelled: Option<&AtomicBool>,
) -> Result<Option<ProcessOutput>, ProcessFailure> {
    if let Some(policy) = env_policy {
        runner.run_with_env_policy(spec, policy, timeout, budget_ms, cancelled)
    } else {
        runner.run_with_stop_handle(spec, timeout, budget_ms, cancelled)
    }
}

fn remaining_budget_ms<Clk: ClockPort>(
    started_at: MonotonicInstant,
    clock: &Clk,
    budget_ms: u64,
) -> u64 {
    let elapsed_ms = clock.now().saturating_duration_since(started_at);
    budget_ms.saturating_sub(elapsed_ms)
}

fn shortest_cli_limit(
    timeout: Option<CliTimeoutSecs>,
    ceiling: Option<CliTimeoutSecs>,
    budget_ms: Option<u64>,
) -> Option<(CliTimeoutSecs, u64)> {
    let effective_timeout = match (timeout, ceiling) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let effective_budget_ms = match (effective_timeout.map(CliTimeoutSecs::as_millis), budget_ms) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    effective_budget_ms.map(|ms| (effective_timeout.unwrap_or(CliTimeoutSecs::DEFAULT), ms))
}

impl<R: ProcessRunner + Clone + Send + 'static, C: ClockPort + Clone + Send + 'static>
    ThreadedProcessSpawner<R, C>
{
    fn spawn_inner(
        &mut self,
        spec: &CommandSpec,
        env_policy: Option<&ChildEnvPolicy>,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<ThreadedProcessHandle, ProcessError> {
        let started_at = self.clock.now();
        let worker_clock = self.clock.clone();
        let effective_limit = shortest_cli_limit(timeout, self.runner.max_timeout(), budget_ms);
        let mut runner = self.runner.prepare_threaded(spec);
        let owned_spec = spec.clone();
        let owned_env_policy = env_policy.cloned();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_worker = Arc::clone(&cancelled);
        let (tx, rx) = mpsc::sync_channel::<ThreadedProcessOutcome>(1);
        let (resource_tx, resource_rx) = mpsc::channel::<Box<dyn core::any::Any + Send>>();
        let (handle_tx, handle_rx) = mpsc::sync_channel::<thread::JoinHandle<()>>(1);
        let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);

        let _reaper = thread::Builder::new()
            .spawn(move || reap_joined_worker(&handle_rx, &exited_tx))
            .map_err(|err| ProcessError::SpawnFailed {
                program: spec.program.as_str().to_owned(),
                detail: err.to_string(),
            })?;

        let worker_handle = thread::Builder::new()
            .spawn(move || {
                let _retained_resources = resource_rx;
                if cancelled_worker.load(AtomicOrdering::Acquire) {
                    return;
                }
                let call_result = match effective_limit {
                    Some((limit, limit_ms)) => {
                        let remaining_ms = remaining_budget_ms(started_at, &worker_clock, limit_ms);
                        if remaining_ms == 0 {
                            Err(ProcessFailure::from_error(ProcessError::TimedOut {
                                timeout: limit,
                            }))
                        } else {
                            dispatch_runner_with_optional_env_policy(
                                &mut runner,
                                &owned_spec,
                                owned_env_policy.as_ref(),
                                Some(limit),
                                Some(remaining_ms),
                                Some(&cancelled_worker),
                            )
                        }
                    }
                    None => dispatch_runner_with_optional_env_policy(
                        &mut runner,
                        &owned_spec,
                        owned_env_policy.as_ref(),
                        None,
                        None,
                        Some(&cancelled_worker),
                    ),
                };
                let (outcome, unconfirmed_stop) = match call_result {
                    Ok(Some(output)) => (Ok(output), None),
                    Ok(None) => return,
                    Err(ProcessFailure::Terminal(error)) => (Err(error), None),
                    Err(ProcessFailure::Unconfirmed { error, stop_handle }) => {
                        (Err(error), stop_handle)
                    }
                };
                let must_deliver = unconfirmed_stop.is_some()
                    || matches!(outcome, Err(ProcessError::UnconfirmedTermination(_)));
                if must_deliver || !cancelled_worker.load(AtomicOrdering::Acquire) {
                    drop(tx.send(ThreadedProcessOutcome { result: outcome, unconfirmed_stop }));
                }
            })
            .map_err(|err| ProcessError::SpawnFailed {
                program: spec.program.as_str().to_owned(),
                detail: err.to_string(),
            })?;
        drop(handle_tx.send(worker_handle));

        Ok(ThreadedProcessHandle {
            receiver: Some(rx),
            state: ThreadedStopState::Running,
            exited_rx: Some(exited_rx),
            resource_tx: Some(resource_tx),
            cancelled,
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
    recorded_env_policies: Vec<ChildEnvPolicy>,
}

impl FakeProcessRunner {
    /// Construct an empty [`FakeProcessRunner`] with zero queued responses.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { responses: VecDeque::new(), recorded: Vec::new(), recorded_env_policies: Vec::new() }
    }

    /// Construct a [`FakeProcessRunner`] preloaded with `responses`.
    #[must_use]
    pub fn with_responses<I>(responses: I) -> Self
    where
        I: IntoIterator<Item = Result<ProcessOutput, ProcessError>>,
    {
        Self {
            responses: responses.into_iter().collect(),
            recorded: Vec::new(),
            recorded_env_policies: Vec::new(),
        }
    }

    /// Enqueue a successful zero-exit [`ProcessOutput`] with `stdout` and empty `stderr`.
    pub fn push_stdout(&mut self, stdout: impl Into<String>) {
        self.push_output(ProcessOutput::new(ProcessExit::SUCCESS, stdout, String::new()));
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

    /// Return all [`ChildEnvPolicy`] values recorded via
    /// [`ProcessRunner::run_with_env_policy`] in exact call order.
    #[inline]
    #[must_use]
    pub fn recorded_env_policies(&self) -> &[ChildEnvPolicy] {
        &self.recorded_env_policies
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

    fn prepare_threaded(&mut self, spec: &CommandSpec) -> Self {
        self.recorded.push(spec.clone());
        let next = self.responses.pop_front().unwrap_or(Err(ProcessError::NoScriptedResponse));
        Self::with_responses([next])
    }

    fn prepare_threaded_with(&mut self, spec: &CommandSpec, _fallback: Self) -> Self {
        self.prepare_threaded(spec)
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.recorded_env_policies.push(env_policy.clone());
        self.run_with_stop_handle(spec, timeout, budget_ms, cancelled)
    }
}

enum SharedBudgetAnchor {
    Instant(std::time::Instant),
    #[cfg(test)]
    Manual {
        clock: Arc<symbiote_runtime::ManualClock>,
        started_at: MonotonicInstant,
    },
}

impl SharedBudgetAnchor {
    fn remaining_ms(&self, budget_ms: u64) -> u64 {
        let elapsed_ms = match self {
            Self::Instant(started_at) => {
                u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
            }
            #[cfg(test)]
            Self::Manual { clock, started_at } => {
                clock.now().saturating_duration_since(*started_at)
            }
        };
        budget_ms.saturating_sub(elapsed_ms)
    }
}

/// Cloneable, mutex-serialized [`ProcessRunner`] wrapper that stores the
/// configured timeout ceiling outside the execution mutex as an immutable
/// invariant so deadline queries remain lock-free and cannot drift under
/// contention.
#[derive(Debug)]
pub struct SharedProcessRunner<R> {
    inner: Arc<Mutex<R>>,
    max_timeout: Option<CliTimeoutSecs>,
    #[cfg(test)]
    test_clock: Option<Arc<symbiote_runtime::ManualClock>>,
    #[cfg(test)]
    after_pre_lock_tx: Arc<Mutex<Option<mpsc::SyncSender<()>>>>,
}

impl<R: ProcessRunner> SharedProcessRunner<R> {
    /// Wrap `runner` in shared mutex ownership while recording its configured
    /// timeout ceiling immutably outside the execution mutex.
    #[must_use]
    pub fn new(runner: R) -> Self {
        let max_timeout = runner.max_timeout();
        Self {
            inner: Arc::new(Mutex::new(runner)),
            max_timeout,
            #[cfg(test)]
            test_clock: None,
            #[cfg(test)]
            after_pre_lock_tx: Arc::new(Mutex::new(None)),
        }
    }
}

impl<R> SharedProcessRunner<R> {
    /// Inspect the inner runner under its execution mutex without exposing
    /// mutable access that could alter the wrapper's immutable timeout ceiling.
    ///
    /// # Errors
    ///
    /// Returns [`ProcessError::IoFailed`] if a previous lock holder panicked.
    pub fn inspect<Out>(&self, f: impl FnOnce(&R) -> Out) -> Result<Out, ProcessError> {
        let guard = self.inner.lock().map_err(|_| {
            ProcessError::IoFailed("shared process runner lock poisoned".to_owned())
        })?;
        Ok(f(&guard))
    }

    #[cfg(test)]
    fn start_anchor(&self) -> SharedBudgetAnchor {
        if let Some(clock) = self.test_clock.as_ref() {
            return SharedBudgetAnchor::Manual {
                clock: Arc::clone(clock),
                started_at: clock.now(),
            };
        }
        SharedBudgetAnchor::Instant(std::time::Instant::now())
    }

    #[cfg(not(test))]
    fn start_anchor(&self) -> SharedBudgetAnchor {
        let _ = &self.inner;
        SharedBudgetAnchor::Instant(std::time::Instant::now())
    }

    #[cfg(test)]
    fn with_test_clock(mut self, clock: Arc<symbiote_runtime::ManualClock>) -> Self {
        self.test_clock = Some(clock);
        self
    }

    #[cfg(test)]
    fn set_after_pre_lock_signal(&self, tx: mpsc::SyncSender<()>) {
        if let Ok(mut slot) = self.after_pre_lock_tx.lock() {
            *slot = Some(tx);
        }
    }

    #[cfg(test)]
    fn notify_after_pre_lock(&self) {
        if let Ok(mut slot) = self.after_pre_lock_tx.lock()
            && let Some(tx) = slot.take()
        {
            let _ = tx.send(());
        }
    }
}

impl<R: ProcessRunner> SharedProcessRunner<R> {
    fn run_locked_stop_handle(
        &self,
        spec: &CommandSpec,
        env_policy: Option<&ChildEnvPolicy>,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        if cancelled.is_some_and(|flag| flag.load(AtomicOrdering::Acquire)) {
            return Ok(None);
        }
        let anchor = self.start_anchor();
        #[cfg(test)]
        self.notify_after_pre_lock();
        let mut guard = self.inner.lock().map_err(|_| {
            ProcessFailure::from_error(ProcessError::IoFailed(
                "shared process runner lock poisoned".to_owned(),
            ))
        })?;
        if cancelled.is_some_and(|flag| flag.load(AtomicOrdering::Acquire)) {
            return Ok(None);
        }
        match shortest_cli_limit(timeout, self.max_timeout, budget_ms) {
            Some((limit, limit_ms)) => {
                let remaining_ms = anchor.remaining_ms(limit_ms);
                if remaining_ms == 0 {
                    return Err(ProcessFailure::from_error(ProcessError::TimedOut {
                        timeout: limit,
                    }));
                }
                dispatch_runner_with_optional_env_policy(
                    &mut *guard,
                    spec,
                    env_policy,
                    Some(limit),
                    Some(remaining_ms),
                    cancelled,
                )
            }
            None => dispatch_runner_with_optional_env_policy(
                &mut *guard,
                spec,
                env_policy,
                None,
                None,
                cancelled,
            ),
        }
    }

    fn run_locked_output(
        &self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<ProcessOutput, ProcessError> {
        let anchor = self.start_anchor();
        #[cfg(test)]
        self.notify_after_pre_lock();
        let mut guard = self.inner.lock().map_err(|_| {
            ProcessError::IoFailed("shared process runner lock poisoned".to_owned())
        })?;
        match shortest_cli_limit(timeout, self.max_timeout, budget_ms) {
            Some((limit, limit_ms)) => {
                let remaining_ms = anchor.remaining_ms(limit_ms);
                if remaining_ms == 0 {
                    return Err(ProcessError::TimedOut { timeout: limit });
                }
                guard.run_with_budget(spec, limit, remaining_ms)
            }
            None => guard.run(spec),
        }
    }
}

impl<R> Clone for SharedProcessRunner<R> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            max_timeout: self.max_timeout,
            #[cfg(test)]
            test_clock: self.test_clock.as_ref().map(Arc::clone),
            #[cfg(test)]
            after_pre_lock_tx: Arc::clone(&self.after_pre_lock_tx),
        }
    }
}

impl<R: ProcessRunner> ProcessRunner for SharedProcessRunner<R> {
    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        self.max_timeout
    }

    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.run_locked_output(spec, None, None)
    }

    fn run_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<ProcessOutput, ProcessError> {
        self.run_locked_output(spec, Some(timeout), None)
    }

    fn run_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<ProcessOutput, ProcessError> {
        self.run_locked_output(spec, Some(timeout), Some(budget_ms))
    }

    fn run_cancellable(
        &mut self,
        spec: &CommandSpec,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.run_with_stop_handle(spec, None, None, Some(cancelled))
            .map_err(adopt_failure_stop_handle)
    }

    fn run_cancellable_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.run_with_stop_handle(spec, Some(timeout), None, Some(cancelled))
            .map_err(adopt_failure_stop_handle)
    }

    fn run_cancellable_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.run_with_stop_handle(spec, Some(timeout), Some(budget_ms), Some(cancelled))
            .map_err(adopt_failure_stop_handle)
    }

    fn run_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.run_locked_stop_handle(spec, None, timeout, budget_ms, cancelled)
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.run_locked_stop_handle(spec, Some(env_policy), timeout, budget_ms, cancelled)
    }
}

#[cfg(test)]
mod tests {
    use core::str::FromStr;
    use std::collections::BTreeSet;
    use std::sync::{Arc, Barrier, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use symbiote_runtime::{ClockPort, ManualClock, MonotonicInstant};

    use crate::env_policy::{ChildEnvPolicy, OperationalEnvVarName, SecretEnvVarName};

    use super::{
        ChildOutputStream, ChildStdinStream, CliTimeoutSecs, CommandArgs, CommandSpec,
        CommandStdin, ConfirmedTermination, ContainmentTier, DEFAULT_CLI_TIMEOUT_SECS, ExitCode,
        FailedProcessExit, FakeProcessRunner, GroupKillOutcome, GroupProbeStatus, LeaderPollStatus,
        MAX_CLI_TIMEOUT_SECS, MAX_COMMAND_ARGS, MAX_COMMAND_STDIN_BYTES, MAX_PROCESS_OUTPUT_BYTES,
        ManagedChildPort, NonZeroExitCode, OsProcessControl, ProcessControlPort, ProcessError,
        ProcessExit, ProcessOutput, ProcessRunner, ProcessSpawner, ProcessStopStatus, ProgramName,
        SessionEscapeStatus, SpawnedProcess, StdProcessRunner, StdinDeliveryState,
        TerminationProofBasis, ThreadedProcessSpawner, WorkingDir,
    };

    fn poll_until_done<H: SpawnedProcess>(
        handle: &mut H,
        timeout: Duration,
    ) -> Result<ProcessOutput, ProcessError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(output) = handle.try_wait()? {
                return Ok(output);
            }
            if Instant::now() >= deadline {
                return Err(ProcessError::IoFailed(
                    "timed out waiting for spawned process".to_owned(),
                ));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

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
        fn enforces_byte_cap_and_redacts_debug_and_display() {
            let empty = CommandStdin::empty();
            assert!(empty.is_empty());
            assert_eq!(CommandStdin::default(), empty);
            assert_eq!(format!("{empty:?}"), "CommandStdin(<redacted 0 bytes>)");
            assert_eq!(empty.to_string(), "<redacted 0 bytes>");

            let secret = "header = \"Authorization: Bearer sk-secret-token-999\"";
            let valid = CommandStdin::from_str(secret);
            assert_eq!(valid.as_ref().map(CommandStdin::as_str), Ok(secret));
            if let Ok(stdin) = &valid {
                let debug = format!("{stdin:?}");
                let display = stdin.to_string();
                assert_eq!(debug, format!("CommandStdin(<redacted {} bytes>)", secret.len()));
                assert_eq!(display, format!("<redacted {} bytes>", secret.len()));
                assert!(!debug.contains("sk-secret-token-999"));
                assert!(!display.contains("sk-secret-token-999"));
                let spec = CommandSpec {
                    program: ProgramName::CURL,
                    args: CommandArgs::empty(),
                    stdin: stdin.clone(),
                    working_dir: None,
                };
                let spec_debug = format!("{spec:?}");
                assert!(spec_debug.contains("<redacted"));
                assert!(!spec_debug.contains("sk-secret-token-999"));
                if let Ok(inner) = super::super::ValidCommandStdin::try_new(secret.to_owned()) {
                    let inner_debug = format!("{inner:?}");
                    assert_eq!(
                        inner_debug,
                        format!("ValidCommandStdin(<redacted {} bytes>)", secret.len())
                    );
                    assert!(!inner_debug.contains("sk-secret-token-999"));
                }
            }

            let too_big = CommandStdin::try_new("a".repeat(MAX_COMMAND_STDIN_BYTES + 1));
            assert!(too_big.as_ref().is_err_and(|e| !e.to_string().is_empty()));
            if let Err(err) = too_big {
                let dyn_err: &dyn core::error::Error = &err;
                assert_eq!(dyn_err.to_string(), err.to_string());
            }
        }

        mod from_owned_prompt {
            use super::*;

            #[test]
            fn converts_owned_prompt_infallibly_and_preserves_contents() {
                let prompt = crate::provider::PromptText::try_new("bounded prompt".to_owned());
                assert!(prompt.is_ok());
                if let Ok(prompt) = prompt {
                    let stdin = CommandStdin::from_owned_prompt(prompt);
                    assert_eq!(stdin.as_str(), "bounded prompt");
                }
            }
        }

        mod from_prompt {
            use super::*;

            #[test]
            fn converts_borrowed_prompt_infallibly_and_matches_from_impls() {
                let prompt = crate::provider::PromptText::try_new("borrowed prompt".to_owned());
                assert!(prompt.is_ok());
                if let Ok(prompt) = prompt {
                    let from_ref = CommandStdin::from_prompt(&prompt);
                    let via_from_ref = CommandStdin::from(&prompt);
                    let via_from_owned = CommandStdin::from(prompt);
                    assert_eq!(from_ref.as_str(), "borrowed prompt");
                    assert_eq!(via_from_ref, from_ref);
                    assert_eq!(via_from_owned, from_ref);
                }
            }
        }
    }

    mod process_exit {
        use super::*;

        #[test]
        fn distinguishes_success_nonzero_exit_and_signal_termination() {
            assert!(ProcessExit::SUCCESS.is_success());
            assert_eq!(ProcessExit::SUCCESS.exit_code(), Some(ExitCode::SUCCESS));
            assert_eq!(ProcessExit::SUCCESS.into_failed(), None);
            assert_eq!(ProcessExit::SUCCESS.to_string(), "exit code 0");

            assert!(NonZeroExitCode::try_new(0).is_err());
            if let Err(err) = NonZeroExitCode::try_new(0) {
                let dyn_err: &dyn core::error::Error = &err;
                assert_eq!(dyn_err.to_string(), err.to_string());
                assert_ne!(err.to_string(), "");
            }
            let nz7 = NonZeroExitCode::const_new::<7>();
            assert_eq!(nz7.as_u8(), 7);
            assert_eq!(nz7.as_non_zero().get(), 7);
            assert_eq!(nz7.to_string(), "7");
            assert_eq!(NonZeroExitCode::try_new(7), Ok(nz7));
            assert_eq!(NonZeroExitCode::from(nz7.as_non_zero()), nz7);
            assert_eq!(ExitCode::from(nz7), ExitCode::const_new::<7>());
            assert_eq!(ExitCode::from(7u8), ExitCode::const_new::<7>());
            assert_eq!(ExitCode::const_new::<7>().to_string(), "7");

            let failed = ProcessExit::Exited(ExitCode::const_new::<7>());
            assert!(!failed.is_success());
            assert_eq!(failed.exit_code().map(ExitCode::as_u8), Some(7));
            assert_eq!(failed.to_string(), "exit code 7");
            let failed_exit = FailedProcessExit::Exited(nz7);
            assert_eq!(failed.into_failed(), Some(failed_exit));
            assert_eq!(failed_exit.exit_code(), Some(nz7));
            assert_eq!(failed_exit.into_process_exit(), failed);
            assert_eq!(failed_exit.to_string(), "exit code 7");

            assert!(!ProcessExit::Signaled.is_success());
            assert_eq!(ProcessExit::Signaled.exit_code(), None);
            assert_eq!(ProcessExit::Signaled.into_failed(), Some(FailedProcessExit::Signaled));
            assert_eq!(FailedProcessExit::Signaled.exit_code(), None);
            assert_eq!(FailedProcessExit::Signaled.into_process_exit(), ProcessExit::Signaled);
            assert_eq!(FailedProcessExit::Signaled.to_string(), "terminated by signal");
            assert_eq!(ProcessExit::Signaled.to_string(), "terminated by signal");
        }
    }

    mod stdin_delivery_state {
        use verin::ClosedSet as _;

        use super::*;

        #[test]
        fn partitions_closed_states_and_round_trips_wire_values() {
            assert_eq!(StdinDeliveryState::default(), StdinDeliveryState::NotProvided);
            assert_eq!(
                StdinDeliveryState::members(),
                &[
                    StdinDeliveryState::NotProvided,
                    StdinDeliveryState::Delivered,
                    StdinDeliveryState::ChildExitedEarly,
                ]
            );
            assert!(StdinDeliveryState::NotProvided.is_complete());
            assert!(!StdinDeliveryState::NotProvided.was_interrupted_by_early_exit());
            assert!(!StdinDeliveryState::NotProvided.had_payload());

            assert!(StdinDeliveryState::Delivered.is_complete());
            assert!(!StdinDeliveryState::Delivered.was_interrupted_by_early_exit());
            assert!(StdinDeliveryState::Delivered.had_payload());

            assert!(!StdinDeliveryState::ChildExitedEarly.is_complete());
            assert!(StdinDeliveryState::ChildExitedEarly.was_interrupted_by_early_exit());
            assert!(StdinDeliveryState::ChildExitedEarly.had_payload());

            for (idx, &state) in StdinDeliveryState::members().iter().enumerate() {
                assert_eq!(state.index(), idx);
                assert_eq!(StdinDeliveryState::parse(state.as_str()), Ok(state));
                let encoded = serde_json::to_string(&state).ok();
                assert_eq!(
                    encoded
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<StdinDeliveryState>(s).ok()),
                    Some(state)
                );
            }
            assert!(schemars::schema_for!(StdinDeliveryState).as_object().is_some());
        }
    }

    mod containment_tier {
        use verin::ClosedSet as _;

        use super::*;

        mod guarantees_full_tree_containment {
            use super::*;

            #[test]
            fn returns_true_only_for_full_containment_and_round_trips_wire_values() {
                assert_eq!(ContainmentTier::COUNT, 2);
                assert_eq!(
                    ContainmentTier::members(),
                    &[ContainmentTier::FullContainment, ContainmentTier::ProcessGroupOnly]
                );
                assert_eq!(ContainmentTier::default(), ContainmentTier::ProcessGroupOnly);
                assert!(ContainmentTier::FullContainment.guarantees_full_tree_containment());
                assert!(!ContainmentTier::ProcessGroupOnly.guarantees_full_tree_containment());

                for (idx, &tier) in ContainmentTier::members().iter().enumerate() {
                    assert_eq!(tier.index(), idx);
                    assert_eq!(ContainmentTier::parse(tier.as_str()), Ok(tier));
                    let encoded = serde_json::to_string(&tier).ok();
                    assert_eq!(
                        encoded
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<ContainmentTier>(s).ok()),
                        Some(tier)
                    );
                }
                assert!(schemars::schema_for!(ContainmentTier).as_object().is_some());
            }
        }

        mod is_process_group_only {
            use super::*;

            #[test]
            fn returns_true_only_for_process_group_only() {
                assert!(!ContainmentTier::FullContainment.is_process_group_only());
                assert!(ContainmentTier::ProcessGroupOnly.is_process_group_only());
            }
        }

        mod permits_escape_status {
            use super::*;

            #[test]
            fn forbids_contained_under_process_group_only_and_requires_it_for_full() {
                assert!(
                    ContainmentTier::FullContainment
                        .permits_escape_status(SessionEscapeStatus::Contained)
                );
                assert!(
                    !ContainmentTier::FullContainment
                        .permits_escape_status(SessionEscapeStatus::UnverifiedProcessGroupOnly)
                );
                assert!(
                    !ContainmentTier::FullContainment
                        .permits_escape_status(SessionEscapeStatus::EscapeDetected)
                );

                assert!(
                    !ContainmentTier::ProcessGroupOnly
                        .permits_escape_status(SessionEscapeStatus::Contained)
                );
                assert!(
                    ContainmentTier::ProcessGroupOnly
                        .permits_escape_status(SessionEscapeStatus::UnverifiedProcessGroupOnly)
                );
                assert!(
                    ContainmentTier::ProcessGroupOnly
                        .permits_escape_status(SessionEscapeStatus::EscapeDetected)
                );
            }
        }

        mod resolve_escape_status {
            use super::*;

            #[test]
            fn fails_closed_across_every_tier_and_escape_combination() {
                assert_eq!(
                    ContainmentTier::FullContainment
                        .resolve_escape_status(SessionEscapeStatus::Contained),
                    (ContainmentTier::FullContainment, SessionEscapeStatus::Contained)
                );
                assert_eq!(
                    ContainmentTier::FullContainment
                        .resolve_escape_status(SessionEscapeStatus::UnverifiedProcessGroupOnly),
                    (
                        ContainmentTier::ProcessGroupOnly,
                        SessionEscapeStatus::UnverifiedProcessGroupOnly,
                    )
                );
                assert_eq!(
                    ContainmentTier::FullContainment
                        .resolve_escape_status(SessionEscapeStatus::EscapeDetected),
                    (ContainmentTier::ProcessGroupOnly, SessionEscapeStatus::EscapeDetected)
                );
                assert_eq!(
                    ContainmentTier::ProcessGroupOnly
                        .resolve_escape_status(SessionEscapeStatus::Contained),
                    (
                        ContainmentTier::ProcessGroupOnly,
                        SessionEscapeStatus::UnverifiedProcessGroupOnly,
                    )
                );
                assert_eq!(
                    ContainmentTier::ProcessGroupOnly
                        .resolve_escape_status(SessionEscapeStatus::UnverifiedProcessGroupOnly),
                    (
                        ContainmentTier::ProcessGroupOnly,
                        SessionEscapeStatus::UnverifiedProcessGroupOnly,
                    )
                );
                assert_eq!(
                    ContainmentTier::ProcessGroupOnly
                        .resolve_escape_status(SessionEscapeStatus::EscapeDetected),
                    (ContainmentTier::ProcessGroupOnly, SessionEscapeStatus::EscapeDetected)
                );
            }
        }
    }

    mod session_escape_status {
        use verin::ClosedSet as _;

        use super::*;

        mod is_contained {
            use super::*;

            #[test]
            fn returns_true_only_for_contained_and_round_trips_wire_values() {
                assert_eq!(SessionEscapeStatus::COUNT, 3);
                assert_eq!(
                    SessionEscapeStatus::members(),
                    &[
                        SessionEscapeStatus::Contained,
                        SessionEscapeStatus::UnverifiedProcessGroupOnly,
                        SessionEscapeStatus::EscapeDetected,
                    ]
                );
                assert_eq!(
                    SessionEscapeStatus::default(),
                    SessionEscapeStatus::UnverifiedProcessGroupOnly
                );
                assert!(SessionEscapeStatus::Contained.is_contained());
                assert!(!SessionEscapeStatus::UnverifiedProcessGroupOnly.is_contained());
                assert!(!SessionEscapeStatus::EscapeDetected.is_contained());

                for (idx, &status) in SessionEscapeStatus::members().iter().enumerate() {
                    assert_eq!(status.index(), idx);
                    assert_eq!(SessionEscapeStatus::parse(status.as_str()), Ok(status));
                    let encoded = serde_json::to_string(&status).ok();
                    assert_eq!(
                        encoded
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<SessionEscapeStatus>(s).ok()),
                        Some(status)
                    );
                }
                assert!(schemars::schema_for!(SessionEscapeStatus).as_object().is_some());
            }
        }

        mod is_unverified {
            use super::*;

            #[test]
            fn returns_true_only_for_unverified_process_group_only() {
                assert!(!SessionEscapeStatus::Contained.is_unverified());
                assert!(SessionEscapeStatus::UnverifiedProcessGroupOnly.is_unverified());
                assert!(!SessionEscapeStatus::EscapeDetected.is_unverified());
            }
        }

        mod is_escape_detected {
            use super::*;

            #[test]
            fn returns_true_only_for_escape_detected() {
                assert!(!SessionEscapeStatus::Contained.is_escape_detected());
                assert!(!SessionEscapeStatus::UnverifiedProcessGroupOnly.is_escape_detected());
                assert!(SessionEscapeStatus::EscapeDetected.is_escape_detected());
            }
        }
    }

    mod termination_proof_basis {
        use verin::ClosedSet as _;

        use super::*;

        #[test]
        fn classifies_os_group_proofs_and_round_trips_wire_values() {
            assert_eq!(
                TerminationProofBasis::members(),
                &[
                    TerminationProofBasis::CgroupV2Empty,
                    TerminationProofBasis::LeaderAndGroupReaped,
                    TerminationProofBasis::LeaderReapedGroupAbsent,
                    TerminationProofBasis::ThreadedWorkerExited,
                    TerminationProofBasis::OutputReaped,
                ]
            );
            assert!(TerminationProofBasis::CgroupV2Empty.is_os_group_proof());
            assert!(TerminationProofBasis::CgroupV2Empty.is_full_tree_containment_proof());
            assert!(TerminationProofBasis::LeaderAndGroupReaped.is_os_group_proof());
            assert!(!TerminationProofBasis::LeaderAndGroupReaped.is_full_tree_containment_proof());
            assert!(TerminationProofBasis::LeaderReapedGroupAbsent.is_os_group_proof());
            assert!(
                !TerminationProofBasis::LeaderReapedGroupAbsent.is_full_tree_containment_proof()
            );
            assert!(!TerminationProofBasis::ThreadedWorkerExited.is_os_group_proof());
            assert!(!TerminationProofBasis::ThreadedWorkerExited.is_full_tree_containment_proof());
            assert!(!TerminationProofBasis::OutputReaped.is_os_group_proof());
            assert!(!TerminationProofBasis::OutputReaped.is_full_tree_containment_proof());

            for (idx, &basis) in TerminationProofBasis::members().iter().enumerate() {
                assert_eq!(basis.index(), idx);
                assert_eq!(TerminationProofBasis::parse(basis.as_str()), Ok(basis));
                let encoded = serde_json::to_string(&basis).ok();
                assert_eq!(
                    encoded
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<TerminationProofBasis>(s).ok()),
                    Some(basis)
                );
            }
            assert!(schemars::schema_for!(TerminationProofBasis).as_object().is_some());
        }
    }

    mod confirmed_termination {
        use super::*;

        #[test]
        fn preserves_proof_basis_containment_tier_and_escape_status() {
            let cgroup = ConfirmedTermination::from_cgroup_v2_reaped();
            assert_eq!(cgroup.basis(), TerminationProofBasis::CgroupV2Empty);
            assert!(cgroup.is_os_group_confirmed());
            assert_eq!(cgroup.containment_tier(), ContainmentTier::FullContainment);
            assert_eq!(cgroup.escape_status(), SessionEscapeStatus::Contained);
            assert!(cgroup.guarantees_full_tree_containment());

            let cgroup_via_group = ConfirmedTermination::from_reaped_group(
                ContainmentTier::FullContainment,
                SessionEscapeStatus::Contained,
            );
            assert_eq!(cgroup_via_group, cgroup);

            let group = ConfirmedTermination::from_reaped_group(
                ContainmentTier::ProcessGroupOnly,
                SessionEscapeStatus::UnverifiedProcessGroupOnly,
            );
            assert_eq!(group.basis(), TerminationProofBasis::LeaderAndGroupReaped);
            assert!(group.is_os_group_confirmed());
            assert_eq!(group.containment_tier(), ContainmentTier::ProcessGroupOnly);
            assert_eq!(group.escape_status(), SessionEscapeStatus::UnverifiedProcessGroupOnly);
            assert!(!group.guarantees_full_tree_containment());

            // ProcessGroupOnly can never claim Contained; it fails closed.
            let clamped = ConfirmedTermination::from_reaped_group(
                ContainmentTier::ProcessGroupOnly,
                SessionEscapeStatus::Contained,
            );
            assert_eq!(clamped, group);

            let escaped = ConfirmedTermination::from_reaped_group(
                ContainmentTier::ProcessGroupOnly,
                SessionEscapeStatus::EscapeDetected,
            );
            assert_eq!(escaped.basis(), TerminationProofBasis::LeaderAndGroupReaped);
            assert_eq!(escaped.containment_tier(), ContainmentTier::ProcessGroupOnly);
            assert_eq!(escaped.escape_status(), SessionEscapeStatus::EscapeDetected);
            assert!(!escaped.guarantees_full_tree_containment());

            let absent = ConfirmedTermination::from_reaped_group_absent(
                ContainmentTier::ProcessGroupOnly,
                SessionEscapeStatus::UnverifiedProcessGroupOnly,
            );
            assert_eq!(absent.basis(), TerminationProofBasis::LeaderReapedGroupAbsent);
            assert!(absent.is_os_group_confirmed());
            assert_eq!(absent.containment_tier(), ContainmentTier::ProcessGroupOnly);
            assert_eq!(absent.escape_status(), SessionEscapeStatus::UnverifiedProcessGroupOnly);

            let threaded = ConfirmedTermination::from_threaded_worker_exit();
            assert_eq!(threaded.basis(), TerminationProofBasis::ThreadedWorkerExited);
            assert!(!threaded.is_os_group_confirmed());
            assert_eq!(threaded.containment_tier(), ContainmentTier::ProcessGroupOnly);
            assert_eq!(threaded.escape_status(), SessionEscapeStatus::UnverifiedProcessGroupOnly);

            let output_pg =
                ConfirmedTermination::from_output_reaped(ContainmentTier::ProcessGroupOnly);
            assert_eq!(output_pg.basis(), TerminationProofBasis::OutputReaped);
            assert!(!output_pg.is_os_group_confirmed());
            assert_eq!(output_pg.containment_tier(), ContainmentTier::ProcessGroupOnly);
            assert_eq!(output_pg.escape_status(), SessionEscapeStatus::UnverifiedProcessGroupOnly);

            let output_full =
                ConfirmedTermination::from_output_reaped(ContainmentTier::FullContainment);
            assert_eq!(output_full.basis(), TerminationProofBasis::OutputReaped);
            assert!(!output_full.is_os_group_confirmed());
            assert_eq!(output_full.containment_tier(), ContainmentTier::FullContainment);
            assert_eq!(output_full.escape_status(), SessionEscapeStatus::Contained);
        }
    }

    mod process_output {
        use super::*;

        #[test]
        fn defaults_stdin_delivery_and_containment_tier_and_allows_explicit_override() {
            let base = ProcessOutput::new(ProcessExit::SUCCESS, "out", "err");
            assert_eq!(base.exit, ProcessExit::SUCCESS);
            assert_eq!(base.stdout, "out");
            assert_eq!(base.stderr, "err");
            assert_eq!(base.stdin_delivery, StdinDeliveryState::NotProvided);
            assert_eq!(base.containment_tier, ContainmentTier::ProcessGroupOnly);

            let early = base
                .with_stdin_delivery(StdinDeliveryState::ChildExitedEarly)
                .with_containment_tier(ContainmentTier::FullContainment);
            assert_eq!(early.stdin_delivery, StdinDeliveryState::ChildExitedEarly);
            assert_eq!(early.containment_tier, ContainmentTier::FullContainment);
        }
    }

    mod process_stop_status {
        use super::*;

        #[test]
        fn exposes_confirmed_witness_and_optional_output_across_all_variants() {
            let out = ProcessOutput::new(ProcessExit::SUCCESS, "ok", "");
            let with_out = ProcessStopStatus::confirmed_with_output(out.clone());
            assert!(with_out.is_confirmed());
            assert_eq!(
                with_out.termination().map(ConfirmedTermination::basis),
                Some(TerminationProofBasis::OutputReaped)
            );
            assert_eq!(
                with_out.termination().map(ConfirmedTermination::containment_tier),
                Some(ContainmentTier::ProcessGroupOnly)
            );
            assert_eq!(with_out.into_output(), Some(out));

            let full_out = ProcessOutput::new(ProcessExit::SUCCESS, "ok", "")
                .with_containment_tier(ContainmentTier::FullContainment);
            let with_full = ProcessStopStatus::confirmed_with_output(full_out);
            assert_eq!(
                with_full.termination().map(ConfirmedTermination::containment_tier),
                Some(ContainmentTier::FullContainment)
            );
            assert_eq!(
                with_full.termination().map(ConfirmedTermination::escape_status),
                Some(SessionEscapeStatus::Contained)
            );

            let witness = ConfirmedTermination::from_reaped_group(
                ContainmentTier::ProcessGroupOnly,
                SessionEscapeStatus::UnverifiedProcessGroupOnly,
            );
            let stopped = ProcessStopStatus::ConfirmedStopped(witness);
            assert!(stopped.is_confirmed());
            assert_eq!(stopped.termination(), Some(witness));
            assert_eq!(stopped.into_output(), None);

            let running = ProcessStopStatus::StillRunning;
            assert!(!running.is_confirmed());
            assert_eq!(running.termination(), None);
            assert_eq!(running.into_output(), None);

            let inconclusive = ProcessStopStatus::Inconclusive;
            assert!(!inconclusive.is_confirmed());
            assert_eq!(inconclusive.termination(), None);
            assert_eq!(inconclusive.into_output(), None);
        }
    }

    mod cli_timeout_secs {
        use core::num::NonZeroU16;

        use super::*;

        #[test]
        fn enforces_domain_bounds_and_default() {
            assert_eq!(CliTimeoutSecs::DEFAULT.as_u16(), DEFAULT_CLI_TIMEOUT_SECS);
            assert_eq!(CliTimeoutSecs::default(), CliTimeoutSecs::DEFAULT);

            let too_big = NonZeroU16::new(MAX_CLI_TIMEOUT_SECS + 1)
                .map(CliTimeoutSecs::try_new)
                .is_some_and(|res| res.is_err());
            assert!(too_big);

            let min = NonZeroU16::new(1).and_then(|nz| CliTimeoutSecs::try_new(nz).ok());
            let max = NonZeroU16::new(MAX_CLI_TIMEOUT_SECS)
                .and_then(|nz| CliTimeoutSecs::try_new(nz).ok());
            assert_eq!(min.map(CliTimeoutSecs::as_millis), Some(1_000));
            assert_eq!(min.map(CliTimeoutSecs::as_duration), Some(Duration::from_secs(1)));
            assert_eq!(max.map(CliTimeoutSecs::as_u16), Some(MAX_CLI_TIMEOUT_SECS));

            let serialized = serde_json::to_string(&CliTimeoutSecs::DEFAULT);
            assert_eq!(serialized.ok().as_deref(), Some("300"));
            let roundtrip: Result<CliTimeoutSecs, _> = serde_json::from_str("45");
            assert_eq!(roundtrip.ok().map(CliTimeoutSecs::as_u16), Some(45));
            let invalid: Result<CliTimeoutSecs, _> = serde_json::from_str("0");
            assert!(invalid.is_err());
            let too_large: Result<CliTimeoutSecs, _> = serde_json::from_str("3601");
            assert!(too_large.is_err());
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
                ProcessError::TimedOut { timeout: CliTimeoutSecs::DEFAULT },
                ProcessError::UnconfirmedTermination("EPERM".to_owned()),
                ProcessError::NoScriptedResponse,
            ];
            for err in variants {
                assert_ne!(err.to_string(), "");
                let dyn_err: &dyn core::error::Error = &err;
                assert_eq!(dyn_err.to_string(), err.to_string());
            }
        }
    }

    mod group_kill_outcome {
        use verin::ClosedSet as _;

        use super::*;

        #[test]
        fn predicates_partition_closed_set_and_round_trip_wire_names() {
            assert_eq!(GroupKillOutcome::COUNT, 3);
            for (idx, &outcome) in GroupKillOutcome::members().iter().enumerate() {
                assert_ne!(outcome.requires_direct_child_kill(), outcome.requires_zombie_probe());
                assert_eq!(outcome.index(), idx);
                assert_eq!(GroupKillOutcome::parse(outcome.as_str()), Ok(outcome));
            }
            assert!(GroupKillOutcome::Signaled.requires_direct_child_kill());
            assert!(GroupKillOutcome::NoSuchProcessGroup.requires_direct_child_kill());
            assert!(GroupKillOutcome::PermissionDenied.requires_zombie_probe());
        }
    }

    mod group_probe_status {
        use verin::ClosedSet as _;

        use super::*;

        #[test]
        fn predicates_separate_confirmed_and_restricted_states() {
            assert_eq!(GroupProbeStatus::COUNT, 3);
            for (idx, &status) in GroupProbeStatus::members().iter().enumerate() {
                assert!(
                    !(status.confirms_no_live_members()
                        && status.requires_post_reap_absence_probe())
                );
                assert_eq!(status.index(), idx);
                assert_eq!(GroupProbeStatus::parse(status.as_str()), Ok(status));
            }
            assert!(GroupProbeStatus::NoLiveMembers.confirms_no_live_members());
            assert!(!GroupProbeStatus::LiveMembersRemain.confirms_no_live_members());
            assert!(GroupProbeStatus::RestrictedVisibility.requires_post_reap_absence_probe());
        }
    }

    mod child_stdin_stream {
        use super::*;

        #[test]
        fn constructs_from_writer_ready_and_pending_states_with_debug() {
            let (tx, rx) = std::sync::mpsc::sync_channel::<std::io::Result<()>>(1);
            let pending = ChildStdinStream::pending(rx);
            assert!(format!("{pending:?}").contains("Pending"));
            drop(tx);

            let ready_ok = ChildStdinStream::ready(Ok(()));
            assert!(format!("{ready_ok:?}").contains("Ready(Ok)"));

            let ready_err = ChildStdinStream::ready(Err(std::io::Error::other("boom")));
            assert!(format!("{ready_err:?}").contains("Ready(Err)"));

            let writer_stream = ChildStdinStream::from_writer(std::io::sink(), b"abc".to_vec());
            assert!(writer_stream.is_ok());
        }
    }

    mod child_output_sender {
        use super::*;

        #[test]
        fn sends_bytes_finish_and_fail_to_paired_stream() {
            let (tx, stream) = ChildOutputStream::paired();
            assert!(tx.send_bytes(b"hello".to_vec()));
            tx.finish();
            let mut slot = stream.into_slot();
            assert_eq!(slot.poll("stdout"), Ok(true));
            assert_eq!(slot.take_bytes(), b"hello");

            let (err_tx, err_stream) = ChildOutputStream::paired();
            err_tx.fail(std::io::Error::other("stream failed"));
            let mut err_slot = err_stream.into_slot();
            assert!(matches!(
                err_slot.poll("stderr"),
                Err(ProcessError::IoFailed(ref detail)) if detail.contains("stream failed")
            ));

            let (dropped_tx, dropped_stream) = ChildOutputStream::paired();
            drop(dropped_stream);
            assert!(!dropped_tx.send_bytes(b"closed".to_vec()));
        }
    }

    mod child_output_stream {
        use super::*;

        #[test]
        fn constructs_ready_error_and_reader_streams_with_debug() {
            let ready = ChildOutputStream::ready(b"ok".to_vec());
            assert!(format!("{ready:?}").contains("buffered_bytes: 2"));

            let err = ChildOutputStream::ready_error("read boom");
            assert!(format!("{err:?}").contains("has_error: true"));

            let reader = ChildOutputStream::from_reader(std::io::Cursor::new(b"cursor".to_vec()));
            assert!(reader.is_ok());
        }
    }

    mod os_process_control {
        use super::*;

        struct DefaultTraitChild;
        impl ManagedChildPort for DefaultTraitChild {
            fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
                Ok(LeaderPollStatus::Running)
            }
            fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
                Ok(None)
            }
            fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
                Ok(GroupKillOutcome::Signaled)
            }
            fn kill_direct_child(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        struct FullTierDefaultChild;
        impl ManagedChildPort for FullTierDefaultChild {
            fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
                Ok(LeaderPollStatus::Running)
            }
            fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
                Ok(None)
            }
            fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
                Ok(GroupKillOutcome::Signaled)
            }
            fn kill_direct_child(&mut self) -> std::io::Result<()> {
                Ok(())
            }
            fn containment_tier(&self) -> ContainmentTier {
                ContainmentTier::FullContainment
            }
        }

        struct DefaultTraitControl;
        impl ProcessControlPort for DefaultTraitControl {
            type Child = DefaultTraitChild;
            fn spawn_child(
                &mut self,
                _spec: &CommandSpec,
                _env_policy: &ChildEnvPolicy,
            ) -> std::io::Result<Self::Child> {
                Ok(DefaultTraitChild)
            }
            fn start_stdin(
                &mut self,
                _child: &mut Self::Child,
                _stdin: &CommandStdin,
            ) -> std::io::Result<Option<ChildStdinStream>> {
                Ok(None)
            }
            fn start_stdout(
                &mut self,
                _child: &mut Self::Child,
            ) -> std::io::Result<Option<ChildOutputStream>> {
                Ok(None)
            }
            fn start_stderr(
                &mut self,
                _child: &mut Self::Child,
            ) -> std::io::Result<Option<ChildOutputStream>> {
                Ok(None)
            }
        }

        #[test]
        fn spawns_child_and_takes_pipes_idempotently() {
            let mut control = OsProcessControl::new();
            assert_eq!(control, OsProcessControl::default());
            assert_eq!(control.cgroup_v2_root(), None);
            assert_eq!(control.containment_tier(), ContainmentTier::ProcessGroupOnly);

            let checked = sample_spec("/bin/sh", &["-c", "printf ok"], "").map(|spec| {
                let mut child = control.spawn_child(&spec, &ChildEnvPolicy::minimal())?;
                assert!(format!("{child:?}").contains("OsManagedChild"));
                assert!(child.adopt_orphan_on_drop());
                assert_eq!(child.containment_tier(), ContainmentTier::ProcessGroupOnly);
                assert_eq!(
                    child.session_escape_status(),
                    SessionEscapeStatus::UnverifiedProcessGroupOnly
                );
                assert!(control.start_stdin(&mut child, &spec.stdin)?.is_none());
                assert!(control.start_stdin(&mut child, &spec.stdin)?.is_none());
                assert!(control.start_stdout(&mut child)?.is_some());
                assert!(control.start_stdout(&mut child)?.is_none());
                assert!(control.start_stderr(&mut child)?.is_some());
                assert!(control.start_stderr(&mut child)?.is_none());
                let clock = ManualClock::new();
                super::super::kill_and_reap(&mut child, &clock);
                assert_eq!(child.probe_reaped_group_absent().ok(), Some(true));
                Ok::<(), std::io::Error>(())
            });
            assert!(matches!(checked, Some(Ok(()))));
        }

        #[test]
        fn default_port_and_child_methods_fail_closed_and_retain_cgroup_root() {
            assert_eq!(DefaultTraitControl.containment_tier(), ContainmentTier::ProcessGroupOnly);

            if let Ok(root) = crate::cgroup::CgroupV2Root::try_new("/sys/fs/cgroup/symbiote-test") {
                let with_root = OsProcessControl::with_cgroup_v2_root(root.clone());
                assert_eq!(with_root.cgroup_v2_root(), Some(&root));
                assert_eq!(with_root.containment_tier(), ContainmentTier::ProcessGroupOnly);
            }

            let mut default_child = DefaultTraitChild;
            assert_eq!(default_child.probe_group_has_only_zombies().ok(), Some(false));
            assert_eq!(
                default_child.probe_group_stopped().ok(),
                Some(GroupProbeStatus::NoLiveMembers)
            );
            assert_eq!(default_child.probe_reaped_group_absent().ok(), Some(true));
            assert!(default_child.adopt_orphan_on_drop());
            assert_eq!(default_child.containment_tier(), ContainmentTier::ProcessGroupOnly);
            assert_eq!(
                default_child.session_escape_status(),
                SessionEscapeStatus::UnverifiedProcessGroupOnly
            );
            assert!(default_child.finalize_containment().is_ok());

            let full_default = FullTierDefaultChild;
            assert_eq!(full_default.containment_tier(), ContainmentTier::FullContainment);
            assert_eq!(full_default.session_escape_status(), SessionEscapeStatus::Contained);
        }
    }

    mod std_process_runner {
        use super::*;

        mod containment_tier {
            use std::collections::VecDeque;

            use super::*;

            struct ContainmentTestChild {
                tier: ContainmentTier,
                escape: SessionEscapeStatus,
                polls: VecDeque<std::io::Result<LeaderPollStatus>>,
                waits: VecDeque<std::io::Result<Option<ProcessExit>>>,
                probes: VecDeque<std::io::Result<GroupProbeStatus>>,
                absent: VecDeque<std::io::Result<bool>>,
                finalize: VecDeque<std::io::Result<()>>,
            }

            impl ManagedChildPort for ContainmentTestChild {
                fn poll_leader_state(&mut self) -> std::io::Result<LeaderPollStatus> {
                    self.polls.pop_front().unwrap_or(Ok(LeaderPollStatus::Running))
                }
                fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
                    self.waits.pop_front().unwrap_or(Ok(Some(ProcessExit::SUCCESS)))
                }
                fn kill_process_group(&mut self) -> std::io::Result<GroupKillOutcome> {
                    Ok(GroupKillOutcome::Signaled)
                }
                fn kill_direct_child(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
                fn probe_group_stopped(&mut self) -> std::io::Result<GroupProbeStatus> {
                    self.probes.pop_front().unwrap_or(Ok(GroupProbeStatus::NoLiveMembers))
                }
                fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
                    self.absent.pop_front().unwrap_or(Ok(true))
                }
                fn adopt_orphan_on_drop(&self) -> bool {
                    false
                }
                fn containment_tier(&self) -> ContainmentTier {
                    self.tier
                }
                fn session_escape_status(&self) -> SessionEscapeStatus {
                    self.escape
                }
                fn finalize_containment(&mut self) -> std::io::Result<()> {
                    self.finalize.pop_front().unwrap_or(Ok(()))
                }
            }

            struct ContainmentTestControl {
                tier: ContainmentTier,
                children: VecDeque<ContainmentTestChild>,
            }

            impl ProcessControlPort for ContainmentTestControl {
                type Child = ContainmentTestChild;

                fn containment_tier(&self) -> ContainmentTier {
                    self.tier
                }

                fn spawn_child(
                    &mut self,
                    _spec: &CommandSpec,
                    _env_policy: &ChildEnvPolicy,
                ) -> std::io::Result<Self::Child> {
                    self.children
                        .pop_front()
                        .ok_or_else(|| std::io::Error::other("no containment test child"))
                }

                fn start_stdin(
                    &mut self,
                    _child: &mut Self::Child,
                    _stdin: &CommandStdin,
                ) -> std::io::Result<Option<ChildStdinStream>> {
                    Ok(None)
                }

                fn start_stdout(
                    &mut self,
                    _child: &mut Self::Child,
                ) -> std::io::Result<Option<ChildOutputStream>> {
                    Ok(Some(ChildOutputStream::ready(b"ok".to_vec())))
                }

                fn start_stderr(
                    &mut self,
                    _child: &mut Self::Child,
                ) -> std::io::Result<Option<ChildOutputStream>> {
                    Ok(Some(ChildOutputStream::ready(Vec::new())))
                }
            }

            #[test]
            fn forwards_process_control_port_containment_tier_and_finalizes_full_containment() {
                let default_runner = StdProcessRunner::new();
                assert_eq!(default_runner.containment_tier(), ContainmentTier::ProcessGroupOnly);

                let Some(spec) = sample_spec("contained-cli", &[], "") else {
                    return;
                };

                let c1 = ContainmentTestChild {
                    tier: ContainmentTier::FullContainment,
                    escape: SessionEscapeStatus::Contained,
                    polls: VecDeque::from([Ok(LeaderPollStatus::Running)]),
                    waits: VecDeque::from([Ok(Some(ProcessExit::Signaled))]),
                    probes: VecDeque::from([Ok(GroupProbeStatus::NoLiveMembers)]),
                    absent: VecDeque::new(),
                    finalize: VecDeque::from([
                        Err(std::io::Error::other("leaf busy 1")),
                        Err(std::io::Error::other("leaf busy 2")),
                        Ok(()),
                    ]),
                };
                let c2 = ContainmentTestChild {
                    tier: ContainmentTier::FullContainment,
                    escape: SessionEscapeStatus::Contained,
                    polls: VecDeque::from([Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))]),
                    waits: VecDeque::new(),
                    probes: VecDeque::new(),
                    absent: VecDeque::new(),
                    finalize: VecDeque::from([Err(std::io::Error::other("cleanup busy")), Ok(())]),
                };
                let control = ContainmentTestControl {
                    tier: ContainmentTier::FullContainment,
                    children: VecDeque::from([c1, c2]),
                };
                let mut runner = StdProcessRunner::with_clock_control_and_timeout(
                    Arc::new(ManualClock::new()),
                    control,
                    CliTimeoutSecs::const_new::<5>(),
                );
                assert_eq!(runner.containment_tier(), ContainmentTier::FullContainment);

                if let Ok(mut h1) = runner.spawn(&spec) {
                    assert!(h1.kill().is_err());
                    assert_eq!(h1.poll_stop_status(), ProcessStopStatus::Inconclusive);
                    assert_eq!(
                        h1.poll_stop_status(),
                        ProcessStopStatus::ConfirmedStopped(
                            ConfirmedTermination::from_cgroup_v2_reaped()
                        )
                    );
                }

                if let Ok(mut h2) = runner.spawn(&spec) {
                    assert!(h2.try_wait().is_err());
                    assert_eq!(
                        h2.try_wait(),
                        Ok(Some(
                            ProcessOutput::new(ProcessExit::SUCCESS, "ok", "")
                                .with_containment_tier(ContainmentTier::FullContainment)
                        ))
                    );
                }
            }

            #[test]
            fn finalizes_restricted_and_post_reap_abort_paths_fail_closed() {
                let Some(spec) = sample_spec("contained-cli", &[], "") else {
                    return;
                };

                let c3 = ContainmentTestChild {
                    tier: ContainmentTier::ProcessGroupOnly,
                    escape: SessionEscapeStatus::EscapeDetected,
                    polls: VecDeque::from([Ok(LeaderPollStatus::Running)]),
                    waits: VecDeque::from([Ok(Some(ProcessExit::Signaled))]),
                    probes: VecDeque::from([Ok(GroupProbeStatus::RestrictedVisibility)]),
                    absent: VecDeque::from([Ok(true), Ok(true), Ok(true)]),
                    finalize: VecDeque::from([
                        Err(std::io::Error::other("absent cleanup busy 1")),
                        Err(std::io::Error::other("absent cleanup busy 2")),
                        Ok(()),
                    ]),
                };
                let c4 = ContainmentTestChild {
                    tier: ContainmentTier::FullContainment,
                    escape: SessionEscapeStatus::Contained,
                    polls: VecDeque::from([Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))]),
                    waits: VecDeque::new(),
                    probes: VecDeque::new(),
                    absent: VecDeque::new(),
                    finalize: VecDeque::from([
                        Err(std::io::Error::other("abort cleanup busy")),
                        Ok(()),
                    ]),
                };
                let c5 = ContainmentTestChild {
                    tier: ContainmentTier::FullContainment,
                    escape: SessionEscapeStatus::Contained,
                    polls: VecDeque::from([Ok(LeaderPollStatus::Running)]),
                    waits: VecDeque::from([
                        Err(std::io::Error::other("transient reap err")),
                        Ok(Some(ProcessExit::Signaled)),
                    ]),
                    probes: VecDeque::from([
                        Ok(GroupProbeStatus::NoLiveMembers),
                        Ok(GroupProbeStatus::NoLiveMembers),
                    ]),
                    absent: VecDeque::new(),
                    finalize: VecDeque::from([
                        Err(std::io::Error::other("busy after group kill")),
                        Ok(()),
                    ]),
                };
                let control = ContainmentTestControl {
                    tier: ContainmentTier::FullContainment,
                    children: VecDeque::from([c3, c4, c5]),
                };
                let mut runner = StdProcessRunner::with_clock_control_and_timeout(
                    Arc::new(ManualClock::new()),
                    control,
                    CliTimeoutSecs::const_new::<5>(),
                );

                if let Ok(mut h3) = runner.spawn(&spec) {
                    assert!(h3.kill().is_err());
                    assert_eq!(h3.poll_stop_status(), ProcessStopStatus::Inconclusive);
                    let status = h3.poll_stop_status();
                    assert_eq!(
                        status.termination().map(ConfirmedTermination::basis),
                        Some(TerminationProofBasis::LeaderReapedGroupAbsent)
                    );
                    assert_eq!(
                        status.termination().map(ConfirmedTermination::escape_status),
                        Some(SessionEscapeStatus::EscapeDetected)
                    );
                }

                if let Ok(mut h4) = runner.spawn(&spec) {
                    assert!(h4.try_wait().is_err());
                    assert_eq!(h4.kill(), Ok(()));
                    assert_eq!(
                        h4.poll_stop_status().termination().map(ConfirmedTermination::basis),
                        Some(TerminationProofBasis::CgroupV2Empty)
                    );
                }

                if let Ok(mut h5) = runner.spawn(&spec) {
                    assert!(h5.kill().is_err());
                    assert!(h5.kill().is_err());
                    assert_eq!(h5.kill(), Ok(()));
                    assert_eq!(
                        h5.poll_stop_status().termination().map(ConfirmedTermination::basis),
                        Some(TerminationProofBasis::CgroupV2Empty)
                    );
                }
            }
        }

        mod new {
            use super::*;

            #[test]
            fn constructs_default_runner() {
                let runner = StdProcessRunner::new();
                assert_eq!(runner, StdProcessRunner::default());
                assert_eq!(runner.timeout(), CliTimeoutSecs::DEFAULT);

                let custom = runner.with_timeout(CliTimeoutSecs::const_new::<15>());
                assert_eq!(custom.timeout(), CliTimeoutSecs::const_new::<15>());

                let manual = StdProcessRunner::with_clock_and_timeout(
                    ManualClock::new(),
                    CliTimeoutSecs::const_new::<5>(),
                );
                assert_eq!(manual.timeout(), CliTimeoutSecs::const_new::<5>());
                assert_eq!(manual.clock().now(), MonotonicInstant::ZERO);
                assert_eq!(manual.env_policy(), &ChildEnvPolicy::minimal());
            }
        }

        mod with_clock_and_control {
            use super::*;

            #[test]
            fn wires_custom_clock_and_control_with_default_timeout() {
                let runner = StdProcessRunner::with_clock_and_control(
                    ManualClock::new(),
                    OsProcessControl::new(),
                );
                assert_eq!(runner.timeout(), CliTimeoutSecs::DEFAULT);
                assert_eq!(runner.clock().now(), MonotonicInstant::ZERO);
                assert_eq!(runner.control(), &OsProcessControl::new());
            }
        }

        mod with_clock_control_and_timeout {
            use super::*;

            #[test]
            fn wires_custom_clock_control_and_explicit_timeout() {
                let timeout = CliTimeoutSecs::const_new::<7>();
                let runner = StdProcessRunner::with_clock_control_and_timeout(
                    ManualClock::new(),
                    OsProcessControl::new(),
                    timeout,
                );
                assert_eq!(runner.timeout(), timeout);
                assert_eq!(runner.control(), &OsProcessControl::new());
            }
        }

        mod control {
            use super::*;

            #[test]
            fn borrows_configured_process_control_port() {
                let runner = StdProcessRunner::new();
                assert_eq!(runner.control(), &OsProcessControl::new());
            }
        }

        mod control_mut {
            use super::*;

            #[test]
            fn mutably_borrows_configured_process_control_port() {
                let mut runner = StdProcessRunner::new();
                let control: &mut OsProcessControl = runner.control_mut();
                assert_eq!(*control, OsProcessControl::new());
            }
        }

        mod with_env_policy {
            use super::*;

            #[test]
            fn updates_default_runner_env_policy() {
                let policy = ChildEnvPolicy::network_proxy_and_ca();
                let runner = StdProcessRunner::new().with_env_policy(policy.clone());
                assert_eq!(runner.env_policy(), &policy);
            }
        }

        mod env_policy {
            use super::*;

            #[test]
            fn defaults_to_minimal_zero_secret_policy() {
                let runner = StdProcessRunner::new();
                assert_eq!(runner.env_policy(), &ChildEnvPolicy::minimal());
                assert!(!runner.env_policy().allows_any_secret());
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
                                    Ok(ProcessOutput::new(
                                        ProcessExit::SUCCESS,
                                        "hello-symbiote".to_owned(),
                                        String::new()
                                    )
                                    .with_stdin_delivery(StdinDeliveryState::Delivered))
                                );
                                assert_eq!(
                                    runner.run(&empty_stdin_spec),
                                    Ok(ProcessOutput::new(
                                        ProcessExit::SUCCESS,
                                        "ok".to_owned(),
                                        String::new()
                                    ))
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
                                    Ok(ProcessOutput::new(
                                        ProcessExit::Exited(ExitCode::const_new::<7>()),
                                        String::new(),
                                        "boom".to_owned()
                                    ))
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

                #[test]
                fn enforces_exact_output_limit_and_broken_pipe_stdin_parity_with_spawn() {
                    let mut runner = StdProcessRunner::new();
                    let big_stdin = "x".repeat(98_304);
                    let setup = sample_spec(
                        "/bin/sh",
                        &[
                            "-c",
                            "cat >/dev/null; dd if=/dev/zero bs=65536 count=64 >&2 2>/dev/null; printf ok",
                        ],
                        &big_stdin,
                    )
                    .zip(sample_spec(
                        "/bin/sh",
                        &[
                            "-c",
                            "cat >/dev/null; dd if=/dev/zero bs=65536 count=64 >&2 2>/dev/null; printf x >&2",
                        ],
                        &big_stdin,
                    ))
                    .zip(sample_spec(
                        "/bin/sh",
                        &[
                            "-c",
                            "cat >/dev/null; dd if=/dev/zero bs=65536 count=64 2>/dev/null; printf x",
                        ],
                        &big_stdin,
                    ))
                    .zip(sample_spec(
                        "/bin/sh",
                        &["-c", "exec 0<&-; printf ok"],
                        &big_stdin,
                    ));

                    let checked =
                        setup.map(|(((exact_spec, stderr_over), stdout_over), closed_stdin)| {
                            let sync_exact = runner.run(&exact_spec);
                            assert!(sync_exact.as_ref().is_ok_and(|o| {
                                o.exit.is_success()
                                    && o.stdout == "ok"
                                    && o.stderr.len() == MAX_PROCESS_OUTPUT_BYTES
                            }));
                            let conc_exact = runner
                                .spawn(&exact_spec)
                                .and_then(|mut h| poll_until_done(&mut h, Duration::from_secs(10)));
                            assert_eq!(conc_exact, sync_exact);

                            for over_spec in [&stderr_over, &stdout_over] {
                                let sync_over = runner.run(over_spec);
                                assert!(matches!(
                                    sync_over,
                                    Err(ProcessError::IoFailed(ref detail))
                                        if detail.contains("byte limit")
                                ));
                                let conc_over = runner.spawn(over_spec).and_then(|mut h| {
                                    poll_until_done(&mut h, Duration::from_secs(10))
                                });
                                assert!(matches!(
                                    conc_over,
                                    Err(ProcessError::IoFailed(ref detail))
                                        if detail.contains("byte limit")
                                ));
                            }

                            let sync_broken = runner.run(&closed_stdin);
                            assert_eq!(
                                sync_broken,
                                Ok(ProcessOutput::new(
                                    ProcessExit::SUCCESS,
                                    "ok".to_owned(),
                                    String::new()
                                )
                                .with_stdin_delivery(StdinDeliveryState::ChildExitedEarly))
                            );
                            let conc_broken = runner
                                .spawn(&closed_stdin)
                                .and_then(|mut h| poll_until_done(&mut h, Duration::from_secs(10)));
                            assert_eq!(conc_broken, sync_broken);

                            // Non-zero exit with BrokenPipe preserves the child's exit code
                            // rather than masking it as a BrokenPipe stream failure.
                            if let Some(nonzero_broken) =
                                sample_spec("/bin/sh", &["-c", "exec 0<&-; exit 7"], &big_stdin)
                            {
                                let out = runner.run(&nonzero_broken);
                                assert_eq!(
                                    out,
                                    Ok(ProcessOutput::new(
                                        ProcessExit::Exited(ExitCode::const_new::<7>()),
                                        String::new(),
                                        String::new()
                                    )
                                    .with_stdin_delivery(StdinDeliveryState::ChildExitedEarly))
                                );
                            }
                        });
                    assert_eq!(checked, Some(()));
                }

                #[test]
                fn clears_parent_secrets_and_forwards_safe_allowlist_in_child_process() {
                    use std::ffi::{OsStr, OsString};
                    use std::process::Command;

                    if std::env::var_os("SYMBIOTE_TEST_ENV_CHILD").is_some() {
                        assert!(std::env::var_os("OPENAI_API_KEY").is_some());
                        assert!(std::env::var_os("OPENRESPONSES_API_KEY").is_some());

                        let mut runner = StdProcessRunner::new();
                        let checked = sample_spec("sh", &["-c", "printenv"], "").map(|spec| {
                            let out = runner.run(&spec);
                            assert!(out.as_ref().is_ok_and(|o| {
                                o.exit.is_success()
                                    && o.stdout.contains("PATH=")
                                    && o.stdout.contains("HOME=")
                                    && !o.stdout.contains("OPENAI_API_KEY")
                                    && !o.stdout.contains("OPENRESPONSES_API_KEY")
                                    && !o.stdout.contains("ANTHROPIC_API_KEY")
                                    && !o.stdout.contains("GEMINI_API_KEY")
                                    && !o.stdout.contains("GITHUB_TOKEN")
                                    && !o.stdout.contains("AWS_SECRET_ACCESS_KEY")
                                    && !o.stdout.contains("sk-parent-secret")
                                    && !o.stdout.contains("sk-openresponses-secret")
                                    && !o.stdout.contains("SYMBIOTE_TEST_ENV_CHILD")
                            }));
                        });
                        assert_eq!(checked, Some(()));
                        return;
                    }

                    // Re-exec this test in a child process whose OS environment carries
                    // provider secrets, proving StdProcessRunner clears them end-to-end.
                    let exe = std::env::current_exe();
                    assert!(exe.is_ok());
                    if let Ok(exe_path) = exe {
                        let status = Command::new(exe_path)
                            .args([
                                "--exact",
                                "runner::tests::std_process_runner::process_runner::run::clears_parent_secrets_and_forwards_safe_allowlist_in_child_process",
                            ])
                            .env("SYMBIOTE_TEST_ENV_CHILD", "1")
                            .env("OPENAI_API_KEY", "sk-parent-secret")
                            .env("OPENRESPONSES_API_KEY", "sk-openresponses-secret")
                            .env("ANTHROPIC_API_KEY", "sk-anthropic-secret")
                            .env("GEMINI_API_KEY", "sk-gemini-secret")
                            .env("GITHUB_TOKEN", "ghp-secret")
                            .env("AWS_SECRET_ACCESS_KEY", "aws-secret")
                            .status();
                        assert!(status.is_ok_and(|s| s.success()));
                    }

                    // Also exercise build_std_command_with_env across every allowlist prefix
                    // and a non-UTF-8 Unix key.
                    let minimal_policy = ChildEnvPolicy::minimal();
                    #[cfg(unix)]
                    {
                        use std::os::unix::ffi::OsStrExt as _;
                        assert!(!super::super::super::super::is_allowed_child_env_key(
                            OsStr::from_bytes(b"\xff"),
                            &minimal_policy,
                        ));
                    }

                    let real_path =
                        std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
                    let synthetic_env: Vec<(OsString, OsString)> = vec![
                        (OsString::from("PATH"), real_path),
                        (OsString::from("HOME"), OsString::from("/tmp/symbiote-test-home")),
                        (OsString::from("LC_ALL"), OsString::from("C")),
                        (OsString::from("XDG_CONFIG_HOME"), OsString::from("/tmp/symbiote-xdg")),
                        (OsString::from("CARGO_HOME"), OsString::from("/tmp/symbiote-cargo")),
                        (OsString::from("RUSTUP_HOME"), OsString::from("/tmp/symbiote-rustup")),
                        (OsString::from("OPENAI_API_KEY"), OsString::from("sk-must-not-leak")),
                        (
                            OsString::from("OPENRESPONSES_API_KEY"),
                            OsString::from("sk-or-must-not-leak"),
                        ),
                    ];
                    let checked = sample_spec("/bin/sh", &["-c", "printenv"], "").map(|spec| {
                        let mut cmd = super::super::super::super::build_std_command_with_env(
                            &spec,
                            &minimal_policy,
                            synthetic_env,
                        );
                        let out = cmd.output();
                        assert!(out.as_ref().is_ok_and(|o| {
                            let text = String::from_utf8_lossy(&o.stdout);
                            o.status.success()
                                && text.contains("PATH=")
                                && text.contains("HOME=/tmp/symbiote-test-home")
                                && text.contains("LC_ALL=C")
                                && text.contains("XDG_CONFIG_HOME=/tmp/symbiote-xdg")
                                && text.contains("CARGO_HOME=/tmp/symbiote-cargo")
                                && text.contains("RUSTUP_HOME=/tmp/symbiote-rustup")
                                && !text.contains("OPENAI_API_KEY")
                                && !text.contains("OPENRESPONSES_API_KEY")
                                && !text.contains("sk-must-not-leak")
                        }));
                    });
                    assert_eq!(checked, Some(()));
                }

                #[test]
                fn strips_unlisted_lc_and_xdg_keys_while_forwarding_explicit_safe_list() {
                    use std::ffi::OsString;

                    let minimal_policy = ChildEnvPolicy::minimal();
                    let real_path =
                        std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
                    let synthetic_env: Vec<(OsString, OsString)> = vec![
                        (OsString::from("PATH"), real_path),
                        (OsString::from("LC_ALL"), OsString::from("C")),
                        (OsString::from("LC_CTYPE"), OsString::from("UTF-8")),
                        (OsString::from("LC_MESSAGES"), OsString::from("C")),
                        (OsString::from("XDG_CONFIG_HOME"), OsString::from("/tmp/symbiote-cfg")),
                        (OsString::from("XDG_CACHE_HOME"), OsString::from("/tmp/symbiote-cache")),
                        (OsString::from("XDG_DATA_HOME"), OsString::from("/tmp/symbiote-data")),
                        (OsString::from("XDG_STATE_HOME"), OsString::from("/tmp/symbiote-state")),
                        (OsString::from("XDG_RUNTIME_DIR"), OsString::from("/tmp/symbiote-rt")),
                        (OsString::from("LC_API_KEY"), OsString::from("sk-lc-must-not-leak")),
                        (OsString::from("XDG_TOKEN"), OsString::from("sk-xdg-must-not-leak")),
                    ];
                    let checked = sample_spec("/bin/sh", &["-c", "printenv"], "").map(|spec| {
                        let mut cmd = super::super::super::super::build_std_command_with_env(
                            &spec,
                            &minimal_policy,
                            synthetic_env,
                        );
                        let out = cmd.output();
                        assert!(out.as_ref().is_ok_and(|o| {
                            let text = String::from_utf8_lossy(&o.stdout);
                            o.status.success()
                                && text.contains("LC_ALL=C")
                                && text.contains("LC_CTYPE=UTF-8")
                                && text.contains("LC_MESSAGES=C")
                                && text.contains("XDG_CONFIG_HOME=/tmp/symbiote-cfg")
                                && text.contains("XDG_CACHE_HOME=/tmp/symbiote-cache")
                                && text.contains("XDG_DATA_HOME=/tmp/symbiote-data")
                                && text.contains("XDG_STATE_HOME=/tmp/symbiote-state")
                                && text.contains("XDG_RUNTIME_DIR=/tmp/symbiote-rt")
                                && !text.contains("LC_API_KEY")
                                && !text.contains("XDG_TOKEN")
                                && !text.contains("sk-lc-must-not-leak")
                                && !text.contains("sk-xdg-must-not-leak")
                        }));
                    });
                    assert_eq!(checked, Some(()));
                }
            }

            mod run_with_env_policy {
                use super::*;

                #[test]
                fn forwards_scoped_proxy_ca_and_declared_secrets_without_leaking_values() {
                    use std::ffi::OsString;

                    const PROXY_CRED_CANARY: &str = "http://svc:PXY_CANARY_9821@proxy.local:8080";
                    const OPENAI_CANARY: &str = "sk-openai-canary-4411";
                    const GEMINI_CANARY: &str = "gm-gemini-canary-7733";
                    const UNDECLARED_CANARY: &str = "aws-undeclared-canary-5509";

                    let real_path =
                        std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
                    let parent_env: Vec<(OsString, OsString)> = vec![
                        (OsString::from("PATH"), real_path),
                        (OsString::from("HTTPS_PROXY"), OsString::from(PROXY_CRED_CANARY)),
                        (OsString::from("https_proxy"), OsString::from(PROXY_CRED_CANARY)),
                        (OsString::from("NO_PROXY"), OsString::from("localhost,127.0.0.1")),
                        (OsString::from("SSL_CERT_FILE"), OsString::from("/etc/ssl/corp.pem")),
                        (OsString::from("CURL_CA_BUNDLE"), OsString::from("/etc/ssl/curl.pem")),
                        (OsString::from("CODEX_HOME"), OsString::from("/tmp/codex-home")),
                        (OsString::from("NODE_EXTRA_CA_CERTS"), OsString::from("/tmp/node-ca.pem")),
                        (OsString::from("OPENAI_API_KEY"), OsString::from(OPENAI_CANARY)),
                        (OsString::from("GEMINI_API_KEY"), OsString::from(GEMINI_CANARY)),
                        (
                            OsString::from("AWS_SECRET_ACCESS_KEY"),
                            OsString::from(UNDECLARED_CANARY),
                        ),
                    ];

                    let checked = sample_spec("/bin/sh", &["-c", "printenv"], "")
                        .zip(OperationalEnvVarName::try_new("NODE_EXTRA_CA_CERTS").ok())
                        .zip(SecretEnvVarName::try_new("OPENAI_API_KEY").ok())
                        .map(|((spec, node_ca), openai_key)| {
                            let proxy_ca = ChildEnvPolicy::network_proxy_and_ca();
                            let out_proxy = super::super::super::super::build_std_command_with_env(
                                &spec,
                                &proxy_ca,
                                parent_env.clone(),
                            )
                            .output();
                            assert!(out_proxy.as_ref().is_ok_and(|o| {
                                let text = String::from_utf8_lossy(&o.stdout);
                                o.status.success()
                                    && text.contains(&format!("HTTPS_PROXY={PROXY_CRED_CANARY}"))
                                    && text.contains(&format!("https_proxy={PROXY_CRED_CANARY}"))
                                    && text.contains("NO_PROXY=localhost,127.0.0.1")
                                    && text.contains("SSL_CERT_FILE=/etc/ssl/corp.pem")
                                    && text.contains("CURL_CA_BUNDLE=/etc/ssl/curl.pem")
                                    && !text.contains("CODEX_HOME")
                                    && !text.contains("OPENAI_API_KEY")
                                    && !text.contains("GEMINI_API_KEY")
                                    && !text.contains("AWS_SECRET_ACCESS_KEY")
                                    && !text.contains(OPENAI_CANARY)
                                    && !text.contains(GEMINI_CANARY)
                                    && !text.contains(UNDECLARED_CANARY)
                            }));

                            let provider_a = ChildEnvPolicy::codex_operational()
                                .try_with_operational_var(node_ca)
                                .and_then(|p| p.try_with_secret_var(openai_key));
                            assert!(provider_a.is_ok());
                            let out_a = provider_a.as_ref().ok().and_then(|policy| {
                                // Debug/Display/CommandSpec must never contain parent secret or proxy values
                                let dbg_policy = format!("{policy:?}");
                                let dbg_spec = format!("{spec:?}");
                                assert!(!dbg_policy.contains(OPENAI_CANARY));
                                assert!(!dbg_policy.contains(PROXY_CRED_CANARY));
                                assert!(!dbg_spec.contains(OPENAI_CANARY));
                                assert!(!dbg_spec.contains(PROXY_CRED_CANARY));

                                super::super::super::super::build_std_command_with_env(
                                    &spec,
                                    policy,
                                    parent_env.clone(),
                                )
                                .output()
                                .ok()
                            });
                            assert!(out_a.as_ref().is_some_and(|o| {
                                let text = String::from_utf8_lossy(&o.stdout);
                                o.status.success()
                                    && text.contains("CODEX_HOME=/tmp/codex-home")
                                    && text.contains("NODE_EXTRA_CA_CERTS=/tmp/node-ca.pem")
                                    && text.contains(&format!("OPENAI_API_KEY={OPENAI_CANARY}"))
                                    && !text.contains("GEMINI_API_KEY")
                                    && !text.contains(GEMINI_CANARY)
                                    && !text.contains(UNDECLARED_CANARY)
                            }));

                            let mut runner = StdProcessRunner::new();
                            let direct = runner.run_with_env_policy(
                                &spec,
                                &proxy_ca,
                                Some(CliTimeoutSecs::const_new::<5>()),
                                None,
                                None,
                            );
                            assert!(direct.as_ref().is_ok_and(|opt| {
                                opt.as_ref().is_some_and(|o| {
                                    o.exit.is_success() && o.stdout.contains("PATH=")
                                })
                            }));
                            assert_eq!(runner.env_policy(), &ChildEnvPolicy::minimal());
                        });
                    assert_eq!(checked, Some(()));
                }
            }
        }

        mod process_spawner {
            use crate::runner::ManagedLifecycle;

            use super::*;

            #[test]
            fn spawns_non_blocking_children_captures_streams_and_kills_running_process() {
                let mut spawner = StdProcessRunner::new();

                let setup = sample_spec("/bin/sh", &["-c", "cat"], "spawn-stdin-payload")
                    .zip(sample_spec("/bin/sh", &["-c", "printf err >&2; exit 9"], ""))
                    .zip(sample_spec("/bin/sh", &["-c", "exec sleep 30"], ""))
                    .zip(sample_spec("symbiote-nonexistent-spawn-999999", &[], ""))
                    .zip(
                        ProgramName::from_str("/bin/sh")
                            .ok()
                            .zip(CommandArgs::try_new(vec!["-c".to_owned(), "pwd".to_owned()]).ok())
                            .zip(
                                WorkingDir::try_new(
                                    std::env::temp_dir().to_string_lossy().into_owned(),
                                )
                                .ok(),
                            ),
                    );

                let checked = setup.map(
                    |(
                        (((echo_spec, fail_spec), sleep_spec), missing_spec),
                        ((sh, pwd_args), dir),
                    )| {
                        let echo_handle = spawner.spawn(&echo_spec);
                        assert!(echo_handle.is_ok());
                        if let Ok(mut handle) = echo_handle {
                            assert!(format!("{handle:?}").contains("active: true"));
                            let out = poll_until_done(&mut handle, Duration::from_secs(5));
                            assert_eq!(
                                out,
                                Ok(ProcessOutput::new(
                                    ProcessExit::SUCCESS,
                                    "spawn-stdin-payload".to_owned(),
                                    String::new()
                                )
                                .with_stdin_delivery(StdinDeliveryState::Delivered))
                            );
                            assert!(format!("{handle:?}").contains("active: false"));
                            assert!(handle.try_wait().is_err());
                            assert_eq!(handle.kill(), Ok(()));
                        }

                        let fail_handle = spawner.spawn(&fail_spec);
                        assert!(fail_handle.is_ok());
                        if let Ok(mut handle) = fail_handle {
                            let out = poll_until_done(&mut handle, Duration::from_secs(5));
                            assert_eq!(
                                out,
                                Ok(ProcessOutput::new(
                                    ProcessExit::Exited(ExitCode::const_new::<9>()),
                                    String::new(),
                                    "err".to_owned()
                                ))
                            );
                        }

                        let dir_spec = CommandSpec {
                            program: sh,
                            args: pwd_args,
                            stdin: CommandStdin::empty(),
                            working_dir: Some(dir),
                        };
                        if let Ok(mut handle) = spawner.spawn(&dir_spec) {
                            let out = poll_until_done(&mut handle, Duration::from_secs(5));
                            assert!(out.is_ok_and(|o| o.exit.is_success() && !o.stdout.is_empty()));
                        }

                        // Real OS child stays non-blocking on try_wait and terminates promptly on kill.
                        let started = Instant::now();
                        let sleep_handle = spawner.spawn(&sleep_spec);
                        assert!(sleep_handle.is_ok());
                        if let Ok(mut handle) = sleep_handle {
                            assert_eq!(handle.try_wait(), Ok(None));
                            assert_eq!(handle.kill(), Ok(()));
                            assert!(started.elapsed() < Duration::from_secs(5));
                            assert!(handle.try_wait().is_err());
                        }

                        // Dropping an active handle reaps the child without hanging.
                        if let Ok(handle) = spawner.spawn(&sleep_spec) {
                            drop(handle);
                        }

                        assert!(matches!(
                            spawner.spawn(&missing_spec),
                            Err(ProcessError::SpawnFailed { ref program, .. })
                                if program == "symbiote-nonexistent-spawn-999999"
                        ));
                    },
                );
                assert_eq!(checked, Some(()));
            }

            mod spawn_with_env_policy {
                use super::*;

                #[test]
                fn spawns_under_scoped_env_policy_without_mutating_default_policy() {
                    let mut spawner = StdProcessRunner::new();
                    let policy = ChildEnvPolicy::network_proxy_and_ca();
                    let checked =
                        sample_spec("/bin/sh", &["-c", "printenv PATH"], "").map(|spec| {
                            let out = spawner
                                .spawn_with_env_policy(
                                    &spec,
                                    &policy,
                                    Some(CliTimeoutSecs::const_new::<5>()),
                                    None,
                                )
                                .ok()
                                .and_then(|mut handle| {
                                    poll_until_done(&mut handle, Duration::from_secs(5)).ok()
                                });
                            assert!(out.as_ref().is_some_and(|o| {
                                o.exit.is_success() && !o.stdout.trim().is_empty()
                            }));
                            assert_eq!(spawner.env_policy(), &ChildEnvPolicy::minimal());
                        });
                    assert_eq!(checked, Some(()));
                }
            }

            #[test]
            fn try_wait_stays_non_blocking_while_grandchild_holds_stdout_open() {
                let mut spawner = StdProcessRunner::new();
                let spec =
                    sample_spec("/bin/sh", &["-c", "(sleep 0.35; printf done) & exit 0"], "");
                let checked = spec.map(|grandchild_spec| {
                    let child_handle = spawner.spawn(&grandchild_spec);
                    assert!(child_handle.is_ok());
                    if let Ok(mut handle) = child_handle {
                        let deadline = Instant::now() + Duration::from_secs(5);
                        let mut max_poll = Duration::ZERO;
                        let mut observed_pending = 0usize;
                        let mut final_output = None;
                        while Instant::now() < deadline {
                            let poll_started = Instant::now();
                            let polled = handle.try_wait();
                            let elapsed = poll_started.elapsed();
                            if elapsed > max_poll {
                                max_poll = elapsed;
                            }
                            match polled {
                                Ok(None) => {
                                    observed_pending += 1;
                                    thread::sleep(Duration::from_millis(10));
                                }
                                Ok(Some(output)) => {
                                    final_output = Some(output);
                                    break;
                                }
                                Err(err) => {
                                    assert_eq!(
                                        Err::<ProcessOutput, _>(err),
                                        Ok(ProcessOutput::new(
                                            ProcessExit::SUCCESS,
                                            String::new(),
                                            String::new()
                                        ))
                                    );
                                    break;
                                }
                            }
                        }
                        assert!(observed_pending >= 5, "expected multiple non-blocking polls");
                        assert!(
                            max_poll < Duration::from_millis(150),
                            "single try_wait blocked for {max_poll:?} while grandchild held stdout"
                        );
                        assert_eq!(
                            final_output,
                            Some(ProcessOutput::new(
                                ProcessExit::SUCCESS,
                                "done".to_owned(),
                                String::new()
                            ))
                        );
                    }

                    // Calling kill() while try_wait() is draining streams after leader exit
                    // succeeds cleanly because the unreaped zombie leader still pins its PGID.
                    let cancel_handle = spawner.spawn(&grandchild_spec);
                    assert!(cancel_handle.is_ok());
                    if let Ok(mut handle) = cancel_handle {
                        thread::sleep(Duration::from_millis(50));
                        assert_eq!(handle.try_wait(), Ok(None));
                        let kill_started = Instant::now();
                        assert_eq!(handle.kill(), Ok(()));
                        assert!(kill_started.elapsed() < Duration::from_millis(250));
                        assert!(handle.try_wait().is_err());
                    }
                });
                assert_eq!(checked, Some(()));
            }

            #[cfg(unix)]
            #[test]
            fn kill_terminates_isolated_process_group_descendants() {
                use std::fs;
                use std::sync::atomic::{AtomicU64, Ordering};
                use std::time::{SystemTime, UNIX_EPOCH};

                static SEQ: AtomicU64 = AtomicU64::new(1);

                let unique = format!(
                    "symbiote-pgid-test-{}-{}-{}",
                    std::process::id(),
                    SEQ.fetch_add(1, Ordering::Relaxed),
                    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos())
                );
                let dir = std::env::temp_dir().join(unique);
                assert!(fs::create_dir(&dir).is_ok());

                let ready_file = dir.join("ready");
                let sentinel_file = dir.join("sentinel");
                let script = format!(
                    "(printf ready > '{}'; sleep 0.35; printf leaked > '{}') & wait",
                    ready_file.display(),
                    sentinel_file.display()
                );

                let mut runner = StdProcessRunner::new();
                let checked = sample_spec("/bin/sh", &["-c", &script], "").map(|spec| {
                    let child_handle = runner.spawn(&spec);
                    assert!(child_handle.is_ok());
                    if let Ok(mut handle) = child_handle {
                        let ready_deadline = Instant::now() + Duration::from_secs(5);
                        while !ready_file.exists() {
                            assert!(
                                Instant::now() < ready_deadline,
                                "timed out waiting for descendant to start"
                            );
                            thread::sleep(Duration::from_millis(5));
                        }
                        assert_eq!(handle.kill(), Ok(()));
                        thread::sleep(Duration::from_millis(500));
                        assert!(
                            !sentinel_file.exists(),
                            "descendant survived process-group kill and wrote sentinel file"
                        );
                    }
                });
                assert_eq!(checked, Some(()));

                // Killing a zombie leader BEFORE try_wait() reaps it still kills living
                // descendants in the pinned process group cleanly.
                let zombie_ready = dir.join("zombie-ready");
                let zombie_sentinel = dir.join("zombie-sentinel");
                let zombie_script = format!(
                    "(printf ready > '{}'; sleep 0.35; printf leaked > '{}') & exit 0",
                    zombie_ready.display(),
                    zombie_sentinel.display()
                );
                if let Some(zombie_spec) = sample_spec("/bin/sh", &["-c", &zombie_script], "")
                    && let Ok(mut zombie_handle) = runner.spawn(&zombie_spec)
                {
                    let ready_deadline = Instant::now() + Duration::from_secs(5);
                    while !zombie_ready.exists() {
                        assert!(
                            Instant::now() < ready_deadline,
                            "timed out waiting for zombie-leader descendant to start"
                        );
                        thread::sleep(Duration::from_millis(5));
                    }
                    // Give the direct shell leader time to become an unreaped zombie.
                    thread::sleep(Duration::from_millis(50));
                    assert_eq!(zombie_handle.kill(), Ok(()));
                    thread::sleep(Duration::from_millis(450));
                    assert!(
                        !zombie_sentinel.exists(),
                        "descendant survived process-group kill on unreaped zombie leader"
                    );
                }

                // Also verify kill_process_group classifies a nonexistent group ID as ESRCH.
                assert_eq!(
                    super::super::super::kill_process_group(999_999_999).ok(),
                    Some(super::super::super::GroupKillOutcome::NoSuchProcessGroup)
                );

                // Killing a child that already exited before try_wait succeeds cleanly once
                // the unreaped zombie leader is reaped with zero living descendants.
                if let Some(done_spec) = sample_spec("/bin/sh", &["-c", "exit 0"], "")
                    && let Ok(mut done_handle) = runner.spawn(&done_spec)
                {
                    thread::sleep(Duration::from_millis(50));
                    assert_eq!(done_handle.kill(), Ok(()));
                }

                drop(fs::remove_file(&zombie_ready));
                drop(fs::remove_file(&zombie_sentinel));
                drop(fs::remove_file(&ready_file));
                drop(fs::remove_file(&sentinel_file));
                drop(fs::remove_dir(&dir));
            }

            #[test]
            fn rejects_child_output_exceeding_max_process_output_bytes() {
                let mut spawner = StdProcessRunner::new();
                // 65 * 64 KiB = 4_259_840 bytes > MAX_PROCESS_OUTPUT_BYTES (4_194_304).
                let spec = sample_spec(
                    "/bin/sh",
                    &["-c", "dd if=/dev/zero bs=65536 count=65 2>/dev/null"],
                    "",
                );
                let checked = spec.map(|overflow_spec| {
                    let child_handle = spawner.spawn(&overflow_spec);
                    assert!(child_handle.is_ok());
                    if let Ok(mut handle) = child_handle {
                        let outcome = poll_until_done(&mut handle, Duration::from_secs(5));
                        assert!(matches!(
                            outcome,
                            Err(ProcessError::IoFailed(ref detail)) if detail.contains("byte limit")
                        ));
                    }
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_running_child_stdout_and_stderr_overflow_while_ignoring_sigpipe() {
                let mut spawner = StdProcessRunner::new();
                let stdout_spec = sample_spec(
                    "/bin/sh",
                    &[
                        "-c",
                        "trap '' PIPE; dd if=/dev/zero bs=65536 count=65 2>/dev/null; exec sleep 30",
                    ],
                    "",
                );
                let stderr_spec = sample_spec(
                    "/bin/sh",
                    &[
                        "-c",
                        "trap '' PIPE; exec 3>&2; dd if=/dev/zero bs=65536 count=65 2>/dev/null >&3; exec 3>&-; exec sleep 30",
                    ],
                    "",
                );
                let checked = stdout_spec.zip(stderr_spec).map(|(out_spec, err_spec)| {
                    for overflow_spec in [out_spec, err_spec] {
                        let started = Instant::now();
                        let child_handle = spawner.spawn(&overflow_spec);
                        assert!(child_handle.is_ok());
                        if let Ok(mut handle) = child_handle {
                            let outcome = poll_until_done(&mut handle, Duration::from_secs(5));
                            assert!(started.elapsed() < Duration::from_secs(5));
                            assert!(matches!(
                                outcome,
                                Err(ProcessError::IoFailed(ref detail)) if detail.contains("byte limit")
                            ));
                            assert!(handle.try_wait().is_err());
                        }
                    }
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn preserves_early_stdout_eof_buffered_before_child_exits() {
                let mut spawner = StdProcessRunner::new();
                let spec = sample_spec(
                    "/bin/sh",
                    &["-c", "printf 'early-eof'; exec 1>&-; sleep 0.15"],
                    "",
                );
                let checked = spec.map(|eof_spec| {
                    let child_handle = spawner.spawn(&eof_spec);
                    assert!(child_handle.is_ok());
                    if let Ok(mut handle) = child_handle {
                        let mut saw_pending = false;
                        let deadline = Instant::now() + Duration::from_secs(5);
                        let mut final_output = None;
                        while Instant::now() < deadline {
                            match handle.try_wait() {
                                Ok(None) => {
                                    saw_pending = true;
                                    thread::sleep(Duration::from_millis(10));
                                }
                                Ok(Some(output)) => {
                                    final_output = Some(output);
                                    break;
                                }
                                Err(err) => {
                                    assert_eq!(
                                        Err::<ProcessOutput, _>(err),
                                        Ok(ProcessOutput::new(
                                            ProcessExit::SUCCESS,
                                            String::new(),
                                            String::new()
                                        ))
                                    );
                                    break;
                                }
                            }
                        }
                        assert!(saw_pending);
                        assert_eq!(
                            final_output,
                            Some(ProcessOutput::new(
                                ProcessExit::SUCCESS,
                                "early-eof".to_owned(),
                                String::new()
                            ))
                        );
                    }
                });
                assert_eq!(checked, Some(()));
            }

            struct FakeManagedChild {
                leader_polls: std::collections::VecDeque<
                    std::io::Result<super::super::super::LeaderPollStatus>,
                >,
                try_wait_outcomes: std::collections::VecDeque<std::io::Result<Option<ProcessExit>>>,
                kill_outcomes: std::collections::VecDeque<std::io::Result<()>>,
                group_checks: std::collections::VecDeque<
                    std::io::Result<super::super::super::GroupProbeStatus>,
                >,
                reaped_group_absent_checks: std::collections::VecDeque<std::io::Result<bool>>,
                reap_calls: Arc<std::sync::atomic::AtomicUsize>,
                kill_calls: Arc<std::sync::atomic::AtomicUsize>,
            }

            impl FakeManagedChild {
                fn new(
                    leader_polls: Vec<std::io::Result<super::super::super::LeaderPollStatus>>,
                    try_wait_outcomes: Vec<std::io::Result<Option<ProcessExit>>>,
                    kill_outcomes: Vec<std::io::Result<()>>,
                    reap_calls: Arc<std::sync::atomic::AtomicUsize>,
                ) -> Self {
                    Self {
                        leader_polls: std::collections::VecDeque::from(leader_polls),
                        try_wait_outcomes: std::collections::VecDeque::from(try_wait_outcomes),
                        kill_outcomes: std::collections::VecDeque::from(kill_outcomes),
                        group_checks: std::collections::VecDeque::new(),
                        reaped_group_absent_checks: std::collections::VecDeque::new(),
                        reap_calls,
                        kill_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    }
                }

                fn with_group_checks(
                    mut self,
                    checks: Vec<std::io::Result<super::super::super::GroupProbeStatus>>,
                ) -> Self {
                    self.group_checks = std::collections::VecDeque::from(checks);
                    self
                }

                fn with_reaped_group_absent_checks(
                    mut self,
                    checks: Vec<std::io::Result<bool>>,
                ) -> Self {
                    self.reaped_group_absent_checks = std::collections::VecDeque::from(checks);
                    self
                }

                fn with_kill_counter(
                    mut self,
                    kill_calls: Arc<std::sync::atomic::AtomicUsize>,
                ) -> Self {
                    self.kill_calls = kill_calls;
                    self
                }
            }

            impl super::super::super::ManagedChildPort for FakeManagedChild {
                fn poll_leader_state(
                    &mut self,
                ) -> std::io::Result<super::super::super::LeaderPollStatus> {
                    self.leader_polls
                        .pop_front()
                        .unwrap_or(Ok(super::super::super::LeaderPollStatus::Running))
                }

                fn try_wait_exit(&mut self) -> std::io::Result<Option<ProcessExit>> {
                    let out = self.try_wait_outcomes.pop_front().unwrap_or(Ok(None));
                    if matches!(out, Ok(Some(_))) {
                        let _ = self.reap_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    }
                    out
                }

                fn kill_process_group(
                    &mut self,
                ) -> std::io::Result<super::super::super::GroupKillOutcome> {
                    Ok(super::super::super::GroupKillOutcome::Signaled)
                }

                fn kill_direct_child(&mut self) -> std::io::Result<()> {
                    let _ = self.kill_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    self.kill_outcomes.pop_front().unwrap_or(Ok(()))
                }

                fn probe_group_stopped(
                    &mut self,
                ) -> std::io::Result<super::super::super::GroupProbeStatus> {
                    self.group_checks
                        .pop_front()
                        .unwrap_or(Ok(super::super::super::GroupProbeStatus::NoLiveMembers))
                }

                fn probe_reaped_group_absent(&mut self) -> std::io::Result<bool> {
                    self.reaped_group_absent_checks.pop_front().unwrap_or(Ok(true))
                }
            }

            #[test]
            fn failed_kill_preserves_running_state_streams_and_skips_wait_until_retry() {
                use std::io;
                use std::sync::atomic::{AtomicUsize, Ordering};

                use super::super::super::{
                    ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
                    POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
                };

                let reap_calls = Arc::new(AtomicUsize::new(0));
                let child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::Running)],
                    vec![Ok(Some(ProcessExit::Signaled))],
                    vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
                    Arc::clone(&reap_calls),
                );
                let mut managed = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        child,
                    )),
                    streams: StreamSlots {
                        stdin: None,
                        stdout: Some(OutputStreamSlot::ready_ok(b"preserved-stdout".to_vec())),
                        stderr: Some(OutputStreamSlot::ready_ok(b"preserved-stderr".to_vec())),
                    },
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };

                assert!(matches!(
                    managed.kill(),
                    Err(ProcessError::IoFailed(ref detail)) if detail.contains("EPERM")
                ));
                assert!(managed.is_active());
                assert!(managed.streams.stdout.is_some());
                assert!(managed.streams.stderr.is_some());
                assert_eq!(reap_calls.load(Ordering::Acquire), 0);
                assert_eq!(managed.try_wait(), Ok(None));

                assert_eq!(managed.kill(), Ok(()));
                assert_eq!(reap_calls.load(Ordering::Acquire), 1);
                assert!(!managed.is_active());
                assert!(managed.streams.stdout.is_none());
                assert!(managed.streams.stderr.is_none());
                assert!(managed.try_wait().is_err());
            }

            #[test]
            fn failed_kill_allows_recovering_natural_exit_and_streams() {
                use std::io;
                use std::sync::atomic::{AtomicUsize, Ordering};

                use super::super::super::{
                    ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
                    POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
                };

                let reap_calls = Arc::new(AtomicUsize::new(0));
                let child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::Running), Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![Ok(Some(ProcessExit::SUCCESS))],
                    vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
                    Arc::clone(&reap_calls),
                );
                let mut managed = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        child,
                    )),
                    streams: StreamSlots {
                        stdin: None,
                        stdout: Some(OutputStreamSlot::ready_ok(b"real-stdout".to_vec())),
                        stderr: Some(OutputStreamSlot::ready_ok(b"real-stderr".to_vec())),
                    },
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };

                assert!(matches!(
                    managed.kill(),
                    Err(ProcessError::IoFailed(ref detail)) if detail.contains("EPERM")
                ));
                assert_eq!(reap_calls.load(Ordering::Acquire), 0);
                assert_eq!(managed.try_wait(), Ok(None));
                assert_eq!(
                    managed.try_wait(),
                    Ok(Some(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        "real-stdout".to_owned(),
                        "real-stderr".to_owned()
                    )))
                );
                assert!(!managed.is_active());
            }

            #[test]
            fn kill_fails_closed_on_invalid_input_and_bounded_reap_without_blocking() {
                use std::io;
                use std::sync::atomic::{AtomicUsize, Ordering};

                use super::super::super::{
                    ActiveChild, ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
                    kill_and_reap,
                };

                // InvalidInput from send_kill MUST NOT bypass error handling or enter blocking wait.
                let reap_calls = Arc::new(AtomicUsize::new(0));
                let child = FakeManagedChild::new(
                    vec![],
                    vec![],
                    vec![Err(io::Error::new(io::ErrorKind::InvalidInput, "missing process group"))],
                    Arc::clone(&reap_calls),
                );
                let mut managed = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        child,
                    )),
                    streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };

                assert!(matches!(
                    managed.kill(),
                    Err(ProcessError::IoFailed(ref detail)) if detail.contains("missing process group")
                ));
                assert_eq!(reap_calls.load(Ordering::Acquire), 0);
                assert!(managed.is_active());

                // Bounded reap returns an error without blocking indefinitely if the child
                // never exits after send_kill succeeds.
                let stuck_clock = Arc::new(ManualClock::new());
                let stuck_reaps = Arc::new(AtomicUsize::new(0));
                let stuck_child =
                    FakeManagedChild::new(vec![], vec![], vec![Ok(())], Arc::clone(&stuck_reaps));
                let mut stuck_managed = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        stuck_child,
                    )),
                    streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                    clock: Arc::clone(&stuck_clock),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert!(matches!(
                    stuck_managed.kill(),
                    Err(ProcessError::IoFailed(ref detail)) if detail.contains("bounded reap window")
                ));
                assert!(stuck_managed.is_active());
                assert_eq!(stuck_reaps.load(Ordering::Acquire), 0);

                let unkillable_reaps = Arc::new(AtomicUsize::new(0));
                let mut unkillable = FakeManagedChild::new(
                    vec![],
                    vec![],
                    vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM"))],
                    Arc::clone(&unkillable_reaps),
                );
                kill_and_reap(&mut unkillable, &ManualClock::new());
                assert_eq!(unkillable_reaps.load(Ordering::Acquire), 0);
            }

            #[test]
            fn macos_eperm_group_parser_requires_zombie_leader_and_zero_living_members() {
                use super::super::super::{
                    GroupProbeStatus, parse_proc_stat_pgid, parse_proc_status_is_waitable_zombie,
                    parse_ps_group_has_only_zombies, parse_ps_group_stop_state,
                    parse_ps_leader_is_zombie, parse_ps_linux_is_waitable_zombie,
                };

                assert_eq!(parse_ps_group_has_only_zombies("42 42 Z\n", 42), Some(true));
                assert_eq!(parse_ps_group_has_only_zombies("42 42 Z+\n43 42 Z\n", 42), Some(true));
                // Living descendant alongside zombie leader MUST NOT confirm empty group.
                assert_eq!(parse_ps_group_has_only_zombies("42 42 Z\n43 42 S\n", 42), Some(false));
                // Living leader alone MUST NOT confirm empty group.
                assert_eq!(parse_ps_group_has_only_zombies("42 42 S\n", 42), Some(false));
                // Empty output or missing leader row fails closed.
                assert_eq!(parse_ps_group_has_only_zombies("", 42), Some(false));
                assert_eq!(parse_ps_group_has_only_zombies("43 42 Z\n", 42), Some(false));
                // Mismatched PGID or malformed rows return None (fail closed).
                assert_eq!(parse_ps_group_has_only_zombies("42 99 Z\n", 42), None);
                assert_eq!(parse_ps_group_has_only_zombies("bad row\n", 42), None);

                assert_eq!(parse_ps_leader_is_zombie("Z+\n"), Some(true));
                assert_eq!(parse_ps_leader_is_zombie("S\n"), Some(false));
                assert_eq!(parse_ps_leader_is_zombie(""), None);

                // Linux /proc/<pid>/status: zombie leader with live subthreads (Threads: 2)
                // MUST NOT report waitable exit (pthread_exit false positive prevention).
                assert_eq!(
                    parse_proc_status_is_waitable_zombie(
                        "Name:\tworker\nState:\tZ (zombie)\nThreads:\t2\n"
                    ),
                    Some(false)
                );
                assert_eq!(
                    parse_proc_status_is_waitable_zombie(
                        "Name:\tworker\nState:\tZ (zombie)\nThreads:\t1\n"
                    ),
                    Some(true)
                );
                assert_eq!(
                    parse_proc_status_is_waitable_zombie(
                        "Name:\tworker\nState:\tX (dead)\nThreads:\t1\n"
                    ),
                    Some(true)
                );
                assert_eq!(
                    parse_proc_status_is_waitable_zombie(
                        "Name:\tworker\nState:\tS (sleeping)\nThreads:\t1\n"
                    ),
                    Some(false)
                );
                assert_eq!(parse_proc_status_is_waitable_zombie("State:\tZ (zombie)\n"), None);
                assert_eq!(
                    parse_proc_status_is_waitable_zombie("State:\tZ (zombie)\nThreads:\t0\n"),
                    None
                );
                assert_eq!(parse_proc_status_is_waitable_zombie("malformed"), None);

                // Linux ps fallback also requires nlwp == 1 alongside Z state.
                assert_eq!(parse_ps_linux_is_waitable_zombie("Z 2\n"), Some(false));
                assert_eq!(parse_ps_linux_is_waitable_zombie("Z+ 1\n"), Some(true));
                assert_eq!(parse_ps_linux_is_waitable_zombie("S 1\n"), Some(false));
                assert_eq!(parse_ps_linux_is_waitable_zombie("Z 0\n"), None);
                assert_eq!(parse_ps_linux_is_waitable_zombie("Z\n"), None);
                assert_eq!(parse_ps_linux_is_waitable_zombie(""), None);

                // Post-kill group member parsers reject live descendants and malformed rows.
                assert_eq!(
                    parse_ps_group_stop_state("42 42 Z\n", 42),
                    Some(GroupProbeStatus::NoLiveMembers)
                );
                assert_eq!(
                    parse_ps_group_stop_state("42 42 Z\n43 42 Z\n", 42),
                    Some(GroupProbeStatus::NoLiveMembers)
                );
                assert_eq!(
                    parse_ps_group_stop_state("42 42 Z\n43 42 S\n", 42),
                    Some(GroupProbeStatus::LiveMembersRemain)
                );
                assert_eq!(parse_ps_group_stop_state("", 42), None);
                assert_eq!(parse_ps_group_stop_state("42 99 Z\n", 42), None);
                assert_eq!(parse_proc_stat_pgid(b"42 (my (cmd)) Z 1 42 42"), Some(42));
                assert_eq!(parse_proc_stat_pgid(b"99 (12345678901234\xc3) S 1 77 77"), Some(77));
                assert_eq!(parse_proc_stat_pgid(b"99 (bad\xff) \xff 1 77"), None);
                assert_eq!(parse_proc_stat_pgid(b"99 (ok)"), None);
                assert_eq!(parse_proc_stat_pgid(b"99 (ok) S"), None);
                assert_eq!(parse_proc_stat_pgid(b"99 (ok) S 1"), None);
                assert_eq!(parse_proc_stat_pgid(b"99 (ok) S 1 nope"), None);
                assert_eq!(parse_proc_stat_pgid(b"malformed"), None);
            }

            #[test]
            fn proc_mountinfo_parser_rejects_restricted_hidepid_mounts() {
                use super::super::super::proc_mountinfo_has_unrestricted_visibility;

                assert!(proc_mountinfo_has_unrestricted_visibility(
                    "24 22 0:21 / /proc rw,nosuid,nodev,noexec,relatime shared:12 - proc proc rw\n"
                ));
                assert!(proc_mountinfo_has_unrestricted_visibility(
                    "24 22 0:21 / /proc rw,relatime - proc proc rw,hidepid=0\n"
                ));
                assert!(proc_mountinfo_has_unrestricted_visibility(
                    "24 22 0:21 / /proc rw,hidepid=off - proc proc rw\n"
                ));
                for restricted in [
                    "hidepid=1",
                    "hidepid=2",
                    "hidepid=4",
                    "hidepid=noaccess",
                    "hidepid=invisible",
                    "hidepid=ptraceable",
                    "hidepid=",
                ] {
                    let super_line =
                        format!("24 22 0:21 / /proc rw,relatime - proc proc rw,{restricted}\n");
                    assert!(!proc_mountinfo_has_unrestricted_visibility(&super_line));
                    let mount_line = format!("24 22 0:21 / /proc rw,{restricted} - proc proc rw\n");
                    assert!(!proc_mountinfo_has_unrestricted_visibility(&mount_line));
                }
                // Stacked overmount takes precedence by parent_id regardless of row order.
                assert!(!proc_mountinfo_has_unrestricted_visibility(
                    "24 22 0:21 / /proc rw - proc proc rw\n\
                     25 24 0:22 / /proc rw - proc proc rw,hidepid=2\n"
                ));
                assert!(!proc_mountinfo_has_unrestricted_visibility(
                    "25 24 0:22 / /proc rw - proc proc rw,hidepid=2\n\
                     24 22 0:21 / /proc rw - proc proc rw\n"
                ));
                assert!(proc_mountinfo_has_unrestricted_visibility(
                    "24 22 0:21 / /proc rw - proc proc rw,hidepid=2\n\
                     25 24 0:22 / /proc rw - proc proc rw,hidepid=0\n"
                ));
                assert!(proc_mountinfo_has_unrestricted_visibility(
                    "25 24 0:22 / /proc rw - proc proc rw,hidepid=0\n\
                     24 22 0:21 / /proc rw - proc proc rw,hidepid=2\n"
                ));
                // Non-proc overmount stacked on /proc fails closed regardless of row order.
                assert!(!proc_mountinfo_has_unrestricted_visibility(
                    "25 24 0:22 / /proc rw - tmpfs tmpfs rw\n\
                     24 22 0:21 / /proc rw - proc proc rw\n"
                ));
                // Ambiguous stacks, duplicate mount IDs, and cycles fail closed.
                assert!(!proc_mountinfo_has_unrestricted_visibility(
                    "24 22 0:21 / /proc rw - proc proc rw\n\
                     25 23 0:22 / /proc rw - proc proc rw\n"
                ));
                assert!(!proc_mountinfo_has_unrestricted_visibility(
                    "24 22 0:21 / /proc rw - proc proc rw\n\
                     24 22 0:22 / /proc rw - proc proc rw\n"
                ));
                assert!(!proc_mountinfo_has_unrestricted_visibility(
                    "24 25 0:21 / /proc rw - proc proc rw\n\
                     25 24 0:22 / /proc rw - proc proc rw\n"
                ));
                assert!(!proc_mountinfo_has_unrestricted_visibility(
                    "25 24 0:22 / /proc rw - proc proc rw\n\
                     24 26 0:21 / /proc rw - proc proc rw\n\
                     26 24 0:23 / /proc rw - proc proc rw\n"
                ));
                assert!(!proc_mountinfo_has_unrestricted_visibility(
                    "25 24 0:22 / /proc rw - proc proc rw\n\
                     24 22 0:21 / /proc rw - proc proc rw\n\
                     30 31 0:23 / /proc rw - proc proc rw\n\
                     31 30 0:24 / /proc rw - proc proc rw\n"
                ));
                // Missing, malformed, or non-proc mounts fail closed.
                assert!(!proc_mountinfo_has_unrestricted_visibility(""));
                assert!(!proc_mountinfo_has_unrestricted_visibility("no-separator\n"));
                assert!(!proc_mountinfo_has_unrestricted_visibility(" - proc proc rw\n"));
                assert!(!proc_mountinfo_has_unrestricted_visibility("24 - proc proc rw\n"));
                assert!(!proc_mountinfo_has_unrestricted_visibility(
                    "24 22 0:21 / - proc proc rw\n"
                ));
                assert!(!proc_mountinfo_has_unrestricted_visibility(
                    "bad 22 0:21 / /proc rw - proc proc rw\n"
                ));
                assert!(!proc_mountinfo_has_unrestricted_visibility(
                    "24 bad 0:21 / /proc rw - proc proc rw\n"
                ));
                assert!(!proc_mountinfo_has_unrestricted_visibility(
                    "24 22 0:21 / /proc - proc proc rw\n"
                ));
                assert!(!proc_mountinfo_has_unrestricted_visibility(
                    "24 22 0:21 / /sys rw - sysfs sysfs rw\n"
                ));
                assert!(!proc_mountinfo_has_unrestricted_visibility("24 22 0:21 / /proc rw - \n"));
                assert!(!proc_mountinfo_has_unrestricted_visibility(
                    "24 22 0:21 / /proc rw - tmpfs tmpfs rw\n"
                ));
                assert!(!proc_mountinfo_has_unrestricted_visibility(
                    "24 22 0:21 / /proc rw - proc proc\n"
                ));
            }

            #[test]
            fn reap_after_group_kill_refuses_to_reap_while_live_group_members_or_inconclusive_probe_remain()
             {
                use std::io;
                use std::sync::atomic::{AtomicUsize, Ordering};

                use super::super::super::{
                    ActiveChild, BOUNDED_REAP_ATTEMPTS, GroupProbeStatus, LeaderPollStatus,
                    ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
                };

                // Case 1: send_kill succeeds (mixed-permission group), but live descendant remains
                // throughout the bounded window -> fails without reaping leader or clearing lifecycle.
                let reaps_live = Arc::new(AtomicUsize::new(0));
                let live_child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![Ok(Some(ProcessExit::Signaled))],
                    vec![Ok(())],
                    Arc::clone(&reaps_live),
                )
                .with_group_checks(
                    (0..BOUNDED_REAP_ATTEMPTS)
                        .map(|_| Ok(GroupProbeStatus::LiveMembersRemain))
                        .collect(),
                );
                let mut live_managed = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        live_child,
                    )),
                    streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert!(matches!(
                    live_managed.kill(),
                    Err(ProcessError::IoFailed(ref detail)) if detail.contains("live process group members")
                ));
                assert!(live_managed.is_active());
                assert_eq!(reaps_live.load(Ordering::Acquire), 0);

                // Case 2: inconclusive group inspection fails conservatively without reaping.
                let reaps_inc = Arc::new(AtomicUsize::new(0));
                let inc_child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![Ok(Some(ProcessExit::Signaled))],
                    vec![Ok(())],
                    Arc::clone(&reaps_inc),
                )
                .with_group_checks(vec![Err(io::Error::other("inconclusive ps"))]);
                let mut inc_managed = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        inc_child,
                    )),
                    streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert!(matches!(
                    inc_managed.kill(),
                    Err(ProcessError::IoFailed(ref detail)) if detail.contains("inconclusive ps")
                ));
                assert!(inc_managed.is_active());
                assert_eq!(reaps_inc.load(Ordering::Acquire), 0);

                // Case 3: transient live descendant exits on second check -> reaps and clears.
                let reaps_ok = Arc::new(AtomicUsize::new(0));
                let ok_child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![Ok(Some(ProcessExit::Signaled))],
                    vec![Ok(())],
                    Arc::clone(&reaps_ok),
                )
                .with_group_checks(vec![
                    Ok(GroupProbeStatus::LiveMembersRemain),
                    Ok(GroupProbeStatus::NoLiveMembers),
                ]);
                let mut ok_managed = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        ok_child,
                    )),
                    streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert_eq!(ok_managed.kill(), Ok(()));
                assert!(!ok_managed.is_active());
                assert_eq!(reaps_ok.load(Ordering::Acquire), 1);
            }

            fn managed_for_test(
                child: FakeManagedChild,
            ) -> super::super::super::ManagedProcess<FakeManagedChild, ManualClock> {
                super::super::super::ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(
                        super::super::super::ActiveChild::Running(child),
                    ),
                    streams: super::super::super::StreamSlots {
                        stdin: None,
                        stdout: None,
                        stderr: None,
                    },
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: super::super::super::POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                }
            }

            #[test]
            fn restricted_proc_visibility_reaps_exited_leader_and_awaits_group_absence() {
                use std::io;
                use std::sync::atomic::{AtomicUsize, Ordering};

                use super::super::super::{
                    BOUNDED_REAP_ATTEMPTS, GroupProbeStatus, LeaderPollStatus, ProcessStopStatus,
                };

                // Case 1: Descendant-free child (e.g. /bin/true under Linux hidepid=2) reaps
                // immediately and confirms ESRCH via kill(-pgid, 0).
                let reaps_true = Arc::new(AtomicUsize::new(0));
                let true_child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![Ok(Some(ProcessExit::SUCCESS))],
                    vec![Ok(())],
                    Arc::clone(&reaps_true),
                )
                .with_group_checks(vec![Ok(GroupProbeStatus::RestrictedVisibility)])
                .with_reaped_group_absent_checks(vec![Ok(true)]);
                let mut true_managed = managed_for_test(true_child);
                assert_eq!(
                    true_managed.try_wait(),
                    Ok(Some(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        String::new(),
                        String::new()
                    )))
                );
                assert!(!true_managed.is_active());
                assert_eq!(reaps_true.load(Ordering::Acquire), 1);

                // Case 2: Hidden live descendant remains after leader reap -> kill() preserves
                // LeaderReapedAwaitingGroup without re-killing or double-reaping, and later
                // poll_stop_status() confirms stop once ESRCH arrives.
                let reaps_desc = Arc::new(AtomicUsize::new(0));
                let kills_desc = Arc::new(AtomicUsize::new(0));
                let mut absent_checks: Vec<io::Result<bool>> =
                    (0..BOUNDED_REAP_ATTEMPTS).map(|_| Ok(false)).collect();
                absent_checks.push(Ok(false));
                absent_checks.push(Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")));
                absent_checks.push(Ok(true));
                let desc_child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![Ok(Some(ProcessExit::Signaled))],
                    vec![Ok(())],
                    Arc::clone(&reaps_desc),
                )
                .with_kill_counter(Arc::clone(&kills_desc))
                .with_group_checks(vec![Ok(GroupProbeStatus::RestrictedVisibility)])
                .with_reaped_group_absent_checks(absent_checks);
                let mut desc_managed = managed_for_test(desc_child);
                assert!(desc_managed.kill().is_err());
                assert!(desc_managed.is_active());
                assert_eq!(reaps_desc.load(Ordering::Acquire), 1);
                assert_eq!(kills_desc.load(Ordering::Acquire), 1);

                assert_eq!(desc_managed.poll_stop_status(), ProcessStopStatus::StillRunning);
                assert_eq!(desc_managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
                assert!(desc_managed.poll_stop_status().is_confirmed());
                assert!(!desc_managed.is_active());
                assert_eq!(reaps_desc.load(Ordering::Acquire), 1);
                assert_eq!(kills_desc.load(Ordering::Acquire), 1);

                // Case 3: reap_after_group_kill retries pending try_wait_exit and surfaces errors.
                let retry_child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![Ok(None), Ok(Some(ProcessExit::SUCCESS))],
                    vec![Ok(())],
                    Arc::new(AtomicUsize::new(0)),
                )
                .with_group_checks(vec![
                    Ok(GroupProbeStatus::RestrictedVisibility),
                    Ok(GroupProbeStatus::RestrictedVisibility),
                ])
                .with_reaped_group_absent_checks(vec![Err(io::Error::other("eperm")), Ok(true)]);
                let mut retry_managed = managed_for_test(retry_child);
                assert!(retry_managed.kill().is_err());
                assert!(retry_managed.is_active());
                assert_eq!(retry_managed.kill(), Ok(()));

                let wait_err_child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![Err(io::Error::other("waitpid failed"))],
                    vec![Ok(())],
                    Arc::new(AtomicUsize::new(0)),
                )
                .with_group_checks(vec![Ok(GroupProbeStatus::RestrictedVisibility)]);
                let mut wait_err_managed = managed_for_test(wait_err_child);
                assert!(matches!(
                    wait_err_managed.kill(),
                    Err(ProcessError::IoFailed(ref detail)) if detail.contains("waitpid failed")
                ));
            }

            #[test]
            fn restricted_proc_failed_kill_preserves_leader_for_confirm_managed_abort_retry() {
                use std::io;
                use std::sync::atomic::{AtomicUsize, Ordering};

                use super::super::super::{
                    GroupProbeStatus, LeaderPollStatus, ProcessStopStatus, confirm_managed_abort,
                };

                // First kill fails with WouldBlock while leader has exited under restricted
                // /proc visibility and a descendant remains alive. confirm_managed_abort must
                // NOT reap the leader during poll_stop_status; it must retry send_kill() on
                // the pinned PGID and only reap once group signaling succeeds.
                let reaps = Arc::new(AtomicUsize::new(0));
                let kills = Arc::new(AtomicUsize::new(0));
                let child = FakeManagedChild::new(
                    vec![
                        Ok(LeaderPollStatus::ExitedUnreaped),
                        Ok(LeaderPollStatus::ExitedUnreaped),
                    ],
                    vec![Ok(Some(ProcessExit::Signaled))],
                    vec![Err(io::Error::new(io::ErrorKind::WouldBlock, "EAGAIN")), Ok(())],
                    Arc::clone(&reaps),
                )
                .with_kill_counter(Arc::clone(&kills))
                .with_group_checks(vec![
                    Ok(GroupProbeStatus::RestrictedVisibility),
                    Ok(GroupProbeStatus::RestrictedVisibility),
                ])
                .with_reaped_group_absent_checks(vec![Ok(false), Ok(true)]);
                let mut managed = managed_for_test(child);

                assert_eq!(confirm_managed_abort(&mut managed, None), Ok(()));
                assert!(!managed.is_active());
                assert_eq!(kills.load(Ordering::Acquire), 2);
                assert_eq!(reaps.load(Ordering::Acquire), 1);

                // Direct poll_stop_status before any successful kill must also preserve the
                // leader unreaped so a later kill() still signals the pinned PGID.
                let reaps_direct = Arc::new(AtomicUsize::new(0));
                let kills_direct = Arc::new(AtomicUsize::new(0));
                let direct_child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![Ok(Some(ProcessExit::Signaled))],
                    vec![Err(io::Error::new(io::ErrorKind::WouldBlock, "EAGAIN")), Ok(())],
                    Arc::clone(&reaps_direct),
                )
                .with_kill_counter(Arc::clone(&kills_direct))
                .with_group_checks(vec![
                    Ok(GroupProbeStatus::RestrictedVisibility),
                    Ok(GroupProbeStatus::RestrictedVisibility),
                ])
                .with_reaped_group_absent_checks(vec![Ok(true)]);
                let mut direct_managed = managed_for_test(direct_child);
                assert!(direct_managed.kill().is_err());
                assert_eq!(direct_managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
                assert_eq!(reaps_direct.load(Ordering::Acquire), 0);
                assert_eq!(direct_managed.kill(), Ok(()));
                assert_eq!(kills_direct.load(Ordering::Acquire), 2);
                assert_eq!(reaps_direct.load(Ordering::Acquire), 1);
            }

            #[test]
            fn restricted_proc_visibility_poll_stop_status_tracks_reaped_leader_state() {
                use std::io;
                use std::sync::atomic::{AtomicUsize, Ordering};

                use super::super::super::{
                    ActiveChild, BOUNDED_REAP_ATTEMPTS, ConfirmedTermination, GroupProbeStatus,
                    LeaderPollStatus, ProcessStopStatus,
                };

                // Once send_kill() succeeded while the leader was still unreaped
                // (RunningAfterGroupKill), poll_stop_status can reap the exited leader and
                // confirm ESRCH without re-signaling a potentially reused PGID.
                let reaps_poll = Arc::new(AtomicUsize::new(0));
                let kills_poll = Arc::new(AtomicUsize::new(0));
                let poll_ok_child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![Ok(Some(ProcessExit::SUCCESS))],
                    vec![],
                    Arc::clone(&reaps_poll),
                )
                .with_kill_counter(Arc::clone(&kills_poll))
                .with_group_checks(vec![Ok(GroupProbeStatus::RestrictedVisibility)])
                .with_reaped_group_absent_checks(vec![Ok(true)]);
                let mut poll_ok_managed = managed_for_test(poll_ok_child);
                if let Some(ActiveChild::Running(child)) = poll_ok_managed.lifecycle.take_active() {
                    poll_ok_managed.lifecycle = super::super::super::ManagedLifecycle::Active(
                        ActiveChild::RunningAfterGroupKill(child),
                    );
                }
                assert!(poll_ok_managed.poll_stop_status().is_confirmed());
                assert_eq!(reaps_poll.load(Ordering::Acquire), 1);
                assert_eq!(kills_poll.load(Ordering::Acquire), 0);

                // Exercise Running -> RunningAfterGroupKill via kill() when leader stays
                // unreaped through the bounded reap window, then poll_stop_status transitions
                // through Ok(None), Err, and Ok(Some) -> LeaderReapedAwaitingGroup.
                let kills_pending = Arc::new(AtomicUsize::new(0));
                let group_checks: Vec<io::Result<GroupProbeStatus>> = (0..BOUNDED_REAP_ATTEMPTS
                    + 3)
                    .map(|_| Ok(GroupProbeStatus::RestrictedVisibility))
                    .collect();
                let mut wait_outcomes: Vec<io::Result<Option<ProcessExit>>> =
                    (0..BOUNDED_REAP_ATTEMPTS).map(|_| Ok(None)).collect();
                wait_outcomes.push(Ok(None));
                wait_outcomes.push(Err(io::Error::other("wait err")));
                wait_outcomes.push(Ok(Some(ProcessExit::SUCCESS)));
                let poll_pending_child = FakeManagedChild::new(
                    vec![
                        Ok(LeaderPollStatus::ExitedUnreaped),
                        Ok(LeaderPollStatus::ExitedUnreaped),
                        Ok(LeaderPollStatus::ExitedUnreaped),
                    ],
                    wait_outcomes,
                    vec![Ok(())],
                    Arc::new(AtomicUsize::new(0)),
                )
                .with_kill_counter(Arc::clone(&kills_pending))
                .with_group_checks(group_checks)
                .with_reaped_group_absent_checks(vec![
                    Ok(false),
                    Err(io::Error::other("eperm")),
                    Ok(true),
                ]);
                let mut poll_pending_managed = managed_for_test(poll_pending_child);
                assert!(poll_pending_managed.kill().is_err());
                assert_eq!(kills_pending.load(Ordering::Acquire), 1);
                assert_eq!(
                    poll_pending_managed.poll_stop_status(),
                    ProcessStopStatus::StillRunning
                );
                assert_eq!(
                    poll_pending_managed.poll_stop_status(),
                    ProcessStopStatus::Inconclusive
                );
                assert_eq!(
                    poll_pending_managed.poll_stop_status(),
                    ProcessStopStatus::StillRunning
                );
                assert_eq!(
                    poll_pending_managed.poll_stop_status(),
                    ProcessStopStatus::Inconclusive
                );
                let confirmed = poll_pending_managed.poll_stop_status().termination();
                assert_eq!(
                    confirmed.map(ConfirmedTermination::basis),
                    Some(TerminationProofBasis::LeaderReapedGroupAbsent)
                );

                // After reaping in poll_stop_status under RunningAfterGroupKill, a subsequent
                // kill() checks confirm_reaped_group_absent() WITHOUT calling send_kill() again.
                let kills_eperm = Arc::new(AtomicUsize::new(0));
                let poll_eperm_child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![Ok(Some(ProcessExit::SUCCESS))],
                    vec![],
                    Arc::new(AtomicUsize::new(0)),
                )
                .with_kill_counter(Arc::clone(&kills_eperm))
                .with_group_checks(vec![Ok(GroupProbeStatus::RestrictedVisibility)])
                .with_reaped_group_absent_checks(vec![Err(io::Error::other("eperm")), Ok(true)]);
                let mut poll_eperm_managed = managed_for_test(poll_eperm_child);
                if let Some(ActiveChild::Running(child)) =
                    poll_eperm_managed.lifecycle.take_active()
                {
                    poll_eperm_managed.lifecycle = super::super::super::ManagedLifecycle::Active(
                        ActiveChild::RunningAfterGroupKill(child),
                    );
                }
                assert_eq!(poll_eperm_managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
                assert_eq!(poll_eperm_managed.kill(), Ok(()));
                assert_eq!(kills_eperm.load(Ordering::Acquire), 0);
            }

            #[test]
            fn abort_or_adopt_on_drop_retains_ownership_until_child_is_reaped() {
                use std::io;
                use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
                use std::sync::mpsc;

                use super::super::super::{
                    ActiveChild, GroupKillOutcome, GroupProbeStatus, LeaderPollStatus,
                    ManagedChildPort, ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
                };

                struct SignalingChild {
                    allow_reap: Arc<AtomicBool>,
                    kill_calls: Arc<AtomicUsize>,
                    reaped_tx: Option<mpsc::SyncSender<()>>,
                }

                impl ManagedChildPort for SignalingChild {
                    fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
                        Ok(LeaderPollStatus::Running)
                    }

                    fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
                        if self.allow_reap.load(Ordering::Acquire) {
                            if let Some(tx) = self.reaped_tx.take() {
                                let _ = tx.send(());
                            }
                            Ok(Some(ProcessExit::Signaled))
                        } else {
                            Ok(None)
                        }
                    }

                    fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
                        Ok(GroupKillOutcome::Signaled)
                    }

                    fn kill_direct_child(&mut self) -> io::Result<()> {
                        let _ = self.kill_calls.fetch_add(1, Ordering::AcqRel);
                        if self.allow_reap.load(Ordering::Acquire) {
                            Ok(())
                        } else {
                            Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM"))
                        }
                    }

                    fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
                        Ok(GroupProbeStatus::NoLiveMembers)
                    }
                }

                let allow_reap = Arc::new(AtomicBool::new(false));
                let kill_calls = Arc::new(AtomicUsize::new(0));
                let (reaped_tx, reaped_rx) = mpsc::sync_channel::<()>(1);
                let mut managed = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        SignalingChild {
                            allow_reap: Arc::clone(&allow_reap),
                            kill_calls: Arc::clone(&kill_calls),
                            reaped_tx: Some(reaped_tx),
                        },
                    )),
                    streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };

                // Initial drop kill fails; orphan reaper takes ownership instead of dropping child.
                managed.abort_or_adopt_on_drop();
                assert!(!managed.is_active());
                assert!(kill_calls.load(Ordering::Acquire) >= 1);

                // Release child later: orphan reaper keeps polling and reaps it cleanly.
                allow_reap.store(true, Ordering::Release);
                assert_eq!(reaped_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                assert!(kill_calls.load(Ordering::Acquire) >= 2);
            }

            #[test]
            fn cancel_during_post_exit_drain_kills_group_before_reaping_leader() {
                use std::sync::atomic::{AtomicUsize, Ordering};
                use std::sync::mpsc;

                use super::super::super::{
                    ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
                    POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamChunk, StreamSlots,
                };

                let (_tx, rx) = mpsc::channel::<StreamChunk>();
                let reap_calls = Arc::new(AtomicUsize::new(0));
                let child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![Ok(Some(ProcessExit::SUCCESS))],
                    vec![Ok(())],
                    Arc::clone(&reap_calls),
                );
                let mut managed = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        child,
                    )),
                    streams: StreamSlots {
                        stdin: None,
                        stdout: Some(OutputStreamSlot::pending(rx)),
                        stderr: None,
                    },
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };

                // Leader exits as unreaped zombie while descendant holds stdout open:
                // enters Draining without reaping leader.
                assert_eq!(managed.try_wait(), Ok(None));
                assert!(managed.is_active());
                assert_eq!(reap_calls.load(Ordering::Acquire), 0);

                // Cancellation during Draining kills the process group while PGID is
                // still pinned and reaps the leader cleanly.
                assert_eq!(managed.kill(), Ok(()));
                assert_eq!(reap_calls.load(Ordering::Acquire), 1);
                assert!(!managed.is_active());
            }

            #[test]
            fn stream_error_retains_running_child_when_cleanup_kill_fails() {
                use std::io;
                use std::sync::atomic::{AtomicUsize, Ordering};

                use super::super::super::{
                    ActiveChild, ManagedProcess, OutputStreamSlot, POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    StreamSlots,
                };

                let reap_calls = Arc::new(AtomicUsize::new(0));
                let child = FakeManagedChild::new(
                    vec![],
                    vec![Ok(Some(ProcessExit::Signaled))],
                    vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
                    Arc::clone(&reap_calls),
                );
                let mut managed = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        child,
                    )),
                    streams: StreamSlots {
                        stdin: None,
                        stdout: Some(OutputStreamSlot::ready_err(
                            "process output stream exceeded byte limit".to_owned(),
                        )),
                        stderr: None,
                    },
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };

                // Stream overflow triggers cleanup kill, which fails -> handle MUST stay active.
                assert!(matches!(
                    managed.try_wait(),
                    Err(ProcessError::IoFailed(ref detail)) if detail.contains("byte limit")
                ));
                assert!(managed.is_active());
                assert_eq!(reap_calls.load(Ordering::Acquire), 0);

                // Retrying kill() succeeds, reaps child, and clears active state.
                assert_eq!(managed.kill(), Ok(()));
                assert_eq!(reap_calls.load(Ordering::Acquire), 1);
                assert!(!managed.is_active());
            }

            #[test]
            fn stdin_non_broken_pipe_error_fails_and_pending_stdin_fails_at_drain_deadline() {
                use std::io;
                use std::sync::atomic::AtomicUsize;
                use std::sync::mpsc;

                use super::super::super::{
                    ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
                    POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlot, StreamSlots,
                };

                // Genuine non-BrokenPipe stdin error fails closed immediately.
                let child_err = FakeManagedChild::new(
                    vec![],
                    vec![Ok(Some(ProcessExit::SUCCESS))],
                    vec![Ok(())],
                    Arc::new(AtomicUsize::new(0)),
                );
                let mut managed_err = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        child_err,
                    )),
                    streams: StreamSlots {
                        stdin: Some(StreamSlot::Ready(Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "stdin EACCES",
                        )))),
                        stdout: Some(OutputStreamSlot::ready_ok(b"ok".to_vec())),
                        stderr: None,
                    },
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert!(matches!(
                    managed_err.try_wait(),
                    Err(ProcessError::IoFailed(ref detail)) if detail.contains("stdin EACCES")
                ));
                assert!(!managed_err.is_active());

                // Pending stdin held open past post-exit drain deadline fails closed instead of
                // discarding the incomplete write and returning success.
                let (_tx, rx) = mpsc::sync_channel::<io::Result<()>>(1);
                let child_pending = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![Ok(Some(ProcessExit::SUCCESS))],
                    vec![Ok(())],
                    Arc::new(AtomicUsize::new(0)),
                );
                let mut managed_pending = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        child_pending,
                    )),
                    streams: StreamSlots {
                        stdin: Some(StreamSlot::Pending(rx)),
                        stdout: Some(OutputStreamSlot::ready_ok(b"ok".to_vec())),
                        stderr: None,
                    },
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: 0,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert!(matches!(
                    managed_pending.try_wait(),
                    Err(ProcessError::IoFailed(ref detail))
                        if detail.contains("stdin write did not complete")
                ));
                assert!(!managed_pending.is_active());
            }

            #[test]
            fn stream_error_unwedges_once_group_termination_is_confirmed() {
                use std::io;
                use std::sync::atomic::{AtomicUsize, Ordering};

                use super::super::super::{
                    ActiveChild, ManagedProcess, OutputStreamSlot, POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    StreamSlots,
                };

                let reap_calls = Arc::new(AtomicUsize::new(0));
                let child = FakeManagedChild::new(
                    vec![],
                    vec![Ok(Some(ProcessExit::SUCCESS))],
                    vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
                    Arc::clone(&reap_calls),
                );
                let mut managed = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        child,
                    )),
                    streams: StreamSlots {
                        stdin: None,
                        stdout: Some(OutputStreamSlot::ready_err(
                            "process output stream exceeded byte limit".to_owned(),
                        )),
                        stderr: None,
                    },
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };

                // First try_wait fails stream + EPERM kill -> handle stays active without reaping.
                assert!(managed.try_wait().is_err());
                assert!(managed.is_active());
                assert_eq!(reap_calls.load(Ordering::Acquire), 0);

                // Once group termination is confirmed, next try_wait reaps and clears active state.
                assert!(managed.try_wait().is_err());
                assert!(!managed.is_active());
                assert_eq!(managed.kill(), Ok(()));
                assert_eq!(reap_calls.load(Ordering::Acquire), 1);
            }

            #[test]
            fn kill_preserves_running_child_when_reap_wait_fails() {
                use std::io;

                use super::super::super::{
                    ActiveChild, GroupKillOutcome, LeaderPollStatus, ManagedChildPort,
                    ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
                };

                struct ReapFailsOnce {
                    reap_failed: bool,
                }
                impl ManagedChildPort for ReapFailsOnce {
                    fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
                        Ok(LeaderPollStatus::Running)
                    }
                    fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
                        if !self.reap_failed {
                            self.reap_failed = true;
                            return Err(io::Error::other("wait failed"));
                        }
                        Ok(Some(ProcessExit::Signaled))
                    }
                    fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
                        Ok(GroupKillOutcome::Signaled)
                    }
                    fn kill_direct_child(&mut self) -> io::Result<()> {
                        Ok(())
                    }
                }

                let mut managed = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        ReapFailsOnce { reap_failed: false },
                    )),
                    streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert!(matches!(
                    managed.kill(),
                    Err(ProcessError::IoFailed(ref detail)) if detail.contains("wait failed")
                ));
                assert!(managed.is_active());
                assert_eq!(managed.kill(), Ok(()));
                assert!(!managed.is_active());
            }

            #[test]
            fn manual_clock_enforces_exact_wall_clock_deadline_without_sleeping() {
                use std::io;
                use std::sync::atomic::{AtomicUsize, Ordering};

                use super::super::super::{
                    ActiveChild, LeaderPollStatus, ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    StreamSlots,
                };

                let clock = Arc::new(ManualClock::new());
                let reap_calls = Arc::new(AtomicUsize::new(0));
                let timeout = CliTimeoutSecs::const_new::<2>();
                let child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::Running), Ok(LeaderPollStatus::Running)],
                    vec![Ok(Some(ProcessExit::Signaled))],
                    vec![Ok(())],
                    Arc::clone(&reap_calls),
                );
                let mut managed = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        child,
                    )),
                    streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                    clock: Arc::clone(&clock),
                    deadline: clock.now().saturating_add_millis(timeout.as_millis()),
                    timeout,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };

                assert_eq!(clock.advance_millis(1_999), MonotonicInstant::from_millis(1_999));
                assert_eq!(managed.try_wait(), Ok(None));
                assert!(managed.is_active());
                assert_eq!(reap_calls.load(Ordering::Acquire), 0);

                assert_eq!(clock.advance_millis(1), MonotonicInstant::from_millis(2_000));
                assert_eq!(managed.try_wait(), Err(ProcessError::TimedOut { timeout }));
                assert!(!managed.is_active());
                assert_eq!(reap_calls.load(Ordering::Acquire), 1);

                // When timeout cleanup kill fails, try_wait propagates the termination
                // error (never TimedOut while still active) and preserves the handle so
                // callers never discard a failed group kill.
                let clock2 = Arc::new(ManualClock::new());
                let reap_calls2 = Arc::new(AtomicUsize::new(0));
                let child2 = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::Running)],
                    vec![Ok(Some(ProcessExit::Signaled))],
                    vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
                    Arc::clone(&reap_calls2),
                );
                let mut managed2 = ManagedProcess {
                    lifecycle: ManagedLifecycle::Active(ActiveChild::Running(child2)),
                    streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                    clock: Arc::clone(&clock2),
                    deadline: clock2.now().saturating_add_millis(timeout.as_millis()),
                    timeout,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert_eq!(
                    clock2.advance_millis(timeout.as_millis()),
                    MonotonicInstant::from_millis(timeout.as_millis())
                );
                assert!(matches!(
                    managed2.try_wait(),
                    Err(ProcessError::IoFailed(ref detail)) if detail.contains("EPERM")
                ));
                assert!(managed2.is_active());
                assert_eq!(managed2.kill(), Ok(()));
                assert!(!managed2.is_active());
                assert_eq!(reap_calls2.load(Ordering::Acquire), 1);
            }

            #[test]
            fn hard_deadline_overrides_late_completion_and_post_exit_draining() {
                use std::sync::atomic::{AtomicUsize, Ordering};
                use std::sync::mpsc;

                use super::super::super::{
                    ActiveChild, LeaderPollStatus, ManagedProcess, OutputStreamSlot,
                    POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamChunk, StreamSlots,
                };

                // Case 1: leader exited late with ready stdout, polled at/after deadline -> TimedOut.
                let timeout = CliTimeoutSecs::const_new::<2>();
                let clock = Arc::new(ManualClock::new());
                let reaps = Arc::new(AtomicUsize::new(0));
                let child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![Ok(Some(ProcessExit::SUCCESS))],
                    vec![Ok(())],
                    Arc::clone(&reaps),
                );
                let mut managed = ManagedProcess {
                    lifecycle: ManagedLifecycle::Active(ActiveChild::Running(child)),
                    streams: StreamSlots {
                        stdin: None,
                        stdout: Some(OutputStreamSlot::ready_ok(b"late-success".to_vec())),
                        stderr: None,
                    },
                    clock: Arc::clone(&clock),
                    deadline: clock.now().saturating_add_millis(timeout.as_millis()),
                    timeout,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert_eq!(clock.advance_millis(2_500), MonotonicInstant::from_millis(2_500));
                assert_eq!(managed.try_wait(), Err(ProcessError::TimedOut { timeout }));
                assert!(!managed.is_active());
                assert_eq!(reaps.load(Ordering::Acquire), 1);

                // Case 2: leader exits before deadline and enters post-exit drain, then
                // hard deadline expires before post_exit_grace_ms -> TimedOut even if
                // stream completes on the late poll.
                let (tx, rx) = mpsc::channel::<StreamChunk>();
                let clock2 = Arc::new(ManualClock::new());
                let reaps2 = Arc::new(AtomicUsize::new(0));
                let child2 = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![Ok(Some(ProcessExit::SUCCESS))],
                    vec![Ok(())],
                    Arc::clone(&reaps2),
                );
                let mut draining = ManagedProcess {
                    lifecycle: ManagedLifecycle::Active(ActiveChild::Running(child2)),
                    streams: StreamSlots {
                        stdin: None,
                        stdout: Some(OutputStreamSlot::pending(rx)),
                        stderr: None,
                    },
                    clock: Arc::clone(&clock2),
                    deadline: clock2.now().saturating_add_millis(timeout.as_millis()),
                    timeout,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert_eq!(clock2.advance_millis(1_800), MonotonicInstant::from_millis(1_800));
                assert_eq!(draining.try_wait(), Ok(None));
                assert!(draining.is_active());

                // Send EOF after deadline passes (still within 750ms grace from 1800ms).
                assert!(tx.send(StreamChunk::Data(b"late-drain".to_vec())).is_ok());
                assert!(tx.send(StreamChunk::Eof).is_ok());
                assert_eq!(clock2.advance_millis(200), MonotonicInstant::from_millis(2_000));
                assert_eq!(draining.try_wait(), Err(ProcessError::TimedOut { timeout }));
                assert!(!draining.is_active());
                assert_eq!(reaps2.load(Ordering::Acquire), 1);

                // Case 3: poll starts 1ms before deadline, bounded reap sleeps across deadline
                // (1,999 ms -> 2,004 ms) -> classifies as TimedOut while preserving reaped state.
                let clock3 = Arc::new(ManualClock::new());
                let reaps3 = Arc::new(AtomicUsize::new(0));
                let child3 = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::ExitedUnreaped)],
                    vec![
                        Ok(None),
                        Ok(None),
                        Ok(None),
                        Ok(None),
                        Ok(None),
                        Ok(Some(ProcessExit::SUCCESS)),
                    ],
                    vec![Ok(())],
                    Arc::clone(&reaps3),
                );
                let mut crossing = ManagedProcess {
                    lifecycle: ManagedLifecycle::Active(ActiveChild::Running(child3)),
                    streams: StreamSlots {
                        stdin: None,
                        stdout: Some(OutputStreamSlot::ready_ok(b"crossed-deadline".to_vec())),
                        stderr: None,
                    },
                    clock: Arc::clone(&clock3),
                    deadline: clock3.now().saturating_add_millis(timeout.as_millis()),
                    timeout,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert_eq!(clock3.advance_millis(1_999), MonotonicInstant::from_millis(1_999));
                assert_eq!(crossing.try_wait(), Err(ProcessError::TimedOut { timeout }));
                assert_eq!(clock3.now(), MonotonicInstant::from_millis(2_004));
                assert!(!crossing.is_active());
                assert_eq!(reaps3.load(Ordering::Acquire), 1);
            }

            #[test]
            fn poll_stop_status_confirms_exit_without_issuing_kills_even_past_deadline() {
                use std::io;
                use std::sync::atomic::{AtomicUsize, Ordering};

                use super::super::super::{
                    ActiveChild, GroupKillOutcome, GroupProbeStatus, LeaderPollStatus,
                    ManagedChildPort, ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    ProcessStopStatus, StreamSlots,
                };

                struct CountingKillChild {
                    leader_polls: std::collections::VecDeque<io::Result<LeaderPollStatus>>,
                    group_checks: std::collections::VecDeque<io::Result<GroupProbeStatus>>,
                    try_wait_outcomes: std::collections::VecDeque<io::Result<Option<ProcessExit>>>,
                    kill_calls: Arc<AtomicUsize>,
                }
                impl ManagedChildPort for CountingKillChild {
                    fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
                        self.leader_polls.pop_front().unwrap_or(Ok(LeaderPollStatus::Running))
                    }
                    fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
                        self.try_wait_outcomes.pop_front().unwrap_or(Ok(None))
                    }
                    fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
                        Ok(GroupKillOutcome::Signaled)
                    }
                    fn kill_direct_child(&mut self) -> io::Result<()> {
                        let _ = self.kill_calls.fetch_add(1, Ordering::AcqRel);
                        Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM"))
                    }
                    fn probe_group_stopped(&mut self) -> io::Result<GroupProbeStatus> {
                        self.group_checks.pop_front().unwrap_or(Ok(GroupProbeStatus::NoLiveMembers))
                    }
                }

                let timeout = CliTimeoutSecs::const_new::<2>();
                let clock = Arc::new(ManualClock::new());
                let kill_calls = Arc::new(AtomicUsize::new(0));
                let child = CountingKillChild {
                    leader_polls: std::collections::VecDeque::from([
                        Ok(LeaderPollStatus::Running),
                        Err(io::Error::other("probe failed")),
                        Ok(LeaderPollStatus::ExitedUnreaped),
                        Ok(LeaderPollStatus::ExitedUnreaped),
                    ]),
                    group_checks: std::collections::VecDeque::from([
                        Ok(GroupProbeStatus::LiveMembersRemain),
                        Ok(GroupProbeStatus::NoLiveMembers),
                    ]),
                    try_wait_outcomes: std::collections::VecDeque::from([Ok(Some(
                        ProcessExit::Signaled,
                    ))]),
                    kill_calls: Arc::clone(&kill_calls),
                };
                let mut managed = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        child,
                    )),
                    streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                    clock: Arc::clone(&clock),
                    deadline: clock.now().saturating_add_millis(timeout.as_millis()),
                    timeout,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };

                // Advance past runner deadline: poll_stop_status MUST NOT issue kill().
                assert_eq!(clock.advance_millis(5_000), MonotonicInstant::from_millis(5_000));
                assert_eq!(managed.poll_stop_status(), ProcessStopStatus::StillRunning);
                assert_eq!(managed.poll_stop_status(), ProcessStopStatus::Inconclusive);
                assert_eq!(managed.poll_stop_status(), ProcessStopStatus::StillRunning);
                assert!(managed.poll_stop_status().is_confirmed());
                assert!(!managed.is_active());
                assert_eq!(kill_calls.load(Ordering::Acquire), 0);
                // Subsequent polls continue reporting ConfirmedStopped (never "already completed").
                assert!(managed.poll_stop_status().is_confirmed());
            }

            #[test]
            fn sync_drive_preserves_managed_ownership_and_escalates_cleanup_retries() {
                use std::io;
                use std::sync::atomic::{AtomicUsize, Ordering};

                use super::super::super::{
                    ActiveChild, LeaderPollStatus, MAX_SYNC_CLEANUP_RETRIES, ManagedProcess,
                    POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots, drive_managed_to_completion,
                };

                // Case 1: Two consecutive EPERM kills on timeout followed by success ->
                // retains ownership across the error boundary, retries cleanup, reaps child,
                // and returns TimedOut (never dropping unconfirmed handle).
                let timeout = CliTimeoutSecs::const_new::<2>();
                let clock1 = Arc::new(ManualClock::new());
                let reaps1 = Arc::new(AtomicUsize::new(0));
                let child1 = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::Running)],
                    vec![Ok(Some(ProcessExit::Signaled))],
                    vec![
                        Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM-1")),
                        Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM-2")),
                        Ok(()),
                    ],
                    Arc::clone(&reaps1),
                );
                let mut managed1 = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        child1,
                    )),
                    streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                    clock: Arc::clone(&clock1),
                    deadline: clock1.now().saturating_add_millis(timeout.as_millis()),
                    timeout,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert_eq!(clock1.advance_millis(2_000), MonotonicInstant::from_millis(2_000));
                assert_eq!(
                    drive_managed_to_completion(&mut managed1, None),
                    Err(ProcessError::TimedOut { timeout })
                );
                assert!(!managed1.is_active());
                assert_eq!(reaps1.load(Ordering::Acquire), 1);

                // Case 2: Persistent EPERM across all cleanup retries -> reports explicit
                // unconfirmed termination while keeping lifecycle active.
                let clock2 = Arc::new(ManualClock::new());
                let reaps2 = Arc::new(AtomicUsize::new(0));
                let child2 = FakeManagedChild::new(
                    (0..MAX_SYNC_CLEANUP_RETRIES + 4)
                        .map(|_| Ok(LeaderPollStatus::Running))
                        .collect(),
                    vec![],
                    (0..=MAX_SYNC_CLEANUP_RETRIES + 2)
                        .map(|_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")))
                        .collect(),
                    Arc::clone(&reaps2),
                );
                let mut managed2 = ManagedProcess {
                    lifecycle: ManagedLifecycle::Active(ActiveChild::Running(child2)),
                    streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                    clock: Arc::clone(&clock2),
                    deadline: clock2.now().saturating_add_millis(timeout.as_millis()),
                    timeout,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert_eq!(clock2.advance_millis(2_000), MonotonicInstant::from_millis(2_000));
                assert!(matches!(
                    drive_managed_to_completion(&mut managed2, None),
                    Err(ProcessError::UnconfirmedTermination(ref detail))
                        if detail.contains("cleanup retries exhausted")
                ));
                assert!(managed2.is_active());
                assert_eq!(reaps2.load(Ordering::Acquire), 0);
            }

            #[test]
            fn sync_drive_cancel_and_stream_init_cleanup_escalate_retries_without_swallowing() {
                use std::io;
                use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

                use super::super::super::{
                    ActiveChild, LeaderPollStatus, MAX_SYNC_CLEANUP_RETRIES, ManagedProcess,
                    POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots, cleanup_managed_on_init_error,
                    drive_managed_to_completion,
                };

                let timeout = CliTimeoutSecs::const_new::<2>();
                // Case 1: Cancellation path with transient EPERM retries until confirmed stopped.
                let clock3 = Arc::new(ManualClock::new());
                let reaps3 = Arc::new(AtomicUsize::new(0));
                let child3 = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::Running)],
                    vec![Ok(Some(ProcessExit::Signaled))],
                    vec![
                        Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM-cancel")),
                        Ok(()),
                    ],
                    Arc::clone(&reaps3),
                );
                let mut managed3 = ManagedProcess {
                    lifecycle: ManagedLifecycle::Active(ActiveChild::Running(child3)),
                    streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                    clock: Arc::clone(&clock3),
                    deadline: clock3.now().saturating_add_millis(timeout.as_millis()),
                    timeout,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                let cancelled = AtomicBool::new(true);
                assert_eq!(drive_managed_to_completion(&mut managed3, Some(&cancelled)), Ok(None));
                assert!(!managed3.is_active());
                assert_eq!(reaps3.load(Ordering::Acquire), 1);

                // Case 4: Stream init cleanup retries and retains active managed ownership on failure.
                let init_err = io::Error::other("pipe thread spawn failed");
                let reaps4 = Arc::new(AtomicUsize::new(0));
                let init_child = FakeManagedChild::new(
                    vec![],
                    vec![Ok(Some(ProcessExit::Signaled))],
                    vec![Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")), Ok(())],
                    Arc::clone(&reaps4),
                );
                let mut managed4 = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        init_child,
                    )),
                    streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(2_000),
                    timeout,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert_eq!(
                    cleanup_managed_on_init_error(&mut managed4, &init_err),
                    ProcessError::IoFailed("pipe thread spawn failed".to_owned())
                );
                assert!(!managed4.is_active());
                assert_eq!(reaps4.load(Ordering::Acquire), 1);

                let reaps5 = Arc::new(AtomicUsize::new(0));
                let stuck_init_child = FakeManagedChild::new(
                    (0..MAX_SYNC_CLEANUP_RETRIES + 4)
                        .map(|_| Ok(LeaderPollStatus::Running))
                        .collect(),
                    vec![],
                    (0..=MAX_SYNC_CLEANUP_RETRIES + 1)
                        .map(|_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "EPERM")))
                        .collect(),
                    Arc::clone(&reaps5),
                );
                let mut managed5 = ManagedProcess {
                    lifecycle: super::super::super::ManagedLifecycle::Active(ActiveChild::Running(
                        stuck_init_child,
                    )),
                    streams: StreamSlots { stdin: None, stdout: None, stderr: None },
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(2_000),
                    timeout,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert!(matches!(
                    cleanup_managed_on_init_error(&mut managed5, &init_err),
                    ProcessError::UnconfirmedTermination(ref detail)
                        if detail.contains("pipe thread spawn failed")
                ));
                assert!(managed5.is_active());
                assert_eq!(reaps5.load(Ordering::Acquire), 0);
            }

            #[test]
            fn run_cancellable_with_timeout_preserves_custom_run_cancellable_override() {
                use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

                #[derive(Clone, Default)]
                struct CustomCancellableRunner {
                    run_calls: Arc<AtomicUsize>,
                    cancellable_calls: Arc<AtomicUsize>,
                }

                impl ProcessRunner for CustomCancellableRunner {
                    fn run(&mut self, _: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                        let _ = self.run_calls.fetch_add(1, Ordering::AcqRel);
                        Ok(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            "ran".to_owned(),
                            String::new(),
                        ))
                    }

                    fn run_cancellable(
                        &mut self,
                        _: &CommandSpec,
                        cancelled: &AtomicBool,
                    ) -> Result<Option<ProcessOutput>, ProcessError> {
                        let _ = self.cancellable_calls.fetch_add(1, Ordering::AcqRel);
                        // Simulate cancellation discovered after waiting for an internal resource.
                        cancelled.store(true, Ordering::Release);
                        if cancelled.load(Ordering::Acquire) {
                            return Ok(None);
                        }
                        Ok(None)
                    }
                }

                let checked = sample_spec("/bin/sh", &["-c", "echo ok"], "").map(|spec| {
                    let mut custom = CustomCancellableRunner::default();
                    let flag = AtomicBool::new(false);
                    assert_eq!(
                        custom.run_cancellable_with_timeout(
                            &spec,
                            CliTimeoutSecs::const_new::<5>(),
                            &flag,
                        ),
                        Ok(None)
                    );
                    assert_eq!(custom.cancellable_calls.load(Ordering::Acquire), 1);
                    assert_eq!(custom.run_calls.load(Ordering::Acquire), 0);

                    // StdProcessRunner::run_cancellable_with_timeout still enforces timeout and cancel.
                    let mut std_runner = StdProcessRunner::new();
                    let cancelled = AtomicBool::new(true);
                    assert_eq!(
                        std_runner.run_cancellable_with_timeout(
                            &spec,
                            CliTimeoutSecs::const_new::<1>(),
                            &cancelled,
                        ),
                        Ok(None)
                    );
                    let live = AtomicBool::new(false);
                    let out = std_runner.run_cancellable_with_timeout(
                        &spec,
                        CliTimeoutSecs::const_new::<5>(),
                        &live,
                    );
                    assert_eq!(
                        out,
                        Ok(Some(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            "ok\n".to_owned(),
                            String::new()
                        )))
                    );
                });
                assert_eq!(checked, Some(()));
            }

            #[derive(Debug, Clone, Copy, PartialEq, Eq)]
            enum PidProbeOutcome {
                Alive,
                ConfirmedAbsent,
                Inconclusive,
            }

            fn classify_kill_zero_probe(success: bool, stderr: &str) -> PidProbeOutcome {
                if success {
                    PidProbeOutcome::Alive
                } else if stderr.contains("No such process") {
                    PidProbeOutcome::ConfirmedAbsent
                } else {
                    PidProbeOutcome::Inconclusive
                }
            }

            fn parse_descendant_marker_pid(pid_text: &str) -> Option<u32> {
                pid_text.trim().parse::<u32>().ok().filter(|&pid| pid > 0)
            }

            fn assert_descendant_marker_dead(marker: &std::path::Path, context: &str) {
                use std::fs;
                use std::process::{Command, Stdio};

                let pid_text = fs::read_to_string(marker);
                assert!(
                    pid_text.is_ok(),
                    "missing descendant PID marker {} ({context}): {pid_text:?}",
                    marker.display()
                );
                let parsed = pid_text.ok().and_then(|raw| parse_descendant_marker_pid(&raw));
                assert!(
                    parsed.is_some(),
                    "malformed descendant PID marker {} ({context})",
                    marker.display()
                );
                if let Some(descendant_pid) = parsed {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    let mut last_outcome = PidProbeOutcome::Alive;
                    while Instant::now() < deadline {
                        let output = Command::new("/bin/kill")
                            .env_clear()
                            .args(["-0", &descendant_pid.to_string()])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::piped())
                            .output();
                        last_outcome = match output {
                            Ok(out) => {
                                let stderr = String::from_utf8_lossy(&out.stderr);
                                classify_kill_zero_probe(out.status.success(), &stderr)
                            }
                            Err(_) => PidProbeOutcome::Inconclusive,
                        };
                        if last_outcome == PidProbeOutcome::ConfirmedAbsent {
                            break;
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                    assert_eq!(
                        last_outcome,
                        PidProbeOutcome::ConfirmedAbsent,
                        "descendant PID {descendant_pid} was not confirmed absent ({context})"
                    );
                }
            }

            #[test]
            fn kills_hung_child_and_descendant_group_when_wall_clock_timeout_expires() {
                use std::fs;

                // Validate strict probe classification: EPERM and empty stderr are inconclusive,
                // never mistaken for confirmed absence.
                assert_eq!(classify_kill_zero_probe(true, ""), PidProbeOutcome::Alive);
                assert_eq!(
                    classify_kill_zero_probe(false, "kill: 123: No such process\n"),
                    PidProbeOutcome::ConfirmedAbsent
                );
                assert_eq!(
                    classify_kill_zero_probe(false, "kill: 123: Operation not permitted\n"),
                    PidProbeOutcome::Inconclusive
                );
                assert_eq!(classify_kill_zero_probe(false, ""), PidProbeOutcome::Inconclusive);
                assert_eq!(parse_descendant_marker_pid("42\n"), Some(42));
                assert_eq!(parse_descendant_marker_pid("0\n"), None);
                assert_eq!(parse_descendant_marker_pid(""), None);
                assert_eq!(parse_descendant_marker_pid("not-a-pid"), None);

                let timeout = CliTimeoutSecs::const_new::<1>();
                let mut runner = StdProcessRunner::new().with_timeout(timeout);
                let marker_file = std::env::temp_dir()
                    .join(format!("symbiote-timeout-descendant-pid-{}", std::process::id()));
                drop(fs::remove_file(&marker_file));

                let script = format!("sleep 30 & echo $! > '{}'; wait", marker_file.display());
                let checked = sample_spec("/bin/sh", &["-c", &script], "").map(|spec| {
                    let started = Instant::now();
                    let run_out = runner.run(&spec);
                    assert!(
                        started.elapsed() < Duration::from_secs(6),
                        "StdProcessRunner::run hung past wall-clock timeout"
                    );
                    assert_eq!(run_out, Err(ProcessError::TimedOut { timeout }));
                    assert_descendant_marker_dead(&marker_file, "wall-clock timeout run");

                    // Also verify spawn_with_timeout enforces the tighter per-call timeout.
                    drop(fs::remove_file(&marker_file));
                    let mut long_runner = StdProcessRunner::new();
                    let spawned = long_runner.spawn_with_timeout(&spec, timeout);
                    assert!(spawned.is_ok());
                    if let Ok(mut handle) = spawned {
                        let poll_started = Instant::now();
                        let wait_out = poll_until_done(&mut handle, Duration::from_secs(6));
                        assert!(poll_started.elapsed() < Duration::from_secs(6));
                        assert_eq!(wait_out, Err(ProcessError::TimedOut { timeout }));
                        assert_descendant_marker_dead(
                            &marker_file,
                            "wall-clock timeout spawn_with_timeout",
                        );
                    }
                });
                drop(fs::remove_file(&marker_file));
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn does_not_hang_when_background_descendant_holds_stdout_and_stderr_open() {
                use std::fs;

                let mut runner = StdProcessRunner::new();
                let marker_file = std::env::temp_dir()
                    .join(format!("symbiote-drain-descendant-pid-{}", std::process::id()));
                drop(fs::remove_file(&marker_file));
                let script = format!("echo ok; sleep 30 & echo $! > '{}'", marker_file.display());
                let checked = sample_spec("/bin/sh", &["-c", &script], "").map(|spec| {
                    let run_started = Instant::now();
                    let run_out = runner.run(&spec);
                    assert!(
                        run_started.elapsed() < Duration::from_secs(5),
                        "StdProcessRunner::run hung waiting for background pipe holder"
                    );
                    assert_eq!(
                        run_out,
                        Ok(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            "ok\n".to_owned(),
                            String::new()
                        ))
                    );
                    assert_descendant_marker_dead(&marker_file, "completion drain run");

                    drop(fs::remove_file(&marker_file));
                    let spawn_started = Instant::now();
                    let spawned = runner.spawn(&spec);
                    assert!(spawned.is_ok());
                    if let Ok(mut handle) = spawned {
                        let wait_out = poll_until_done(&mut handle, Duration::from_secs(5));
                        assert!(
                            spawn_started.elapsed() < Duration::from_secs(5),
                            "StdSpawnedProcess::try_wait hung waiting for background pipe holder"
                        );
                        assert_eq!(
                            wait_out,
                            Ok(ProcessOutput::new(
                                ProcessExit::SUCCESS,
                                "ok\n".to_owned(),
                                String::new()
                            ))
                        );
                        assert_descendant_marker_dead(&marker_file, "completion drain spawn");
                    }
                });
                drop(fs::remove_file(&marker_file));
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn stream_reader_handles_interrupts_errors_disconnects_and_dropped_receiver() {
                use std::io;
                use std::sync::mpsc;

                use super::super::super::{
                    OutputStreamSlot, StreamChunk, read_bounded_stream_chunks,
                };

                struct ScriptedReader {
                    steps: std::collections::VecDeque<io::Result<Vec<u8>>>,
                }
                impl io::Read for ScriptedReader {
                    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                        match self.steps.pop_front() {
                            Some(Ok(bytes)) => {
                                let n = bytes.len().min(buf.len());
                                buf[..n].copy_from_slice(&bytes[..n]);
                                Ok(n)
                            }
                            Some(Err(err)) => Err(err),
                            None => Ok(0),
                        }
                    }
                }

                // Interrupted read retries and captures subsequent bytes until EOF.
                let (tx, rx) = mpsc::channel::<StreamChunk>();
                let reader = ScriptedReader {
                    steps: std::collections::VecDeque::from([
                        Err(io::Error::new(io::ErrorKind::Interrupted, "EINTR")),
                        Ok(b"hi".to_vec()),
                    ]),
                };
                read_bounded_stream_chunks(reader, 16, &tx);
                let mut slot = OutputStreamSlot::pending(rx);
                assert_eq!(slot.poll("stdout"), Ok(true));
                assert_eq!(slot.take_bytes(), b"hi");

                // Non-interrupted I/O error surfaces through OutputStreamSlot::poll.
                let (tx_err, rx_err) = mpsc::channel::<StreamChunk>();
                let err_reader = ScriptedReader {
                    steps: std::collections::VecDeque::from([Err(io::Error::other("read boom"))]),
                };
                read_bounded_stream_chunks(err_reader, 16, &tx_err);
                let mut err_slot = OutputStreamSlot::pending(rx_err);
                assert!(matches!(
                    err_slot.poll("stderr"),
                    Err(ProcessError::IoFailed(ref detail)) if detail.contains("read boom")
                ));

                // Dropping receiver causes reader to exit cleanly without panicking.
                let (tx_drop, rx_drop) = mpsc::channel::<StreamChunk>();
                drop(rx_drop);
                let drop_reader = ScriptedReader {
                    steps: std::collections::VecDeque::from([Ok(b"ignored".to_vec())]),
                };
                read_bounded_stream_chunks(drop_reader, 16, &tx_drop);

                // Disconnected sender without Eof reports stream thread disconnected.
                let (tx_disc, rx_disc) = mpsc::channel::<StreamChunk>();
                drop(tx_disc);
                let mut disc_slot = OutputStreamSlot::pending(rx_disc);
                assert!(matches!(
                    disc_slot.poll("stdout"),
                    Err(ProcessError::IoFailed(ref detail)) if detail.contains("disconnected")
                ));
            }

            #[test]
            fn execute_group_kill_handles_esrch_and_permission_denied_branches() {
                use std::io;

                use super::super::super::{GroupKillOutcome, execute_group_kill};

                struct ScriptedKillChild {
                    group_outcome: io::Result<GroupKillOutcome>,
                    direct_outcome: io::Result<()>,
                    zombie_probe: io::Result<bool>,
                    direct_kills: usize,
                    zombie_probes: usize,
                }

                impl ManagedChildPort for ScriptedKillChild {
                    fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
                        Ok(LeaderPollStatus::Running)
                    }
                    fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
                        Ok(Some(ProcessExit::Signaled))
                    }
                    fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
                        match &self.group_outcome {
                            Ok(outcome) => Ok(*outcome),
                            Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
                        }
                    }
                    fn kill_direct_child(&mut self) -> io::Result<()> {
                        self.direct_kills += 1;
                        match &self.direct_outcome {
                            Ok(()) => Ok(()),
                            Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
                        }
                    }
                    fn probe_group_has_only_zombies(&mut self) -> io::Result<bool> {
                        self.zombie_probes += 1;
                        match &self.zombie_probe {
                            Ok(val) => Ok(*val),
                            Err(err) => Err(io::Error::new(err.kind(), err.to_string())),
                        }
                    }
                    fn adopt_orphan_on_drop(&self) -> bool {
                        false
                    }
                }

                // ESRCH must still invoke direct child kill.
                let mut esrch_child = ScriptedKillChild {
                    group_outcome: Ok(GroupKillOutcome::NoSuchProcessGroup),
                    direct_outcome: Ok(()),
                    zombie_probe: Ok(false),
                    direct_kills: 0,
                    zombie_probes: 0,
                };
                assert!(execute_group_kill(&mut esrch_child).is_ok());
                assert_eq!(esrch_child.direct_kills, 1);
                assert_eq!(esrch_child.zombie_probes, 0);

                // EPERM with zombie-only probe returning Ok(true) succeeds without direct kill.
                let mut zombie_eperm = ScriptedKillChild {
                    group_outcome: Ok(GroupKillOutcome::PermissionDenied),
                    direct_outcome: Ok(()),
                    zombie_probe: Ok(true),
                    direct_kills: 0,
                    zombie_probes: 0,
                };
                assert!(execute_group_kill(&mut zombie_eperm).is_ok());
                assert_eq!(zombie_eperm.direct_kills, 0);
                assert_eq!(zombie_eperm.zombie_probes, 1);

                // EPERM with live members (Ok(false)) or probe error fails closed.
                let mut live_eperm = ScriptedKillChild {
                    group_outcome: Ok(GroupKillOutcome::PermissionDenied),
                    direct_outcome: Ok(()),
                    zombie_probe: Ok(false),
                    direct_kills: 0,
                    zombie_probes: 0,
                };
                assert_eq!(
                    execute_group_kill(&mut live_eperm).err().map(|err| err.kind()),
                    Some(io::ErrorKind::PermissionDenied)
                );

                let mut err_eperm = ScriptedKillChild {
                    group_outcome: Ok(GroupKillOutcome::PermissionDenied),
                    direct_outcome: Ok(()),
                    zombie_probe: Err(io::Error::other("ps unavailable")),
                    direct_kills: 0,
                    zombie_probes: 0,
                };
                assert_eq!(
                    execute_group_kill(&mut err_eperm).err().map(|err| err.kind()),
                    Some(io::ErrorKind::PermissionDenied)
                );
            }

            #[test]
            fn reaped_leader_state_completes_and_confirms_without_extra_reap() {
                use std::sync::atomic::AtomicUsize;

                use super::super::super::{
                    ActiveChild, ChildReapState, ManagedLifecycle, ManagedProcess,
                    OutputStreamSlot, POST_EXIT_STREAM_DRAIN_GRACE_MS, StreamSlots,
                };

                // 1. LeaderPollStatus::Reaped completes via try_wait with no extra reap call.
                let reap_calls = Arc::new(AtomicUsize::new(0));
                let child = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::Reaped(ProcessExit::SUCCESS))],
                    vec![],
                    vec![],
                    Arc::clone(&reap_calls),
                );
                let mut managed = ManagedProcess {
                    lifecycle: ManagedLifecycle::Active(ActiveChild::Running(child)),
                    streams: StreamSlots {
                        stdin: None,
                        stdout: Some(OutputStreamSlot::ready_ok(b"reaped-ok".to_vec())),
                        stderr: Some(OutputStreamSlot::ready_ok(Vec::new())),
                    },
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert_eq!(
                    managed.try_wait(),
                    Ok(Some(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        "reaped-ok".to_owned(),
                        String::new()
                    )))
                );
                assert_eq!(reap_calls.load(std::sync::atomic::Ordering::Acquire), 0);

                // 2. poll_stop_status recognizes LeaderPollStatus::Reaped immediately.
                let child_poll = FakeManagedChild::new(
                    vec![Ok(LeaderPollStatus::Reaped(ProcessExit::Signaled))],
                    vec![],
                    vec![],
                    Arc::clone(&reap_calls),
                );
                let mut managed_poll = ManagedProcess {
                    lifecycle: ManagedLifecycle::Active(ActiveChild::Running(child_poll)),
                    streams: StreamSlots::empty(),
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert!(managed_poll.poll_stop_status().is_confirmed());

                // 3. FullyReaped draining state confirms on both kill() and poll_stop_status().
                let child_fully =
                    FakeManagedChild::new(vec![], vec![], vec![], Arc::clone(&reap_calls));
                let mut managed_fully_kill = ManagedProcess {
                    lifecycle: ManagedLifecycle::Active(ActiveChild::Draining {
                        child: child_fully,
                        exited_at: MonotonicInstant::ZERO,
                        reap_state: ChildReapState::FullyReaped(ProcessExit::SUCCESS),
                    }),
                    streams: StreamSlots::empty(),
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert_eq!(managed_fully_kill.kill(), Ok(()));

                let child_fully_poll =
                    FakeManagedChild::new(vec![], vec![], vec![], Arc::clone(&reap_calls));
                let mut managed_fully_poll = ManagedProcess {
                    lifecycle: ManagedLifecycle::Active(ActiveChild::Draining {
                        child: child_fully_poll,
                        exited_at: MonotonicInstant::ZERO,
                        reap_state: ChildReapState::FullyReaped(ProcessExit::SUCCESS),
                    }),
                    streams: StreamSlots::empty(),
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                assert!(managed_fully_poll.poll_stop_status().is_confirmed());
            }

            #[test]
            fn non_adopting_child_drop_transitions_to_orphan_adopted_without_spawning_thread() {
                use std::io;

                use super::super::super::{
                    ActiveChild, ManagedLifecycle, ManagedProcess, POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    StreamSlots,
                };

                struct NonAdoptingUnkillableChild;

                impl ManagedChildPort for NonAdoptingUnkillableChild {
                    fn poll_leader_state(&mut self) -> io::Result<LeaderPollStatus> {
                        Ok(LeaderPollStatus::Running)
                    }
                    fn try_wait_exit(&mut self) -> io::Result<Option<ProcessExit>> {
                        Ok(None)
                    }
                    fn kill_process_group(&mut self) -> io::Result<GroupKillOutcome> {
                        Err(io::Error::other("simulated permanent kill failure"))
                    }
                    fn kill_direct_child(&mut self) -> io::Result<()> {
                        Err(io::Error::other("simulated permanent kill failure"))
                    }
                    fn adopt_orphan_on_drop(&self) -> bool {
                        false
                    }
                }

                let mut managed_drop = ManagedProcess {
                    lifecycle: ManagedLifecycle::Active(ActiveChild::Running(
                        NonAdoptingUnkillableChild,
                    )),
                    streams: StreamSlots::empty(),
                    clock: ManualClock::new(),
                    deadline: MonotonicInstant::from_millis(60_000),
                    timeout: CliTimeoutSecs::DEFAULT,
                    post_exit_grace_ms: POST_EXIT_STREAM_DRAIN_GRACE_MS,
                    leader_probe_interval_ms: 0,
                    last_leader_probe: None,
                };
                managed_drop.abort_or_adopt_on_drop();
                assert!(!managed_drop.is_active());
                assert_eq!(managed_drop.poll_stop_status(), ProcessStopStatus::Inconclusive);
            }
        }
    }

    mod threaded_process_spawner {
        use super::*;

        mod with_clock {
            use super::*;

            #[test]
            fn deducts_worker_scheduling_budget_from_injected_clock() {
                let clock = Arc::new(ManualClock::new());
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout("ok");
                let spawner = ThreadedProcessSpawner::with_clock(fake, Arc::clone(&clock));
                assert_eq!(spawner.clock().now(), MonotonicInstant::ZERO);
            }
        }

        mod clock {
            use super::*;

            #[test]
            fn borrows_injected_clock() {
                let clock = Arc::new(ManualClock::new());
                let _ = clock.advance_millis(42);
                let spawner = ThreadedProcessSpawner::with_clock(
                    FakeProcessRunner::new(),
                    Arc::clone(&clock),
                );
                assert_eq!(spawner.clock().now(), MonotonicInstant::from_millis(42));
            }
        }

        #[derive(Clone)]
        struct BarrierRunner {
            barrier: Arc<Barrier>,
            gate_rx: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
            recorded: Arc<Mutex<Vec<String>>>,
        }

        impl ProcessRunner for BarrierRunner {
            fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                if let Ok(mut guard) = self.recorded.lock() {
                    guard.push(spec.program.as_str().to_owned());
                }
                let _ = self.barrier.wait();
                if let Ok(guard) = self.gate_rx.lock()
                    && let Some(rx) = guard.as_ref()
                {
                    let _ = rx.recv();
                }
                Ok(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    spec.stdin.as_str().to_owned(),
                    String::new(),
                ))
            }
        }

        #[test]
        fn runs_two_commands_concurrently_stays_non_blocking_and_supports_kill() {
            let barrier = Arc::new(Barrier::new(2));
            let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
            let recorded = Arc::new(Mutex::new(Vec::new()));
            let runner = BarrierRunner {
                barrier,
                gate_rx: Arc::new(Mutex::new(Some(gate_rx))),
                recorded: Arc::clone(&recorded),
            };

            let mut spawner = ThreadedProcessSpawner::new(runner);
            let _ = spawner.runner();
            let _ = spawner.runner_mut();

            let checked = sample_spec("cli-a", &[], "payload-a")
                .zip(sample_spec("cli-b", &[], "payload-b"))
                .map(|(spec_a, spec_b)| {
                    let h1 = spawner.spawn(&spec_a);
                    let h2 = spawner.spawn(&spec_b);
                    assert!(h1.is_ok());
                    assert!(h2.is_ok());

                    if let (Ok(mut handle_a), Ok(mut handle_b)) = (h1, h2) {
                        assert!(!handle_a.is_cancelled());
                        // Both threads are still gated until we release gate_tx.
                        assert_eq!(handle_a.try_wait(), Ok(None));
                        assert_eq!(handle_b.try_wait(), Ok(None));

                        // Release the gate so both threads can complete after passing the barrier.
                        drop(gate_tx);

                        let out_a = poll_until_done(&mut handle_a, Duration::from_secs(5));
                        let out_b = poll_until_done(&mut handle_b, Duration::from_secs(5));
                        assert_eq!(out_a.as_ref().map(|o| o.stdout.as_str()), Ok("payload-a"));
                        assert_eq!(out_b.as_ref().map(|o| o.stdout.as_str()), Ok("payload-b"));
                        assert!(handle_a.try_wait().is_err());
                    }

                    // Verify kill marks handle cancelled and only confirms stopped once
                    // the worker thread has actually exited.
                    let mut single_spawner = ThreadedProcessSpawner::new(FakeProcessRunner::new());
                    if let Ok(mut handle) = single_spawner.spawn(&spec_a) {
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while handle.kill().is_err() {
                            assert!(
                                Instant::now() < deadline,
                                "timed out waiting for cancelled worker thread to exit"
                            );
                            thread::sleep(Duration::from_millis(1));
                        }
                        assert!(handle.is_cancelled());
                        assert!(handle.poll_stop_status().is_confirmed());
                        assert!(handle.try_wait().is_err());
                        assert!(handle.retain_resource(Box::new(42u8)).is_some());
                    }
                });
            assert_eq!(checked, Some(()));
            assert_eq!(recorded.lock().map(|g| g.len()).ok(), Some(2));
        }

        #[test]
        fn advances_fake_process_runner_queue_and_records_specs_without_aliasing_clones() {
            let mut base_fake = FakeProcessRunner::new();
            base_fake.push_stdout("A");
            base_fake.push_stdout("B");
            let mut sync_clone = base_fake.clone();

            let mut spawner = ThreadedProcessSpawner::new(base_fake);
            let checked = sample_spec("cli-1", &[], "first")
                .zip(sample_spec("cli-2", &[], "second"))
                .map(|(spec_1, spec_2)| {
                    if let Ok(mut handle_1) = spawner.spawn(&spec_1) {
                        assert_eq!(
                            poll_until_done(&mut handle_1, Duration::from_secs(5))
                                .as_ref()
                                .map(|o| o.stdout.as_str()),
                            Ok("A")
                        );
                    }
                    if let Ok(mut handle_2) = spawner.spawn(&spec_2) {
                        assert_eq!(
                            poll_until_done(&mut handle_2, Duration::from_secs(5))
                                .as_ref()
                                .map(|o| o.stdout.as_str()),
                            Ok("B")
                        );
                    }
                    assert_eq!(spawner.runner().remaining(), 0);
                    assert_eq!(spawner.runner().recorded(), &[spec_1.clone(), spec_2.clone()]);

                    // Deep-copied clone remains completely independent of the threaded spawner.
                    assert_eq!(sync_clone.remaining(), 2);
                    assert_eq!(sync_clone.recorded(), &[]);
                    assert_eq!(
                        sync_clone.run(&spec_1).as_ref().map(|o| o.stdout.as_str()),
                        Ok("A")
                    );
                    assert_eq!(
                        sync_clone.run(&spec_2).as_ref().map(|o| o.stdout.as_str()),
                        Ok("B")
                    );
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn shares_scripted_queue_and_recorded_specs_through_shared_runner() {
            let mut fake = FakeProcessRunner::new();
            fake.push_stdout("first-out");
            fake.push_stdout("second-out");
            let shared = super::super::SharedProcessRunner::new(fake);
            let mut spawner = ThreadedProcessSpawner::new(shared.clone());

            let checked = sample_spec("cli-1", &[], "a").zip(sample_spec("cli-2", &[], "b")).map(
                |(spec_1, spec_2)| {
                    let h1 = spawner.spawn(&spec_1);
                    let h2 = spawner.spawn(&spec_2);
                    assert!(h1.is_ok());
                    assert!(h2.is_ok());
                    if let (Ok(mut handle_1), Ok(mut handle_2)) = (h1, h2) {
                        let out_1 = poll_until_done(&mut handle_1, Duration::from_secs(5));
                        let out_2 = poll_until_done(&mut handle_2, Duration::from_secs(5));
                        let mut stdouts = vec![
                            out_1.map_or_default(|o| o.stdout),
                            out_2.map_or_default(|o| o.stdout),
                        ];
                        stdouts.sort();
                        assert_eq!(stdouts, vec!["first-out".to_owned(), "second-out".to_owned()]);
                    }
                },
            );
            assert_eq!(checked, Some(()));
            assert_eq!(shared.inspect(FakeProcessRunner::remaining), Ok(0));
            assert_eq!(shared.inspect(|runner| runner.recorded().len()), Ok(2));
        }

        #[test]
        fn returns_io_failed_when_shared_runner_lock_is_poisoned() {
            let shared = super::super::SharedProcessRunner::new(FakeProcessRunner::new());
            let poison_ref = shared.clone();
            drop(
                thread::spawn(move || {
                    drop(poison_ref.inspect(|runner| {
                        assert_eq!(runner.remaining(), usize::MAX);
                    }));
                })
                .join(),
            );

            let mut shared_runner = shared;
            let checked = sample_spec("cli-poison", &[], "").map(|spec| {
                assert!(matches!(
                    shared_runner.inspect(FakeProcessRunner::remaining),
                    Err(ProcessError::IoFailed(ref detail)) if detail.contains("poisoned")
                ));
                assert!(matches!(
                    shared_runner.run(&spec),
                    Err(ProcessError::IoFailed(ref detail)) if detail.contains("poisoned")
                ));
                let not_cancelled = std::sync::atomic::AtomicBool::new(false);
                assert!(matches!(
                    shared_runner.run_cancellable(&spec, &not_cancelled),
                    Err(ProcessError::IoFailed(ref detail)) if detail.contains("poisoned")
                ));
            });
            assert_eq!(checked, Some(()));
        }

        struct GatedSharedRunner {
            inner: FakeProcessRunner,
            gate: Option<(std::sync::mpsc::SyncSender<()>, std::sync::mpsc::Receiver<()>)>,
        }

        impl ProcessRunner for GatedSharedRunner {
            fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                if let Some((entered_tx, release_rx)) = self.gate.take() {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                }
                self.inner.run(spec)
            }
        }

        #[test]
        fn cancelled_work_waiting_on_shared_mutex_never_executes_after_unlock() {
            use std::sync::mpsc;

            let mut fake = FakeProcessRunner::new();
            fake.push_stdout("blocker-response");
            fake.push_stdout("first-response");
            fake.push_stdout("second-response");
            let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
            let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
            let (after_pre_lock_tx, after_pre_lock_rx) = mpsc::sync_channel::<()>(1);
            let shared = super::super::SharedProcessRunner::new(GatedSharedRunner {
                inner: fake,
                gate: Some((entered_tx, release_rx)),
            });
            let mut spawner = ThreadedProcessSpawner::new(shared.clone());

            let checked = sample_spec("cli-blocker", &[], "hold")
                .zip(sample_spec("cli-cancelled", &[], "skip"))
                .zip(sample_spec("cli-live", &[], "run"))
                .map(|((blocker_spec, cancelled_spec), live_spec)| {
                    let blocker_handle = spawner.spawn(&blocker_spec);
                    assert!(blocker_handle.is_ok());
                    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

                    // Install deterministic post-pre-lock-check signal before spawning the waiter.
                    shared.set_after_pre_lock_signal(after_pre_lock_tx);
                    let cancelled_handle = spawner.spawn(&cancelled_spec);
                    assert!(cancelled_handle.is_ok());
                    // Waiter has definitely passed the pre-lock cancellation check and is entering mutex.lock().
                    assert_eq!(after_pre_lock_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

                    if let (Ok(mut blocker), Ok(mut cancelled)) = (blocker_handle, cancelled_handle)
                    {
                        assert!(blocker.kill().is_err());
                        assert!(blocker.is_cancelled());
                        assert_eq!(
                            blocker.poll_stop_status(),
                            super::super::ProcessStopStatus::StillRunning
                        );
                        // Cancel the waiter while blocked on the mutex; blocker still holds lock so it stays StillRunning.
                        assert!(cancelled.kill().is_err());
                        assert!(cancelled.is_cancelled());
                        assert_eq!(
                            cancelled.poll_stop_status(),
                            super::super::ProcessStopStatus::StillRunning
                        );

                        let _ = release_tx.send(());

                        let deadline = Instant::now() + Duration::from_secs(5);
                        while !blocker.poll_stop_status().is_confirmed() {
                            assert!(Instant::now() < deadline);
                            thread::sleep(Duration::from_millis(1));
                        }
                        assert_eq!(blocker.kill(), Ok(()));

                        while !cancelled.poll_stop_status().is_confirmed() {
                            assert!(Instant::now() < deadline);
                            thread::sleep(Duration::from_millis(1));
                        }
                        assert_eq!(cancelled.kill(), Ok(()));
                    } else {
                        let _ = release_tx.send(());
                    }

                    let live_handle = spawner.spawn(&live_spec);
                    assert!(live_handle.is_ok());
                    if let Ok(mut handle) = live_handle {
                        let out = poll_until_done(&mut handle, Duration::from_secs(5));
                        assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("first-response"));
                    }

                    assert_eq!(
                        shared.inspect(|locked| {
                            (locked.inner.recorded().to_vec(), locked.inner.remaining())
                        }),
                        Ok((vec![blocker_spec, live_spec], 1))
                    );
                });
            assert_eq!(checked, Some(()));
        }

        struct DropGate {
            entered_tx: std::sync::mpsc::SyncSender<()>,
            release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        }

        impl Drop for DropGate {
            fn drop(&mut self) {
                let _ = self.entered_tx.send(());
                if let Ok(mut guard) = self.release_rx.lock()
                    && let Some(rx) = guard.take()
                {
                    let _ = rx.recv();
                }
            }
        }

        #[derive(Clone)]
        struct DropBlockingRunner {
            run_entered_tx: Option<std::sync::mpsc::SyncSender<()>>,
            return_output: Option<ProcessOutput>,
            _drop_gate: Option<Arc<DropGate>>,
            pending_gate: Arc<Mutex<Option<DropGate>>>,
        }

        impl ProcessRunner for DropBlockingRunner {
            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                Err(ProcessError::NoScriptedResponse)
            }

            fn prepare_threaded(&mut self, _spec: &CommandSpec) -> Self {
                let gate =
                    self.pending_gate.lock().ok().and_then(|mut slot| slot.take()).map(Arc::new);
                Self {
                    run_entered_tx: self.run_entered_tx.clone(),
                    return_output: self.return_output.clone(),
                    _drop_gate: gate,
                    pending_gate: Arc::new(Mutex::new(None)),
                }
            }

            fn run_cancellable(
                &mut self,
                _spec: &CommandSpec,
                cancelled: &std::sync::atomic::AtomicBool,
            ) -> Result<Option<ProcessOutput>, ProcessError> {
                if let Some(tx) = self.run_entered_tx.take() {
                    let _ = tx.send(());
                }
                if let Some(output) = self.return_output.clone() {
                    return Ok(Some(output));
                }
                while !cancelled.load(std::sync::atomic::Ordering::Acquire) {
                    thread::yield_now();
                }
                Ok(None)
            }
        }

        #[test]
        fn threaded_handle_waits_for_drop_completion_on_early_cancel_return() {
            use std::sync::mpsc;

            let checked = sample_spec("cli-drop-cancel", &[], "").map(|cancel_spec| {
                let (run_tx, run_rx) = mpsc::sync_channel::<()>(1);
                let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
                let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
                let runner = DropBlockingRunner {
                    run_entered_tx: Some(run_tx),
                    return_output: None,
                    _drop_gate: None,
                    pending_gate: Arc::new(Mutex::new(Some(DropGate {
                        entered_tx,
                        release_rx: Mutex::new(Some(release_rx)),
                    }))),
                };
                let mut spawner = ThreadedProcessSpawner::new(runner);
                let handle = spawner.spawn(&cancel_spec);
                assert!(handle.is_ok());
                if let Ok(mut h) = handle {
                    assert_eq!(run_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    assert!(h.kill().is_err());
                    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::StillRunning);
                    assert_eq!(h.try_wait(), Ok(None));
                    let _ = release_tx.send(());
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !h.poll_stop_status().is_confirmed() {
                        assert!(Instant::now() < deadline);
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(h.kill(), Ok(()));
                }
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn threaded_handle_waits_for_drop_completion_on_normal_result() {
            use std::sync::mpsc;

            let checked = sample_spec("cli-drop-ok", &[], "").map(|ok_spec| {
                let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
                let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
                let expected = ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    "after-drop".to_owned(),
                    String::new(),
                );
                let runner = DropBlockingRunner {
                    run_entered_tx: None,
                    return_output: Some(expected.clone()),
                    _drop_gate: None,
                    pending_gate: Arc::new(Mutex::new(Some(DropGate {
                        entered_tx,
                        release_rx: Mutex::new(Some(release_rx)),
                    }))),
                };
                let mut spawner = ThreadedProcessSpawner::new(runner);
                let handle = spawner.spawn(&ok_spec);
                assert!(handle.is_ok());
                if let Ok(mut h) = handle {
                    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    assert_eq!(h.try_wait(), Ok(None));
                    assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::StillRunning);
                    let _ = release_tx.send(());
                    let result = poll_until_done(&mut h, Duration::from_secs(5));
                    assert_eq!(result, Ok(expected));
                }
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn threaded_handle_poll_stays_nonblocking_during_tls_teardown() {
            use std::cell::RefCell;
            use std::sync::mpsc;

            thread_local! {
                static TLS_DROP_GATE: RefCell<Option<DropGate>> = const { RefCell::new(None) };
            }

            #[derive(Clone)]
            struct TlsDropBlockingRunner {
                pending_gate: Arc<Mutex<Option<DropGate>>>,
                output: ProcessOutput,
            }

            impl ProcessRunner for TlsDropBlockingRunner {
                fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    if let Some(gate) = self.pending_gate.lock().ok().and_then(|mut s| s.take()) {
                        TLS_DROP_GATE.with(|slot| {
                            *slot.borrow_mut() = Some(gate);
                        });
                    }
                    Ok(self.output.clone())
                }
            }

            // Also cover reaper early-exit path when the worker-handle channel closes unsent.
            let (dropped_tx, closed_rx) = mpsc::sync_channel::<thread::JoinHandle<()>>(1);
            let (unused_exited_tx, unused_exited_rx) = mpsc::sync_channel::<()>(1);
            drop(dropped_tx);
            super::super::reap_joined_worker(&closed_rx, &unused_exited_tx);
            assert!(unused_exited_rx.try_recv().is_err());

            let checked = sample_spec("cli-tls-drop", &[], "").map(|spec| {
                let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
                let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
                let expected = ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    "after-tls-drop".to_owned(),
                    String::new(),
                );
                let runner = TlsDropBlockingRunner {
                    pending_gate: Arc::new(Mutex::new(Some(DropGate {
                        entered_tx,
                        release_rx: Mutex::new(Some(release_rx)),
                    }))),
                    output: expected.clone(),
                };
                let mut spawner = ThreadedProcessSpawner::new(runner);
                let handle = spawner.spawn(&spec);
                assert!(handle.is_ok());
                if let Ok(mut h) = handle {
                    // Wait until the worker closure has already returned and entered TLS teardown.
                    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    // Polling from the same thread that owns release_tx MUST stay nonblocking.
                    assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::StillRunning);
                    assert_eq!(h.try_wait(), Ok(None));
                    assert!(h.kill().is_err());
                    let _ = release_tx.send(());
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !h.poll_stop_status().is_confirmed() {
                        assert!(Instant::now() < deadline);
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(h.kill(), Ok(()));
                }
            });
            assert_eq!(checked, Some(()));
        }

        #[derive(Clone)]
        struct BudgetSpyRunner {
            prepare_delay_ms: u64,
            observed_budget_ms: Arc<std::sync::atomic::AtomicU64>,
        }

        impl ProcessRunner for BudgetSpyRunner {
            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                Err(ProcessError::NoScriptedResponse)
            }

            fn prepare_threaded(&mut self, _spec: &CommandSpec) -> Self {
                if self.prepare_delay_ms > 0 {
                    thread::sleep(Duration::from_millis(self.prepare_delay_ms));
                }
                self.clone()
            }

            fn run_with_budget(
                &mut self,
                _spec: &CommandSpec,
                _timeout: CliTimeoutSecs,
                budget_ms: u64,
            ) -> Result<ProcessOutput, ProcessError> {
                self.observed_budget_ms.store(budget_ms, std::sync::atomic::Ordering::Release);
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new()))
            }

            fn run_cancellable_with_budget(
                &mut self,
                spec: &CommandSpec,
                timeout: CliTimeoutSecs,
                budget_ms: u64,
                _cancelled: &std::sync::atomic::AtomicBool,
            ) -> Result<Option<ProcessOutput>, ProcessError> {
                self.run_with_budget(spec, timeout, budget_ms).map(Some)
            }
        }

        #[test]
        fn threaded_spawner_and_mutex_deduct_setup_and_lock_wait_from_budget() {
            use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

            let checked = sample_spec("cli-budget", &[], "").map(|spec| {
                let limit = CliTimeoutSecs::const_new::<5>();

                // Case 1: Setup delay exhausts budget -> TimedOut without running.
                let observed_expired = Arc::new(AtomicU64::new(u64::MAX));
                let mut spawner_expired = ThreadedProcessSpawner::new(BudgetSpyRunner {
                    prepare_delay_ms: 35,
                    observed_budget_ms: Arc::clone(&observed_expired),
                });
                let handle = spawner_expired.spawn_with_budget(&spec, limit, 15);
                assert!(handle.is_ok());
                if let Ok(mut h) = handle {
                    assert_eq!(
                        poll_until_done(&mut h, Duration::from_secs(5)),
                        Err(ProcessError::TimedOut { timeout: limit })
                    );
                }
                assert_eq!(observed_expired.load(Ordering::Acquire), u64::MAX);

                // Case 2: Setup delay consumes part of budget -> inner sees reduced budget.
                let observed_reduced = Arc::new(AtomicU64::new(u64::MAX));
                let mut spawner_reduced = ThreadedProcessSpawner::new(BudgetSpyRunner {
                    prepare_delay_ms: 35,
                    observed_budget_ms: Arc::clone(&observed_reduced),
                });
                let handle2 = spawner_reduced.spawn_with_budget(&spec, limit, 500);
                assert!(handle2.is_ok());
                if let Ok(mut h) = handle2 {
                    assert!(poll_until_done(&mut h, Duration::from_secs(5)).is_ok());
                }
                let seen = observed_reduced.load(Ordering::Acquire);
                assert!(seen > 0 && seen <= 475, "expected deducted budget, got {seen}");

                // Case 3: Mutex wait consumes budget deterministically via injected ManualClock.
                let observed_mutex = Arc::new(AtomicU64::new(u64::MAX));
                let clock = Arc::new(ManualClock::new());
                let shared = super::super::SharedProcessRunner::new(BudgetSpyRunner {
                    prepare_delay_ms: 0,
                    observed_budget_ms: Arc::clone(&observed_mutex),
                })
                .with_test_clock(Arc::clone(&clock));
                let mut waiter = shared.clone();

                let hold_until_anchored =
                    |runner: super::super::SharedProcessRunner<BudgetSpyRunner>,
                     clk: Arc<ManualClock>,
                     advance_ms: u64| {
                        let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel::<()>(1);
                        let (anchored_tx, anchored_rx) = std::sync::mpsc::sync_channel::<()>(1);
                        runner.set_after_pre_lock_signal(anchored_tx);
                        let handle = thread::spawn(move || {
                            drop(runner.inspect(|_| {
                                let _ = locked_tx.send(());
                                assert_eq!(
                                    anchored_rx.recv_timeout(Duration::from_secs(5)),
                                    Ok(())
                                );
                                let _ = clk.advance_millis(advance_ms);
                            }));
                        });
                        assert_eq!(locked_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                        handle
                    };

                let holder = hold_until_anchored(shared.clone(), Arc::clone(&clock), 60);
                assert_eq!(
                    waiter.run_with_budget(&spec, limit, 15),
                    Err(ProcessError::TimedOut { timeout: limit })
                );
                assert_eq!(observed_mutex.load(Ordering::Acquire), u64::MAX);
                drop(holder.join());

                let holder2 = hold_until_anchored(shared.clone(), Arc::clone(&clock), 60);
                let cancel = AtomicBool::new(false);
                assert_eq!(
                    waiter.run_cancellable_with_budget(&spec, limit, 15, &cancel),
                    Err(ProcessError::TimedOut { timeout: limit })
                );
                assert_eq!(observed_mutex.load(Ordering::Acquire), u64::MAX);
                drop(holder2.join());

                // Uncontended call succeeds with full remaining budget.
                assert!(waiter.run_with_budget(&spec, limit, 200).is_ok());
                assert_eq!(observed_mutex.load(Ordering::Acquire), 200);
                assert!(waiter.run_cancellable_with_budget(&spec, limit, 200, &cancel).is_ok());
                assert_eq!(observed_mutex.load(Ordering::Acquire), 200);
            });
            assert_eq!(checked, Some(()));
        }

        #[derive(Clone)]
        struct CeilingBudgetSpyRunner {
            ceiling: Option<CliTimeoutSecs>,
            observed_budget_ms: Arc<std::sync::atomic::AtomicU64>,
        }

        impl ProcessRunner for CeilingBudgetSpyRunner {
            fn max_timeout(&self) -> Option<CliTimeoutSecs> {
                self.ceiling
            }

            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                Err(ProcessError::NoScriptedResponse)
            }

            fn run_with_budget(
                &mut self,
                _spec: &CommandSpec,
                _timeout: CliTimeoutSecs,
                budget_ms: u64,
            ) -> Result<ProcessOutput, ProcessError> {
                self.observed_budget_ms.store(budget_ms, std::sync::atomic::Ordering::Release);
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new()))
            }

            fn run_cancellable_with_budget(
                &mut self,
                spec: &CommandSpec,
                timeout: CliTimeoutSecs,
                budget_ms: u64,
                _cancelled: &std::sync::atomic::AtomicBool,
            ) -> Result<Option<ProcessOutput>, ProcessError> {
                self.run_with_budget(spec, timeout, budget_ms).map(Some)
            }
        }

        #[test]
        fn shortest_cli_limit_and_timeout_only_threaded_spawn_deduct_setup() {
            use std::sync::atomic::{AtomicU64, Ordering};

            let t1 = CliTimeoutSecs::const_new::<1>();
            let t2 = CliTimeoutSecs::const_new::<2>();
            let t5 = CliTimeoutSecs::const_new::<5>();
            assert_eq!(super::super::shortest_cli_limit(None, None, None), None);
            assert_eq!(super::super::shortest_cli_limit(Some(t5), None, None), Some((t5, 5_000)));
            assert_eq!(super::super::shortest_cli_limit(None, Some(t2), None), Some((t2, 2_000)));
            assert_eq!(
                super::super::shortest_cli_limit(Some(t5), Some(t2), None),
                Some((t2, 2_000))
            );
            assert_eq!(
                super::super::shortest_cli_limit(Some(t2), Some(t5), None),
                Some((t2, 2_000))
            );
            assert_eq!(
                super::super::shortest_cli_limit(Some(t2), None, Some(10_000)),
                Some((t2, 2_000))
            );
            assert_eq!(
                super::super::shortest_cli_limit(Some(t2), None, Some(500)),
                Some((t2, 500))
            );
            assert_eq!(
                super::super::shortest_cli_limit(None, None, Some(250)),
                Some((CliTimeoutSecs::DEFAULT, 250))
            );

            let checked = sample_spec("cli-timeout-anchor", &[], "").map(|spec| {
                let seen_timeout_only = Arc::new(AtomicU64::new(u64::MAX));
                let mut spawner = ThreadedProcessSpawner::new(BudgetSpyRunner {
                    prepare_delay_ms: 40,
                    observed_budget_ms: Arc::clone(&seen_timeout_only),
                });
                let h1 = spawner.spawn_with_timeout(&spec, t1);
                assert!(h1.is_ok());
                if let Ok(mut h) = h1 {
                    assert!(poll_until_done(&mut h, Duration::from_secs(5)).is_ok());
                }
                let got1 = seen_timeout_only.load(Ordering::Acquire);
                assert!(
                    got1 > 0 && got1 <= 975,
                    "expected deducted timeout-only budget, got {got1}"
                );

                let seen_clamped = Arc::new(AtomicU64::new(u64::MAX));
                let mut spawner2 = ThreadedProcessSpawner::new(BudgetSpyRunner {
                    prepare_delay_ms: 40,
                    observed_budget_ms: Arc::clone(&seen_clamped),
                });
                let h2 = spawner2.spawn_with_budget(&spec, t1, 10_000);
                assert!(h2.is_ok());
                if let Ok(mut h) = h2 {
                    assert!(poll_until_done(&mut h, Duration::from_secs(5)).is_ok());
                }
                let got2 = seen_clamped.load(Ordering::Acquire);
                assert!(got2 > 0 && got2 <= 975, "expected clamped budget, got {got2}");

                let seen_stop_budget = Arc::new(AtomicU64::new(u64::MAX));
                let mut spawner3 = ThreadedProcessSpawner::new(BudgetSpyRunner {
                    prepare_delay_ms: 40,
                    observed_budget_ms: Arc::clone(&seen_stop_budget),
                });
                let h3 = spawner3.spawn_with_stop_handle(&spec, None, Some(250));
                assert!(h3.is_ok());
                if let Ok(mut h) = h3 {
                    assert!(poll_until_done(&mut h, Duration::from_secs(5)).is_ok());
                }
                let got3 = seen_stop_budget.load(Ordering::Acquire);
                assert!(got3 > 0 && got3 <= 225, "expected stop-handle budget, got {got3}");
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn timeout_only_mutex_wait_deducts_and_expires_budget() {
            use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

            let t1 = CliTimeoutSecs::const_new::<1>();
            let t2 = CliTimeoutSecs::const_new::<2>();
            let checked = sample_spec("cli-mutex-timeout-anchor", &[], "").map(|spec| {
                let seen_mutex = Arc::new(AtomicU64::new(u64::MAX));
                let clock = Arc::new(ManualClock::new());
                let mut shared = super::super::SharedProcessRunner::new(CeilingBudgetSpyRunner {
                    ceiling: Some(t1),
                    observed_budget_ms: Arc::clone(&seen_mutex),
                })
                .with_test_clock(Arc::clone(&clock));
                let hold_and_advance = |runner: super::super::SharedProcessRunner<
                    CeilingBudgetSpyRunner,
                >,
                                        clk: Arc<ManualClock>,
                                        advance_ms: u64| {
                    let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel::<()>(1);
                    let (anchored_tx, anchored_rx) = std::sync::mpsc::sync_channel::<()>(1);
                    runner.set_after_pre_lock_signal(anchored_tx);
                    let handle = thread::spawn(move || {
                        drop(runner.inspect(|_| {
                            let _ = locked_tx.send(());
                            assert_eq!(anchored_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                            let _ = clk.advance_millis(advance_ms);
                        }));
                    });
                    assert_eq!(locked_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    handle
                };

                let holder = hold_and_advance(shared.clone(), Arc::clone(&clock), 45);
                assert!(shared.run(&spec).is_ok());
                drop(holder.join());
                assert_eq!(seen_mutex.load(Ordering::Acquire), 955);

                seen_mutex.store(u64::MAX, Ordering::Release);
                let holder2 = hold_and_advance(shared.clone(), Arc::clone(&clock), 45);
                let cancel = AtomicBool::new(false);
                assert!(shared.run_cancellable_with_timeout(&spec, t2, &cancel).is_ok());
                drop(holder2.join());
                assert_eq!(seen_mutex.load(Ordering::Acquire), 955);

                seen_mutex.store(u64::MAX, Ordering::Release);
                let holder3 = hold_and_advance(shared.clone(), Arc::clone(&clock), 1_000);
                assert_eq!(
                    shared.run_with_timeout(&spec, t1),
                    Err(ProcessError::TimedOut { timeout: t1 })
                );
                drop(holder3.join());
                assert_eq!(seen_mutex.load(Ordering::Acquire), u64::MAX);
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn std_process_runner_anchors_deadline_before_spawn() {
            use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

            #[derive(Clone)]
            struct SteppingClock {
                now_ms: Arc<AtomicU64>,
                reads: Arc<AtomicUsize>,
            }

            impl ClockPort for SteppingClock {
                fn now(&self) -> MonotonicInstant {
                    let _ = self.reads.fetch_add(1, Ordering::AcqRel);
                    let prev = self.now_ms.fetch_add(250, Ordering::AcqRel);
                    MonotonicInstant::from_millis(prev)
                }

                fn sleep(&self, _duration: Duration) {}
            }

            let checked = sample_spec("/bin/sh", &["-c", "sleep 5"], "")
                .zip(sample_spec("/nonexistent/symbiote-anchor-before-spawn-probe", &[], ""))
                .map(|(spec, missing_spec)| {
                    // 1. Failing spawn MUST still read the clock once before command.spawn() fails;
                    //    moving the anchor after spawn leaves reads == 0 and fails this assertion.
                    let fail_reads = Arc::new(AtomicUsize::new(0));
                    let fail_clock = SteppingClock {
                        now_ms: Arc::new(AtomicU64::new(100)),
                        reads: Arc::clone(&fail_reads),
                    };
                    let mut fail_runner = StdProcessRunner::with_clock(fail_clock);
                    assert!(matches!(
                        fail_runner.spawn_with_budget(
                            &missing_spec,
                            CliTimeoutSecs::const_new::<2>(),
                            200
                        ),
                        Err(ProcessError::SpawnFailed { .. })
                    ));
                    assert_eq!(fail_reads.load(Ordering::Acquire), 1);

                    // 2. Successful spawn anchors at 100 (+200 = 300) so post-spawn try_wait (350) times out.
                    let ok_reads = Arc::new(AtomicUsize::new(0));
                    let clock = SteppingClock {
                        now_ms: Arc::new(AtomicU64::new(100)),
                        reads: Arc::clone(&ok_reads),
                    };
                    let mut runner = StdProcessRunner::with_clock(clock);
                    let handle =
                        runner.spawn_with_budget(&spec, CliTimeoutSecs::const_new::<2>(), 200);
                    assert!(handle.is_ok());
                    assert_eq!(ok_reads.load(Ordering::Acquire), 1);
                    if let Ok(mut h) = handle {
                        assert_eq!(
                            h.try_wait(),
                            Err(ProcessError::TimedOut {
                                timeout: CliTimeoutSecs::const_new::<2>(),
                            })
                        );
                    }
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn threaded_handle_preserves_unconfirmed_stop_from_runner() {
            use std::sync::atomic::{AtomicU8, Ordering};

            struct FlippingStopHandle(Arc<AtomicU8>);

            impl SpawnedProcess for FlippingStopHandle {
                fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                    Ok(None)
                }

                fn kill(&mut self) -> Result<(), ProcessError> {
                    if self.0.load(Ordering::Acquire) >= 2 {
                        Ok(())
                    } else {
                        Err(ProcessError::IoFailed("EPERM".to_owned()))
                    }
                }

                fn poll_stop_status(&mut self) -> super::super::ProcessStopStatus {
                    match self.0.load(Ordering::Acquire) {
                        0 => super::super::ProcessStopStatus::StillRunning,
                        1 => super::super::ProcessStopStatus::Inconclusive,
                        _ => super::super::ProcessStopStatus::ConfirmedStopped(
                            super::super::ConfirmedTermination::from_reaped_group(
                                ContainmentTier::ProcessGroupOnly,
                                SessionEscapeStatus::UnverifiedProcessGroupOnly,
                            ),
                        ),
                    }
                }
            }

            #[derive(Clone)]
            struct UnconfirmedRunner {
                state: Arc<AtomicU8>,
            }

            impl ProcessRunner for UnconfirmedRunner {
                fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    Err(ProcessError::UnconfirmedTermination("EPERM".to_owned()))
                }

                fn run_with_stop_handle(
                    &mut self,
                    _spec: &CommandSpec,
                    _timeout: Option<CliTimeoutSecs>,
                    _budget_ms: Option<u64>,
                    _cancelled: Option<&std::sync::atomic::AtomicBool>,
                ) -> Result<Option<ProcessOutput>, super::super::ProcessFailure> {
                    Err(super::super::ProcessFailure::with_unconfirmed_stop(
                        ProcessError::UnconfirmedTermination("EPERM".to_owned()),
                        super::super::BoxedSpawnedProcess::new(Box::new(FlippingStopHandle(
                            Arc::clone(&self.state),
                        ))),
                    ))
                }
            }

            let checked = sample_spec("cli-unconfirmed", &[], "").map(|spec| {
                let state = Arc::new(AtomicU8::new(0));
                let runner = UnconfirmedRunner { state: Arc::clone(&state) };
                let mut spawner = ThreadedProcessSpawner::new(runner);
                let handle = spawner.spawn(&spec);
                assert!(handle.is_ok());
                if let Ok(mut h) = handle {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let err = loop {
                        match h.try_wait() {
                            Ok(None) => {
                                assert!(Instant::now() < deadline);
                                thread::sleep(Duration::from_millis(1));
                            }
                            other => break other,
                        }
                    };
                    assert!(matches!(err, Err(ProcessError::UnconfirmedTermination(_))));
                    // Subsequent try_wait still reports UnconfirmedTermination, not completed.
                    assert!(matches!(h.try_wait(), Err(ProcessError::UnconfirmedTermination(_))));
                    assert!(h.kill().is_err());
                    assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::StillRunning);
                    state.store(1, Ordering::Release);
                    assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::Inconclusive);
                    state.store(2, Ordering::Release);
                    assert_eq!(
                        h.poll_stop_status(),
                        super::super::ProcessStopStatus::ConfirmedStopped(
                            super::super::ConfirmedTermination::from_reaped_group(
                                ContainmentTier::ProcessGroupOnly,
                                SessionEscapeStatus::UnverifiedProcessGroupOnly,
                            )
                        )
                    );
                    assert_eq!(h.kill(), Ok(()));
                }
            });
            assert_eq!(checked, Some(()));
        }

        struct TaggedStopHandle {
            stopped: Arc<std::sync::atomic::AtomicBool>,
            kill_count: Arc<std::sync::atomic::AtomicU8>,
        }

        impl SpawnedProcess for TaggedStopHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(None)
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                let _ = self.kill_count.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                if self.stopped.load(std::sync::atomic::Ordering::Acquire) {
                    Ok(())
                } else {
                    Err(ProcessError::IoFailed("EPERM".to_owned()))
                }
            }

            fn poll_stop_status(&mut self) -> super::super::ProcessStopStatus {
                if self.stopped.load(std::sync::atomic::Ordering::Acquire) {
                    super::super::ProcessStopStatus::ConfirmedStopped(
                        super::super::ConfirmedTermination::from_reaped_group(
                            ContainmentTier::ProcessGroupOnly,
                            SessionEscapeStatus::UnverifiedProcessGroupOnly,
                        ),
                    )
                } else {
                    super::super::ProcessStopStatus::StillRunning
                }
            }
        }

        struct PairUnconfirmedRunner {
            stopped_a: Arc<std::sync::atomic::AtomicBool>,
            stopped_b: Arc<std::sync::atomic::AtomicBool>,
            kills_a: Arc<std::sync::atomic::AtomicU8>,
            kills_b: Arc<std::sync::atomic::AtomicU8>,
            a_done_tx: Option<std::sync::mpsc::SyncSender<()>>,
            b_done_tx: Option<std::sync::mpsc::SyncSender<()>>,
        }

        impl ProcessRunner for PairUnconfirmedRunner {
            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                Err(ProcessError::UnconfirmedTermination("pair".to_owned()))
            }

            fn run_with_stop_handle(
                &mut self,
                spec: &CommandSpec,
                _timeout: Option<CliTimeoutSecs>,
                _budget_ms: Option<u64>,
                _cancelled: Option<&std::sync::atomic::AtomicBool>,
            ) -> Result<Option<ProcessOutput>, super::super::ProcessFailure> {
                let is_a = spec.program.as_str() == "job-a";
                let (stopped, kill_count, tx, msg) = if is_a {
                    (&self.stopped_a, &self.kills_a, self.a_done_tx.take(), "job-a stuck")
                } else {
                    (&self.stopped_b, &self.kills_b, self.b_done_tx.take(), "job-b stuck")
                };
                if let Some(done_tx) = tx {
                    let _ = done_tx.send(());
                }
                Err(super::super::ProcessFailure::with_unconfirmed_stop(
                    ProcessError::UnconfirmedTermination(msg.to_owned()),
                    super::super::BoxedSpawnedProcess::new(Box::new(TaggedStopHandle {
                        stopped: Arc::clone(stopped),
                        kill_count: Arc::clone(kill_count),
                    })),
                ))
            }
        }

        #[test]
        fn shared_runner_never_swaps_unconfirmed_stop_handles_across_concurrent_jobs() {
            use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
            use std::sync::mpsc;

            let checked = sample_spec("job-a", &[], "").zip(sample_spec("job-b", &[], "")).map(
                |(spec_a, spec_b)| {
                    let stopped_a = Arc::new(AtomicBool::new(false));
                    let stopped_b = Arc::new(AtomicBool::new(false));
                    let kills_a = Arc::new(AtomicU8::new(0));
                    let kills_b = Arc::new(AtomicU8::new(0));
                    let (a_done_tx, a_done_rx) = mpsc::sync_channel::<()>(1);
                    let (b_done_tx, b_done_rx) = mpsc::sync_channel::<()>(1);
                    let shared = super::super::SharedProcessRunner::new(PairUnconfirmedRunner {
                        stopped_a: Arc::clone(&stopped_a),
                        stopped_b: Arc::clone(&stopped_b),
                        kills_a: Arc::clone(&kills_a),
                        kills_b: Arc::clone(&kills_b),
                        a_done_tx: Some(a_done_tx),
                        b_done_tx: Some(b_done_tx),
                    });
                    let mut spawner = ThreadedProcessSpawner::new(shared);
                    let handle_a = spawner.spawn(&spec_a);
                    assert!(handle_a.is_ok());
                    assert_eq!(a_done_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    let handle_b = spawner.spawn(&spec_b);
                    assert!(handle_b.is_ok());
                    assert_eq!(b_done_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

                    if let (Ok(mut a), Ok(mut b)) = (handle_a, handle_b) {
                        let deadline = Instant::now() + Duration::from_secs(5);
                        let err_b = loop {
                            match b.try_wait() {
                                Ok(None) => {
                                    assert!(Instant::now() < deadline);
                                    thread::sleep(Duration::from_millis(1));
                                }
                                other => break other,
                            }
                        };
                        let err_a = loop {
                            match a.try_wait() {
                                Ok(None) => {
                                    assert!(Instant::now() < deadline);
                                    thread::sleep(Duration::from_millis(1));
                                }
                                other => break other,
                            }
                        };
                        assert_eq!(
                            err_b,
                            Err(ProcessError::UnconfirmedTermination("job-b stuck".to_owned()))
                        );
                        assert_eq!(
                            err_a,
                            Err(ProcessError::UnconfirmedTermination("job-a stuck".to_owned()))
                        );

                        stopped_a.store(true, Ordering::Release);
                        assert!(b.kill().is_err());
                        assert_eq!(kills_b.load(Ordering::Acquire), 1);
                        assert_eq!(kills_a.load(Ordering::Acquire), 0);
                        assert_eq!(
                            b.poll_stop_status(),
                            super::super::ProcessStopStatus::StillRunning
                        );
                        assert_eq!(
                            a.poll_stop_status(),
                            super::super::ProcessStopStatus::ConfirmedStopped(
                                super::super::ConfirmedTermination::from_reaped_group(
                                    ContainmentTier::ProcessGroupOnly,
                                    SessionEscapeStatus::UnverifiedProcessGroupOnly,
                                )
                            )
                        );

                        stopped_b.store(true, Ordering::Release);
                        assert_eq!(
                            b.poll_stop_status(),
                            super::super::ProcessStopStatus::ConfirmedStopped(
                                super::super::ConfirmedTermination::from_reaped_group(
                                    ContainmentTier::ProcessGroupOnly,
                                    SessionEscapeStatus::UnverifiedProcessGroupOnly,
                                )
                            )
                        );
                    }
                },
            );
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn threaded_handle_retains_unconfirmed_termination_without_stop_handle() {
            use std::sync::mpsc;

            struct GatedNoHandleUnconfirmed {
                entered_tx: Option<mpsc::SyncSender<()>>,
                release_rx: Option<mpsc::Receiver<()>>,
            }

            impl ProcessRunner for GatedNoHandleUnconfirmed {
                fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                    if let Some(tx) = self.entered_tx.take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.release_rx.take() {
                        let _ = rx.recv();
                    }
                    Err(ProcessError::UnconfirmedTermination("cancelled race".to_owned()))
                }
            }

            // Case 1: FakeProcessRunner returns UnconfirmedTermination with no retained stop handle.
            let checked = sample_spec("cli-unconfirmed-no-handle", &[], "").map(|spec| {
                let mut fake = FakeProcessRunner::new();
                fake.push_error(ProcessError::UnconfirmedTermination("no handle".to_owned()));
                let mut spawner = ThreadedProcessSpawner::new(fake);
                let handle = spawner.spawn(&spec);
                assert!(handle.is_ok());
                if let Ok(mut h) = handle {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let err = loop {
                        match h.try_wait() {
                            Ok(None) => {
                                assert!(Instant::now() < deadline);
                                thread::sleep(Duration::from_millis(1));
                            }
                            other => break other,
                        }
                    };
                    assert_eq!(
                        err,
                        Err(ProcessError::UnconfirmedTermination("no handle".to_owned()))
                    );
                    assert!(matches!(h.try_wait(), Err(ProcessError::UnconfirmedTermination(_))));
                    assert!(matches!(h.kill(), Err(ProcessError::UnconfirmedTermination(_))));
                    assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::Inconclusive);
                }

                // Case 2: Cancellation arrives before outcome delivery; unconfirmed error is NOT suppressed.
                let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
                let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
                let shared = super::super::SharedProcessRunner::new(GatedNoHandleUnconfirmed {
                    entered_tx: Some(entered_tx),
                    release_rx: Some(release_rx),
                });
                let mut cancel_spawner = ThreadedProcessSpawner::new(shared);
                let handle2 = cancel_spawner.spawn(&spec);
                assert!(handle2.is_ok());
                if let Ok(mut h2) = handle2 {
                    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    assert!(h2.kill().is_err());
                    let _ = release_tx.send(());
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while h2.poll_stop_status() == super::super::ProcessStopStatus::StillRunning {
                        assert!(Instant::now() < deadline);
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(
                        h2.poll_stop_status(),
                        super::super::ProcessStopStatus::Inconclusive
                    );
                    assert!(matches!(h2.kill(), Err(ProcessError::UnconfirmedTermination(_))));
                }
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn run_cancellable_skips_execution_before_and_after_mutex_acquisition() {
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::sync::mpsc;

            let checked = sample_spec("cli-check", &[], "payload").map(|spec| {
                let mut plain = FakeProcessRunner::new();
                plain.push_stdout("never");
                let already_cancelled = AtomicBool::new(true);
                assert_eq!(plain.run_cancellable(&spec, &already_cancelled), Ok(None));
                assert_eq!(plain.recorded(), &[]);
                assert_eq!(plain.remaining(), 1);

                let shared = super::super::SharedProcessRunner::new(plain);
                {
                    let mut same_thread_clone = shared.clone();
                    // Pre-lock cancellation check returns without attempting to lock (no deadlock).
                    assert_eq!(
                        shared.inspect(|_| {
                            same_thread_clone.run_cancellable(&spec, &already_cancelled)
                        }),
                        Ok(Ok(None))
                    );
                }

                // Deterministically hit the post-lock cancellation check while mutex is held.
                let cancelled = Arc::new(AtomicBool::new(false));
                let (after_pre_lock_tx, after_pre_lock_rx) = mpsc::sync_channel::<()>(1);
                shared.set_after_pre_lock_signal(after_pre_lock_tx);
                let mut worker_runner = shared.clone();
                let worker_cancelled = Arc::clone(&cancelled);
                let worker_spec = spec;

                let join_out = shared.inspect(|_| {
                    let join = thread::spawn(move || {
                        worker_runner.run_cancellable(&worker_spec, &worker_cancelled)
                    });
                    assert_eq!(after_pre_lock_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    cancelled.store(true, Ordering::Release);
                    join
                });
                assert!(join_out.is_ok());
                if let Ok(join) = join_out {
                    assert_eq!(join.join().ok(), Some(Ok(None)));
                }
                assert_eq!(
                    shared.inspect(|locked| (locked.recorded().to_vec(), locked.remaining())),
                    Ok((Vec::new(), 1))
                );
            });
            assert_eq!(checked, Some(()));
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
            runner.push_output(ProcessOutput::new(
                ProcessExit::Exited(ExitCode::const_new::<2>()),
                String::new(),
                "bad".to_owned(),
            ));
            runner.push_error(ProcessError::IoFailed("pipe closed".to_owned()));
            assert_eq!(runner.remaining(), 3);

            let checked = sample_spec("agy", &["--sandbox"], "")
                .zip(sample_spec("codex", &["exec"], "prompt"))
                .zip(sample_spec("agy", &[], ""))
                .zip(sample_spec("agy", &["--extra"], ""))
                .map(|(((spec_a, spec_b), spec_c), spec_d)| {
                    assert_eq!(
                        runner.run(&spec_a),
                        Ok(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            "first".to_owned(),
                            String::new()
                        ))
                    );
                    assert_eq!(
                        runner.run(&spec_b),
                        Ok(ProcessOutput::new(
                            ProcessExit::Exited(ExitCode::const_new::<2>()),
                            String::new(),
                            "bad".to_owned()
                        ))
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

            let preloaded = FakeProcessRunner::with_responses([Ok(ProcessOutput::new(
                ProcessExit::SUCCESS,
                "pre".to_owned(),
                String::new(),
            ))]);
            assert_eq!(preloaded.remaining(), 1);
        }

        mod recorded_env_policies {
            use super::*;

            #[test]
            fn records_scoped_env_policies_in_call_order() {
                let mut runner = FakeProcessRunner::new();
                runner.push_stdout("one");
                runner.push_stdout("two");
                let policy_a = ChildEnvPolicy::network_proxy_and_ca();
                let policy_b = ChildEnvPolicy::codex_operational();
                let checked = sample_spec("curl", &[], "").zip(sample_spec("codex", &[], "")).map(
                    |(spec_a, spec_b)| {
                        let out_a =
                            runner.run_with_env_policy(&spec_a, &policy_a, None, None, None);
                        let out_b =
                            runner.run_with_env_policy(&spec_b, &policy_b, None, None, None);
                        assert_eq!(
                            out_a.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                            Some("one")
                        );
                        assert_eq!(
                            out_b.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                            Some("two")
                        );
                        assert_eq!(runner.recorded_env_policies(), &[policy_a, policy_b]);
                    },
                );
                assert_eq!(checked, Some(()));
            }
        }
    }

    mod boxed_spawned_process {
        use super::super::{BoxedSpawnedProcess, ProcessStopStatus};
        use super::*;

        struct StubHandle {
            wait_result: Result<Option<ProcessOutput>, ProcessError>,
            kill_result: Result<(), ProcessError>,
            stop_status: ProcessStopStatus,
            consume_resource: bool,
        }

        impl SpawnedProcess for StubHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                self.wait_result.clone()
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                self.kill_result.clone()
            }

            fn poll_stop_status(&mut self) -> ProcessStopStatus {
                self.stop_status.clone()
            }

            fn retain_resource(
                &mut self,
                resource: Box<dyn core::any::Any + Send>,
            ) -> Option<Box<dyn core::any::Any + Send>> {
                if self.consume_resource { None } else { Some(resource) }
            }
        }

        mod new {
            use super::*;

            #[test]
            fn wraps_dynamic_spawned_process_and_formats_debug() {
                let boxed = BoxedSpawnedProcess::new(Box::new(StubHandle {
                    wait_result: Ok(None),
                    kill_result: Ok(()),
                    stop_status: ProcessStopStatus::StillRunning,
                    consume_resource: false,
                }));
                assert!(format!("{boxed:?}").contains("BoxedSpawnedProcess"));
            }
        }

        mod spawned_process {
            use super::*;

            mod try_wait {
                use super::*;

                #[test]
                fn delegates_try_wait_to_inner_handle() {
                    let expected =
                        ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new());
                    let mut boxed = BoxedSpawnedProcess::new(Box::new(StubHandle {
                        wait_result: Ok(Some(expected.clone())),
                        kill_result: Ok(()),
                        stop_status: ProcessStopStatus::ConfirmedStopped(
                            super::super::super::super::ConfirmedTermination::from_reaped_group(
                                ContainmentTier::ProcessGroupOnly,
                                SessionEscapeStatus::UnverifiedProcessGroupOnly,
                            ),
                        ),
                        consume_resource: false,
                    }));
                    assert_eq!(boxed.try_wait(), Ok(Some(expected)));
                }
            }

            mod kill {
                use super::*;

                #[test]
                fn delegates_kill_to_inner_handle() {
                    let mut boxed = BoxedSpawnedProcess::new(Box::new(StubHandle {
                        wait_result: Ok(None),
                        kill_result: Err(ProcessError::IoFailed("eperm".to_owned())),
                        stop_status: ProcessStopStatus::Inconclusive,
                        consume_resource: false,
                    }));
                    assert_eq!(boxed.kill(), Err(ProcessError::IoFailed("eperm".to_owned())));
                }
            }

            mod poll_stop_status {
                use super::*;

                #[test]
                fn delegates_poll_stop_status_to_inner_handle() {
                    let mut boxed = BoxedSpawnedProcess::new(Box::new(StubHandle {
                        wait_result: Ok(None),
                        kill_result: Ok(()),
                        stop_status: ProcessStopStatus::Inconclusive,
                        consume_resource: false,
                    }));
                    assert_eq!(boxed.poll_stop_status(), ProcessStopStatus::Inconclusive);
                }
            }

            mod retain_resource {
                use super::*;

                #[test]
                fn delegates_retain_resource_to_inner_handle() {
                    let mut returning = BoxedSpawnedProcess::new(Box::new(StubHandle {
                        wait_result: Ok(None),
                        kill_result: Ok(()),
                        stop_status: ProcessStopStatus::StillRunning,
                        consume_resource: false,
                    }));
                    assert!(returning.retain_resource(Box::new(42u32)).is_some());

                    let mut consuming = BoxedSpawnedProcess::new(Box::new(StubHandle {
                        wait_result: Ok(None),
                        kill_result: Ok(()),
                        stop_status: ProcessStopStatus::StillRunning,
                        consume_resource: true,
                    }));
                    assert!(consuming.retain_resource(Box::new(42u32)).is_none());
                }
            }
        }
    }

    mod process_failure {
        use super::super::{BoxedSpawnedProcess, ProcessFailure};
        use super::*;

        struct NoopHandle;

        impl SpawnedProcess for NoopHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(None)
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                Ok(())
            }
        }

        mod from_error {
            use super::*;

            #[test]
            fn wraps_error_without_unconfirmed_stop_handle() {
                let terminal = ProcessFailure::from_error(ProcessError::NoScriptedResponse);
                assert!(matches!(
                    terminal,
                    ProcessFailure::Terminal(ProcessError::NoScriptedResponse)
                ));
                let unconfirmed = ProcessFailure::from_error(ProcessError::UnconfirmedTermination(
                    "still alive".to_owned(),
                ));
                assert!(matches!(
                    unconfirmed,
                    ProcessFailure::Unconfirmed {
                        error: ProcessError::UnconfirmedTermination(ref detail),
                        stop_handle: None,
                    } if detail == "still alive"
                ));
            }
        }

        mod with_unconfirmed_stop {
            use super::*;

            #[test]
            fn pairs_error_with_retained_stop_handle() {
                let err = ProcessError::IoFailed("pipe".to_owned());
                let failure = ProcessFailure::with_unconfirmed_stop(
                    err.clone(),
                    BoxedSpawnedProcess::new(Box::new(NoopHandle)),
                );
                assert!(matches!(
                    failure,
                    ProcessFailure::Unconfirmed { error, stop_handle: Some(_) } if error == err
                ));
            }
        }
    }

    mod shared_process_runner {
        use std::sync::atomic::AtomicBool;

        use super::super::SharedProcessRunner;
        use super::*;

        struct CappedFakeRunner {
            ceiling: Option<CliTimeoutSecs>,
            inner: FakeProcessRunner,
        }

        impl ProcessRunner for CappedFakeRunner {
            fn max_timeout(&self) -> Option<CliTimeoutSecs> {
                self.ceiling
            }

            fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                self.inner.run(spec)
            }
        }

        mod new {
            use super::*;

            #[test]
            fn captures_immutable_ceiling_lock_free_while_mutex_is_held() {
                let ceiling = CliTimeoutSecs::const_new::<2>();
                let shared = SharedProcessRunner::new(CappedFakeRunner {
                    ceiling: Some(ceiling),
                    inner: FakeProcessRunner::new(),
                });
                let clone = shared.clone();
                assert_eq!(shared.inspect(|_| clone.max_timeout()), Ok(Some(ceiling)));
                assert_eq!(clone.max_timeout(), Some(ceiling));
            }
        }

        mod inspect {
            use super::*;

            #[test]
            fn reads_inner_state_without_exposing_mutable_access() {
                let mut fake = FakeProcessRunner::new();
                fake.push_stdout("one");
                let shared = SharedProcessRunner::new(fake);
                assert_eq!(shared.inspect(FakeProcessRunner::remaining), Ok(1));
            }
        }

        mod clone {
            use super::*;

            #[expect(
                clippy::module_inception,
                reason = "RTI mirrors trait and method path Clone::clone"
            )]
            mod clone {
                use super::*;

                #[test]
                fn clones_share_inner_state_and_immutable_ceiling() {
                    let ceiling = CliTimeoutSecs::const_new::<3>();
                    let mut fake = FakeProcessRunner::new();
                    fake.push_stdout("shared-out");
                    let shared = SharedProcessRunner::new(CappedFakeRunner {
                        ceiling: Some(ceiling),
                        inner: fake,
                    });
                    let mut cloned = shared.clone();
                    assert_eq!(cloned.max_timeout(), Some(ceiling));
                    let checked = sample_spec("shared-clone", &[], "").map(|spec| {
                        assert!(cloned.run(&spec).is_ok());
                    });
                    assert_eq!(checked, Some(()));
                    assert_eq!(shared.inspect(|r| r.inner.recorded().len()), Ok(1));
                }
            }
        }

        mod process_runner {
            use super::*;

            mod max_timeout {
                use super::*;

                #[test]
                fn returns_immutable_ceiling_captured_at_construction() {
                    let ceiling = CliTimeoutSecs::const_new::<4>();
                    let shared = SharedProcessRunner::new(CappedFakeRunner {
                        ceiling: Some(ceiling),
                        inner: FakeProcessRunner::new(),
                    });
                    assert_eq!(shared.max_timeout(), Some(ceiling));
                    let unbounded = SharedProcessRunner::new(FakeProcessRunner::new());
                    assert_eq!(unbounded.max_timeout(), None);
                }
            }

            mod run {
                use super::*;

                #[test]
                fn delegates_run_through_shared_mutex() {
                    let checked = sample_spec("shared-run", &[], "").map(|spec| {
                        let mut fake = FakeProcessRunner::new();
                        fake.push_stdout("run-out");
                        let mut shared = SharedProcessRunner::new(fake);
                        assert_eq!(
                            shared.run(&spec).as_ref().map(|o| o.stdout.as_str()),
                            Ok("run-out")
                        );
                        assert_eq!(shared.inspect(|r| r.recorded().len()), Ok(1));
                    });
                    assert_eq!(checked, Some(()));
                }
            }

            mod run_with_timeout {
                use super::*;

                #[test]
                fn delegates_run_with_timeout_through_shared_mutex() {
                    let checked = sample_spec("shared-timeout", &[], "").map(|spec| {
                        let mut fake = FakeProcessRunner::new();
                        fake.push_stdout("timeout-out");
                        let mut shared = SharedProcessRunner::new(CappedFakeRunner {
                            ceiling: Some(CliTimeoutSecs::const_new::<4>()),
                            inner: fake,
                        });
                        assert_eq!(
                            shared
                                .run_with_timeout(&spec, CliTimeoutSecs::const_new::<5>())
                                .as_ref()
                                .map(|o| o.stdout.as_str()),
                            Ok("timeout-out")
                        );
                    });
                    assert_eq!(checked, Some(()));
                }
            }

            mod run_with_budget {
                use super::*;

                #[test]
                fn delegates_run_with_budget_and_rejects_zero_budget() {
                    let checked = sample_spec("shared-budget", &[], "").map(|spec| {
                        let mut fake = FakeProcessRunner::new();
                        fake.push_stdout("budget-out");
                        let mut shared = SharedProcessRunner::new(fake);
                        let limit = CliTimeoutSecs::const_new::<5>();
                        assert_eq!(
                            shared.run_with_budget(&spec, limit, 0),
                            Err(ProcessError::TimedOut { timeout: limit })
                        );
                        assert_eq!(
                            shared
                                .run_with_budget(&spec, limit, 500)
                                .as_ref()
                                .map(|o| o.stdout.as_str()),
                            Ok("budget-out")
                        );
                    });
                    assert_eq!(checked, Some(()));
                }
            }

            mod run_cancellable {
                use super::*;

                #[test]
                fn delegates_run_cancellable_and_honors_cancelled_flag() {
                    let checked = sample_spec("shared-cancel", &[], "").map(|spec| {
                        let mut fake = FakeProcessRunner::new();
                        fake.push_stdout("cancel-out");
                        let mut shared = SharedProcessRunner::new(fake);
                        assert_eq!(shared.run_cancellable(&spec, &AtomicBool::new(true)), Ok(None));
                        assert_eq!(
                            shared
                                .run_cancellable(&spec, &AtomicBool::new(false))
                                .as_ref()
                                .map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                            Ok(Some("cancel-out"))
                        );
                    });
                    assert_eq!(checked, Some(()));
                }

                #[test]
                fn legacy_run_cancellable_adopts_unconfirmed_stop_handle_in_reaper() {
                    use std::sync::atomic::Ordering;
                    use std::sync::mpsc;

                    struct OrphanedProcHandle {
                        allow_stop: Arc<AtomicBool>,
                        stopped_tx: Option<mpsc::SyncSender<()>>,
                    }

                    impl SpawnedProcess for OrphanedProcHandle {
                        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                            Ok(None)
                        }

                        fn kill(&mut self) -> Result<(), ProcessError> {
                            if self.allow_stop.load(Ordering::Acquire) {
                                if let Some(tx) = self.stopped_tx.take() {
                                    let _ = tx.send(());
                                }
                                Ok(())
                            } else {
                                Err(ProcessError::IoFailed("EPERM".to_owned()))
                            }
                        }
                    }

                    struct UnconfirmedRunner {
                        allow_stop: Arc<AtomicBool>,
                        stopped_tx: Option<mpsc::SyncSender<()>>,
                    }

                    impl ProcessRunner for UnconfirmedRunner {
                        fn run(
                            &mut self,
                            _spec: &CommandSpec,
                        ) -> Result<ProcessOutput, ProcessError> {
                            Err(ProcessError::UnconfirmedTermination("stuck".to_owned()))
                        }

                        fn run_with_stop_handle(
                            &mut self,
                            _spec: &CommandSpec,
                            _timeout: Option<CliTimeoutSecs>,
                            _budget_ms: Option<u64>,
                            _cancelled: Option<&AtomicBool>,
                        ) -> Result<Option<ProcessOutput>, crate::runner::ProcessFailure>
                        {
                            Err(crate::runner::ProcessFailure::with_unconfirmed_stop(
                                ProcessError::UnconfirmedTermination("stuck".to_owned()),
                                crate::runner::BoxedSpawnedProcess::new(Box::new(
                                    OrphanedProcHandle {
                                        allow_stop: Arc::clone(&self.allow_stop),
                                        stopped_tx: self.stopped_tx.take(),
                                    },
                                )),
                            ))
                        }
                    }

                    let checked = sample_spec("shared-orphan", &[], "").map(|spec| {
                        let allow_stop = Arc::new(AtomicBool::new(false));
                        let (stopped_tx, stopped_rx) = mpsc::sync_channel::<()>(1);
                        let mut shared = SharedProcessRunner::new(UnconfirmedRunner {
                            allow_stop: Arc::clone(&allow_stop),
                            stopped_tx: Some(stopped_tx),
                        });
                        assert_eq!(
                            shared.run_cancellable(&spec, &AtomicBool::new(false)),
                            Err(ProcessError::UnconfirmedTermination("stuck".to_owned()))
                        );
                        allow_stop.store(true, Ordering::Release);
                        assert_eq!(stopped_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    });
                    assert_eq!(checked, Some(()));
                }
            }

            mod run_cancellable_with_timeout {
                use super::*;

                #[test]
                fn delegates_run_cancellable_with_timeout_through_shared_mutex() {
                    let checked = sample_spec("shared-cancel-timeout", &[], "").map(|spec| {
                        let mut fake = FakeProcessRunner::new();
                        fake.push_stdout("cancel-timeout-out");
                        let mut shared = SharedProcessRunner::new(fake);
                        let limit = CliTimeoutSecs::const_new::<5>();
                        assert_eq!(
                            shared
                                .run_cancellable_with_timeout(
                                    &spec,
                                    limit,
                                    &AtomicBool::new(false),
                                )
                                .as_ref()
                                .map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                            Ok(Some("cancel-timeout-out"))
                        );
                    });
                    assert_eq!(checked, Some(()));
                }
            }

            mod run_cancellable_with_budget {
                use super::*;

                #[test]
                fn delegates_run_cancellable_with_budget_through_shared_mutex() {
                    let checked = sample_spec("shared-cancel-budget", &[], "").map(|spec| {
                        let mut fake = FakeProcessRunner::new();
                        fake.push_stdout("cancel-budget-out");
                        let mut shared = SharedProcessRunner::new(fake);
                        let limit = CliTimeoutSecs::const_new::<5>();
                        assert_eq!(
                            shared
                                .run_cancellable_with_budget(
                                    &spec,
                                    limit,
                                    500,
                                    &AtomicBool::new(false),
                                )
                                .as_ref()
                                .map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                            Ok(Some("cancel-budget-out"))
                        );
                    });
                    assert_eq!(checked, Some(()));
                }
            }

            mod run_with_stop_handle {
                use super::*;

                #[test]
                fn delegates_run_with_stop_handle_and_enforces_zero_budget() {
                    let checked = sample_spec("shared-stop", &[], "").map(|spec| {
                        let mut fake = FakeProcessRunner::new();
                        fake.push_stdout("stop-out");
                        let mut shared = SharedProcessRunner::new(fake);
                        let limit = CliTimeoutSecs::const_new::<5>();
                        let flag = AtomicBool::new(false);
                        assert!(matches!(
                            shared.run_with_stop_handle(&spec, Some(limit), Some(0), Some(&flag)),
                            Err(crate::runner::ProcessFailure::Terminal(
                                ProcessError::TimedOut { .. }
                            ))
                        ));
                        let ok =
                            shared.run_with_stop_handle(&spec, Some(limit), Some(500), Some(&flag));
                        assert_eq!(
                            ok.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                            Some("stop-out")
                        );
                    });
                    assert_eq!(checked, Some(()));
                }
            }

            mod run_with_env_policy {
                use super::*;

                #[test]
                fn forwards_scoped_env_policy_through_shared_and_threaded_spawner() {
                    let checked = sample_spec("shared-env", &[], "").map(|spec| {
                        let mut fake = FakeProcessRunner::new();
                        fake.push_stdout("direct-env");
                        fake.push_stdout("threaded-env");
                        let mut shared = SharedProcessRunner::new(fake);
                        let policy_direct = ChildEnvPolicy::network_proxy_and_ca();
                        let policy_threaded = ChildEnvPolicy::codex_operational();

                        let ok =
                            shared.run_with_env_policy(&spec, &policy_direct, None, None, None);
                        assert_eq!(
                            ok.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                            Some("direct-env")
                        );

                        let mut threaded = ThreadedProcessSpawner::new(shared.clone());
                        let out = threaded
                            .spawn_with_env_policy(
                                &spec,
                                &policy_threaded,
                                Some(CliTimeoutSecs::const_new::<5>()),
                                Some(5_000),
                            )
                            .ok()
                            .and_then(|mut handle| {
                                poll_until_done(&mut handle, Duration::from_secs(5)).ok()
                            });
                        assert_eq!(out.as_ref().map(|p| p.stdout.as_str()), Some("threaded-env"));

                        let recorded =
                            shared.inspect(|inner| inner.recorded_env_policies().to_vec()).ok();
                        assert_eq!(recorded, Some(vec![policy_direct, policy_threaded]));
                    });
                    assert_eq!(checked, Some(()));
                }
            }
        }
    }

    mod process_runner {
        use std::sync::atomic::AtomicBool;

        use super::*;

        #[derive(Default)]
        struct BudgetOnlyDefaultSpyRunner {
            ceiling: Option<CliTimeoutSecs>,
            plain_calls: usize,
            last_timeout: Option<CliTimeoutSecs>,
            last_budget_ms: Option<u64>,
            last_cancellable: bool,
        }

        impl ProcessRunner for BudgetOnlyDefaultSpyRunner {
            fn max_timeout(&self) -> Option<CliTimeoutSecs> {
                self.ceiling
            }

            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                self.plain_calls += 1;
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, "plain".to_owned(), String::new()))
            }

            fn run_with_budget(
                &mut self,
                _spec: &CommandSpec,
                timeout: CliTimeoutSecs,
                budget_ms: u64,
            ) -> Result<ProcessOutput, ProcessError> {
                self.last_timeout = Some(timeout);
                self.last_budget_ms = Some(budget_ms);
                self.last_cancellable = false;
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, "budget".to_owned(), String::new()))
            }

            fn run_cancellable_with_budget(
                &mut self,
                _spec: &CommandSpec,
                timeout: CliTimeoutSecs,
                budget_ms: u64,
                _cancelled: &AtomicBool,
            ) -> Result<Option<ProcessOutput>, ProcessError> {
                self.last_timeout = Some(timeout);
                self.last_budget_ms = Some(budget_ms);
                self.last_cancellable = true;
                Ok(Some(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    "cancellable-budget".to_owned(),
                    String::new(),
                )))
            }
        }

        mod run_with_stop_handle {
            use super::*;

            #[test]
            fn forwards_budget_only_calls_and_rejects_zero_budget() {
                let checked = sample_spec("default-runner", &[], "").map(|spec| {
                    let ceiling = CliTimeoutSecs::const_new::<2>();
                    let mut spy =
                        BudgetOnlyDefaultSpyRunner { ceiling: Some(ceiling), ..Default::default() };
                    let cancel = AtomicBool::new(false);

                    // Zero budget with timeout=None fails closed without calling run().
                    assert!(matches!(
                        spy.run_with_stop_handle(&spec, None, Some(0), None),
                        Err(crate::runner::ProcessFailure::Terminal(ProcessError::TimedOut {
                            timeout
                        })) if timeout == ceiling
                    ));
                    assert_eq!(spy.plain_calls, 0);

                    // Positive budget with timeout=None forwards to run_with_budget.
                    let ok = spy.run_with_stop_handle(&spec, None, Some(250), None);
                    assert_eq!(
                        ok.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                        Some("budget")
                    );
                    assert_eq!(spy.plain_calls, 0);
                    assert_eq!(spy.last_budget_ms, Some(250));
                    assert_eq!(spy.last_timeout, Some(CliTimeoutSecs::const_new::<1>()));

                    // Cancellable budget-only call forwards to run_cancellable_with_budget clamped by ceiling.
                    let ok_c = spy.run_with_stop_handle(&spec, None, Some(5_000), Some(&cancel));
                    assert_eq!(
                        ok_c.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                        Some("cancellable-budget")
                    );
                    assert_eq!(spy.last_budget_ms, Some(5_000));
                    assert_eq!(spy.last_timeout, Some(ceiling));
                    assert!(spy.last_cancellable);

                    // Cancelled flag short-circuits even when budget_ms is Some(0).
                    assert!(matches!(
                        spy.run_with_stop_handle(
                            &spec,
                            None,
                            Some(0),
                            Some(&AtomicBool::new(true))
                        ),
                        Ok(None)
                    ));
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod run_with_env_policy {
            use super::*;

            #[test]
            fn default_impl_delegates_to_run_with_stop_handle() {
                let checked = sample_spec("default-env-runner", &[], "").map(|spec| {
                    let mut spy = BudgetOnlyDefaultSpyRunner::default();
                    let policy = ChildEnvPolicy::network_proxy_and_ca();
                    let ok = spy.run_with_env_policy(&spec, &policy, None, Some(250), None);
                    assert_eq!(
                        ok.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                        Some("budget")
                    );
                    assert_eq!(spy.last_budget_ms, Some(250));
                });
                assert_eq!(checked, Some(()));
            }
        }
    }

    mod process_spawner {
        use super::*;

        struct NoopDefaultSpawned;

        impl SpawnedProcess for NoopDefaultSpawned {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(None)
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                Ok(())
            }
        }

        #[derive(Default)]
        struct BudgetOnlyDefaultSpySpawner {
            ceiling: Option<CliTimeoutSecs>,
            plain_calls: usize,
            last_timeout: Option<CliTimeoutSecs>,
            last_budget_ms: Option<u64>,
        }

        impl ProcessSpawner for BudgetOnlyDefaultSpySpawner {
            type Handle = NoopDefaultSpawned;

            fn max_timeout(&self) -> Option<CliTimeoutSecs> {
                self.ceiling
            }

            fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                self.plain_calls += 1;
                Ok(NoopDefaultSpawned)
            }

            fn spawn_with_budget(
                &mut self,
                _spec: &CommandSpec,
                timeout: CliTimeoutSecs,
                budget_ms: u64,
            ) -> Result<Self::Handle, ProcessError> {
                self.last_timeout = Some(timeout);
                self.last_budget_ms = Some(budget_ms);
                Ok(NoopDefaultSpawned)
            }
        }

        mod spawn_with_stop_handle {
            use super::*;

            #[test]
            fn forwards_budget_only_spawns_and_rejects_zero_budget() {
                let checked = sample_spec("default-spawner", &[], "").map(|spec| {
                    let ceiling = CliTimeoutSecs::const_new::<2>();
                    let mut spy = BudgetOnlyDefaultSpySpawner {
                        ceiling: Some(ceiling),
                        ..Default::default()
                    };
                    assert!(matches!(
                        spy.spawn_with_stop_handle(&spec, None, Some(0)),
                        Err(crate::runner::ProcessFailure::Terminal(ProcessError::TimedOut {
                            timeout
                        })) if timeout == ceiling
                    ));
                    assert_eq!(spy.plain_calls, 0);

                    assert!(spy.spawn_with_stop_handle(&spec, None, Some(250)).is_ok());
                    assert_eq!(spy.plain_calls, 0);
                    assert_eq!(spy.last_budget_ms, Some(250));
                    assert_eq!(spy.last_timeout, Some(CliTimeoutSecs::const_new::<1>()));

                    assert!(spy.spawn_with_stop_handle(&spec, None, Some(5_000)).is_ok());
                    assert_eq!(spy.last_budget_ms, Some(5_000));
                    assert_eq!(spy.last_timeout, Some(ceiling));
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod spawn_with_env_policy {
            use super::*;

            #[test]
            fn default_impl_delegates_to_spawn_with_stop_handle() {
                let checked = sample_spec("default-env-spawner", &[], "").map(|spec| {
                    let mut spy = BudgetOnlyDefaultSpySpawner::default();
                    let policy = ChildEnvPolicy::network_proxy_and_ca();
                    assert!(spy.spawn_with_env_policy(&spec, &policy, None, Some(300)).is_ok());
                    assert_eq!(spy.last_budget_ms, Some(300));
                });
                assert_eq!(checked, Some(()));
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{
        CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ConfirmedTermination,
        ContainmentTier, ExitCode, FakeProcessRunner, MAX_CLI_TIMEOUT_SECS, ProcessError,
        ProcessExit, ProcessOutput, ProcessRunner, ProcessStopStatus, ProgramName,
        SessionEscapeStatus, StdinDeliveryState, TerminationProofBasis,
    };

    mod command_stdin {
        use super::*;

        mod from_owned_prompt {
            use super::*;

            proptest! {
                #[test]
                fn preserves_prompt_payload_infallibly(raw in "[a-zA-Z0-9 _\\n-]{1,64}") {
                    if let Ok(prompt) = crate::provider::PromptText::try_new(raw.clone()) {
                        let stdin = CommandStdin::from_owned_prompt(prompt);
                        prop_assert_eq!(stdin.as_str(), raw.as_str());
                    }
                }
            }
        }

        mod from_prompt {
            use super::*;

            proptest! {
                #[test]
                fn matches_owned_and_borrowed_from_conversions(raw in "[a-zA-Z0-9 _\\n-]{1,64}") {
                    if let Ok(prompt) = crate::provider::PromptText::try_new(raw.clone()) {
                        let via_ref = CommandStdin::from_prompt(&prompt);
                        let via_from_ref = CommandStdin::from(&prompt);
                        let via_from_owned = CommandStdin::from(prompt);
                        prop_assert_eq!(via_ref.as_str(), raw.as_str());
                        prop_assert_eq!(via_from_ref, via_ref.clone());
                        prop_assert_eq!(via_from_owned, via_ref);
                    }
                }
            }
        }
    }

    mod cli_timeout_secs {
        use core::num::NonZeroU16;

        use super::*;

        proptest! {
            #[test]
            fn accepts_only_bounded_range(raw in any::<u16>()) {
                let parsed = NonZeroU16::new(raw).and_then(|nz| CliTimeoutSecs::try_new(nz).ok());
                if (1..=MAX_CLI_TIMEOUT_SECS).contains(&raw) {
                    prop_assert_eq!(parsed.map(CliTimeoutSecs::as_u16), Some(raw));
                    prop_assert_eq!(
                        parsed.map(CliTimeoutSecs::as_millis),
                        Some(u64::from(raw) * 1_000)
                    );
                } else {
                    prop_assert_eq!(parsed, None);
                }
            }
        }
    }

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
                let code = ExitCode::new(raw);
                let exit = ProcessExit::Exited(code);
                prop_assert_eq!(exit.is_success(), raw == 0);
                prop_assert_eq!(exit.exit_code(), Some(code));
            }
        }
    }

    mod stdin_delivery_state {
        use super::*;

        proptest! {
            #[test]
            fn partitions_complete_and_early_exit_for_every_member(idx in 0usize..3) {
                let state = StdinDeliveryState::members()[idx];
                prop_assert_ne!(state.is_complete(), state.was_interrupted_by_early_exit());
                if state.was_interrupted_by_early_exit() {
                    prop_assert!(state.had_payload());
                }
                prop_assert_eq!(StdinDeliveryState::parse(state.as_str()), Ok(state));
            }
        }
    }

    mod containment_tier {
        use super::*;

        mod guarantees_full_tree_containment {
            use super::*;

            proptest! {
                #[test]
                fn matches_full_containment_variant_for_every_member(idx in 0usize..2) {
                    let tier = ContainmentTier::members()[idx];
                    prop_assert_eq!(
                        tier.guarantees_full_tree_containment(),
                        tier == ContainmentTier::FullContainment
                    );
                    prop_assert_eq!(ContainmentTier::parse(tier.as_str()), Ok(tier));
                }
            }
        }

        mod is_process_group_only {
            use super::*;

            proptest! {
                #[test]
                fn partitions_guarantees_full_tree_containment_for_every_member(idx in 0usize..2) {
                    let tier = ContainmentTier::members()[idx];
                    prop_assert_ne!(
                        tier.is_process_group_only(),
                        tier.guarantees_full_tree_containment()
                    );
                    prop_assert_eq!(
                        tier.is_process_group_only(),
                        tier == ContainmentTier::ProcessGroupOnly
                    );
                }
            }
        }

        mod permits_escape_status {
            use super::*;

            proptest! {
                #[test]
                fn process_group_only_never_permits_contained(tier_idx in 0usize..2, esc_idx in 0usize..3) {
                    let tier = ContainmentTier::members()[tier_idx];
                    let status = SessionEscapeStatus::members()[esc_idx];
                    let expected = match tier {
                        ContainmentTier::FullContainment => status.is_contained(),
                        ContainmentTier::ProcessGroupOnly => !status.is_contained(),
                    };
                    prop_assert_eq!(tier.permits_escape_status(status), expected);
                }
            }
        }

        mod resolve_escape_status {
            use super::*;

            proptest! {
                #[test]
                fn always_yields_permitted_pair_and_never_upgrades_process_group_only(
                    tier_idx in 0usize..2,
                    esc_idx in 0usize..3,
                ) {
                    let tier = ContainmentTier::members()[tier_idx];
                    let observed = SessionEscapeStatus::members()[esc_idx];
                    let (resolved_tier, resolved_status) = tier.resolve_escape_status(observed);
                    prop_assert!(resolved_tier.permits_escape_status(resolved_status));
                    if tier.is_process_group_only() {
                        prop_assert!(resolved_tier.is_process_group_only());
                        prop_assert!(!resolved_status.is_contained());
                    }
                    if observed.is_escape_detected() {
                        prop_assert_eq!(resolved_tier, ContainmentTier::ProcessGroupOnly);
                        prop_assert_eq!(resolved_status, SessionEscapeStatus::EscapeDetected);
                    }
                }
            }
        }
    }

    mod session_escape_status {
        use super::*;

        mod is_contained {
            use super::*;

            proptest! {
                #[test]
                fn matches_contained_variant_for_every_member(idx in 0usize..3) {
                    let status = SessionEscapeStatus::members()[idx];
                    prop_assert_eq!(status.is_contained(), status == SessionEscapeStatus::Contained);
                    prop_assert_eq!(SessionEscapeStatus::parse(status.as_str()), Ok(status));
                }
            }
        }

        mod is_unverified {
            use super::*;

            proptest! {
                #[test]
                fn matches_unverified_variant_for_every_member(idx in 0usize..3) {
                    let status = SessionEscapeStatus::members()[idx];
                    prop_assert_eq!(
                        status.is_unverified(),
                        status == SessionEscapeStatus::UnverifiedProcessGroupOnly
                    );
                }
            }
        }

        mod is_escape_detected {
            use super::*;

            proptest! {
                #[test]
                fn partitions_all_three_escape_states(idx in 0usize..3) {
                    let status = SessionEscapeStatus::members()[idx];
                    let count = usize::from(status.is_contained())
                        + usize::from(status.is_unverified())
                        + usize::from(status.is_escape_detected());
                    prop_assert_eq!(count, 1);
                    prop_assert_eq!(
                        status.is_escape_detected(),
                        status == SessionEscapeStatus::EscapeDetected
                    );
                }
            }
        }
    }

    mod termination_proof_basis {
        use super::*;

        proptest! {
            #[test]
            fn matches_confirmed_termination_classification_for_every_member(idx in 0usize..5) {
                let basis = TerminationProofBasis::members()[idx];
                let witness = match basis {
                    TerminationProofBasis::CgroupV2Empty => {
                        ConfirmedTermination::from_cgroup_v2_reaped()
                    }
                    TerminationProofBasis::LeaderAndGroupReaped => {
                        ConfirmedTermination::from_reaped_group(
                            ContainmentTier::ProcessGroupOnly,
                            SessionEscapeStatus::UnverifiedProcessGroupOnly,
                        )
                    }
                    TerminationProofBasis::LeaderReapedGroupAbsent => {
                        ConfirmedTermination::from_reaped_group_absent(
                            ContainmentTier::ProcessGroupOnly,
                            SessionEscapeStatus::UnverifiedProcessGroupOnly,
                        )
                    }
                    TerminationProofBasis::ThreadedWorkerExited => {
                        ConfirmedTermination::from_threaded_worker_exit()
                    }
                    TerminationProofBasis::OutputReaped => {
                        ConfirmedTermination::from_output_reaped(ContainmentTier::ProcessGroupOnly)
                    }
                };
                prop_assert_eq!(witness.basis(), basis);
                prop_assert_eq!(witness.is_os_group_confirmed(), basis.is_os_group_proof());
                prop_assert_eq!(
                    witness.guarantees_full_tree_containment(),
                    basis.is_full_tree_containment_proof()
                );
                prop_assert!(
                    witness
                        .containment_tier()
                        .permits_escape_status(witness.escape_status())
                );
                prop_assert_eq!(TerminationProofBasis::parse(basis.as_str()), Ok(basis));
            }
        }
    }

    mod confirmed_termination {
        use super::*;

        proptest! {
            #[test]
            fn process_group_only_never_produces_contained_witness(
                tier_idx in 0usize..2,
                esc_idx in 0usize..3,
            ) {
                let tier = ContainmentTier::members()[tier_idx];
                let status = SessionEscapeStatus::members()[esc_idx];
                let group = ConfirmedTermination::from_reaped_group(tier, status);
                prop_assert!(
                    group.containment_tier().permits_escape_status(group.escape_status())
                );
                if tier.is_process_group_only() {
                    prop_assert_eq!(group.containment_tier(), ContainmentTier::ProcessGroupOnly);
                    prop_assert!(!group.escape_status().is_contained());
                    prop_assert!(!group.guarantees_full_tree_containment());
                }

                let absent = ConfirmedTermination::from_reaped_group_absent(tier, status);
                prop_assert!(
                    absent.containment_tier().permits_escape_status(absent.escape_status())
                );
                if tier.is_process_group_only() {
                    prop_assert_eq!(absent.containment_tier(), ContainmentTier::ProcessGroupOnly);
                    prop_assert!(!absent.escape_status().is_contained());
                }
            }
        }
    }

    mod process_output {
        use super::*;

        proptest! {
            #[test]
            fn preserves_fields_across_stdin_delivery_and_containment_variants(
                code in any::<u8>(),
                stdout in "[a-z0-9]{0,16}",
                stderr in "[a-z0-9]{0,16}",
                idx in 0usize..3,
                tier_idx in 0usize..2,
            ) {
                let state = StdinDeliveryState::members()[idx];
                let tier = ContainmentTier::members()[tier_idx];
                let out = ProcessOutput::new(ProcessExit::Exited(ExitCode::new(code)), stdout.clone(), stderr.clone())
                    .with_stdin_delivery(state)
                    .with_containment_tier(tier);
                prop_assert_eq!(out.exit, ProcessExit::Exited(ExitCode::new(code)));
                prop_assert_eq!(out.stdout, stdout);
                prop_assert_eq!(out.stderr, stderr);
                prop_assert_eq!(out.stdin_delivery, state);
                prop_assert_eq!(out.containment_tier, tier);
            }
        }
    }

    mod process_stop_status {
        use super::*;

        proptest! {
            #[test]
            fn confirmed_iff_termination_witness_present(variant in 0u8..4, body in "[a-z]{0,8}") {
                let status = match variant {
                    0 => ProcessStopStatus::confirmed_with_output(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        body.clone(),
                        String::new(),
                    )),
                    1 => ProcessStopStatus::ConfirmedStopped(
                        ConfirmedTermination::from_reaped_group(
                            ContainmentTier::ProcessGroupOnly,
                            SessionEscapeStatus::UnverifiedProcessGroupOnly,
                        ),
                    ),
                    2 => ProcessStopStatus::StillRunning,
                    _ => ProcessStopStatus::Inconclusive,
                };
                prop_assert_eq!(status.is_confirmed(), status.termination().is_some());
                prop_assert_eq!(status.is_confirmed(), variant <= 1);
                let out = status.into_output();
                if variant == 0 {
                    prop_assert_eq!(out.map(|o| o.stdout), Some(body));
                } else {
                    prop_assert_eq!(out, None);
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
                            Ok(ProcessOutput::new(ProcessExit::SUCCESS, payload.clone(), String::new()))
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

    mod group_kill_outcome {
        use proptest::prelude::*;
        use verin::ClosedSet as _;

        use super::super::GroupKillOutcome;

        proptest! {
            #[test]
            fn closed_set_predicates_partition_all_variants(idx in 0usize..GroupKillOutcome::COUNT) {
                let outcome = GroupKillOutcome::members()[idx];
                prop_assert_ne!(
                    outcome.requires_direct_child_kill(),
                    outcome.requires_zombie_probe()
                );
                prop_assert_eq!(outcome.index(), idx);
                prop_assert_eq!(GroupKillOutcome::parse(outcome.as_str()), Ok(outcome));
            }
        }
    }

    mod group_probe_status {
        use proptest::prelude::*;
        use verin::ClosedSet as _;

        use super::super::GroupProbeStatus;

        proptest! {
            #[test]
            fn closed_set_predicates_are_mutually_exclusive(idx in 0usize..GroupProbeStatus::COUNT) {
                let status = GroupProbeStatus::members()[idx];
                prop_assert!(!(status.confirms_no_live_members()
                    && status.requires_post_reap_absence_probe()));
                prop_assert_eq!(status.index(), idx);
                prop_assert_eq!(GroupProbeStatus::parse(status.as_str()), Ok(status));
            }
        }
    }

    mod child_stdin_stream {
        use proptest::prelude::*;

        use super::super::ChildStdinStream;

        proptest! {
            #[test]
            fn ready_error_debug_never_exposes_pending_state(detail in "[a-z0-9 ]{1,24}") {
                let stream = ChildStdinStream::ready(Err(std::io::Error::other(detail)));
                let dbg = format!("{stream:?}");
                prop_assert!(dbg.contains("Ready(Err)"));
            }
        }
    }

    mod child_output_sender {
        use proptest::prelude::*;

        use super::super::{ChildOutputStream, ProcessError};

        proptest! {
            #[test]
            fn channel_preserves_arbitrary_chunk_bytes(chunks in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..=32), 0..=6)) {
                let (tx, stream) = ChildOutputStream::paired();
                let mut expected = Vec::new();
                for chunk in chunks {
                    expected.extend_from_slice(&chunk);
                    prop_assert!(tx.send_bytes(chunk));
                }
                tx.finish();
                let mut slot = stream.into_slot();
                prop_assert_eq!(slot.poll("stdout"), Ok(true));
                prop_assert_eq!(slot.take_bytes(), expected);

                let (err_tx, err_stream) = ChildOutputStream::paired();
                err_tx.fail(std::io::Error::other("prop-err"));
                let mut err_slot = err_stream.into_slot();
                prop_assert!(matches!(err_slot.poll("stderr"), Err(ProcessError::IoFailed(_))));
            }
        }
    }

    mod child_output_stream {
        use proptest::prelude::*;

        use super::super::ChildOutputStream;

        proptest! {
            #[test]
            fn ready_stream_reports_exact_buffered_byte_count(bytes in prop::collection::vec(any::<u8>(), 0..=64)) {
                let len = bytes.len();
                let stream = ChildOutputStream::ready(bytes);
                let dbg = format!("{stream:?}");
                let expected = format!("buffered_bytes: {len}");
                prop_assert!(dbg.contains(&expected));
            }
        }
    }

    mod os_process_control {
        use proptest::prelude::*;

        use crate::cgroup::CgroupV2Root;

        use super::super::{ContainmentTier, OsProcessControl, ProcessControlPort as _};

        proptest! {
            #[test]
            fn new_equals_default_and_never_falsely_claims_full_containment(seg in "[a-z0-9_-]{1,12}") {
                prop_assert_eq!(OsProcessControl::new(), OsProcessControl::default());
                prop_assert_eq!(
                    OsProcessControl::new().containment_tier(),
                    ContainmentTier::ProcessGroupOnly
                );
                if let Ok(root) = CgroupV2Root::try_new(format!("/sys/fs/cgroup/{seg}")) {
                    let configured = OsProcessControl::with_cgroup_v2_root(root.clone());
                    prop_assert_eq!(configured.cgroup_v2_root(), Some(&root));
                    prop_assert_eq!(configured.containment_tier(), ContainmentTier::ProcessGroupOnly);
                }
            }
        }
    }

    mod std_process_runner {
        use super::super::{parse_proc_stat_pgid, proc_mountinfo_has_unrestricted_visibility};
        use super::*;

        mod containment_tier {
            use proptest::prelude::*;

            use super::super::super::{ContainmentTier, StdProcessRunner};

            proptest! {
                #[test]
                fn default_runner_reports_process_group_only(_seed in any::<u8>()) {
                    let runner = StdProcessRunner::new();
                    prop_assert_eq!(runner.containment_tier(), ContainmentTier::ProcessGroupOnly);
                }
            }
        }

        mod with_clock_and_control {
            use proptest::prelude::*;
            use symbiote_runtime::{ClockPort as _, ManualClock, MonotonicInstant};

            use super::super::super::{CliTimeoutSecs, OsProcessControl, StdProcessRunner};

            proptest! {
                #[test]
                fn preserves_clock_instant_and_default_timeout(ms in 0u64..100_000) {
                    let clock = ManualClock::new();
                    let _ = clock.advance_millis(ms);
                    let runner =
                        StdProcessRunner::with_clock_and_control(clock, OsProcessControl::new());
                    prop_assert_eq!(runner.clock().now(), MonotonicInstant::from_millis(ms));
                    prop_assert_eq!(runner.timeout(), CliTimeoutSecs::DEFAULT);
                }
            }
        }

        mod with_clock_control_and_timeout {
            use proptest::prelude::*;
            use symbiote_runtime::ManualClock;

            use super::super::super::{
                CliTimeoutSecs, MAX_CLI_TIMEOUT_SECS, OsProcessControl, StdProcessRunner,
            };

            proptest! {
                #[test]
                fn preserves_explicit_timeout(secs in 1u16..=MAX_CLI_TIMEOUT_SECS) {
                    if let Some(nz) = core::num::NonZeroU16::new(secs)
                        && let Ok(timeout) = CliTimeoutSecs::try_new(nz)
                    {
                        let runner = StdProcessRunner::with_clock_control_and_timeout(
                            ManualClock::new(),
                            OsProcessControl::new(),
                            timeout,
                        );
                        prop_assert_eq!(runner.timeout(), timeout);
                    }
                }
            }
        }

        mod control {
            use proptest::prelude::*;
            use symbiote_runtime::ManualClock;

            use super::super::super::{OsProcessControl, StdProcessRunner};

            proptest! {
                #[test]
                fn returns_injected_control(_seed in any::<u8>()) {
                    let runner = StdProcessRunner::with_clock_and_control(
                        ManualClock::new(),
                        OsProcessControl::new(),
                    );
                    prop_assert_eq!(runner.control(), &OsProcessControl::new());
                }
            }
        }

        mod control_mut {
            use proptest::prelude::*;
            use symbiote_runtime::ManualClock;

            use super::super::super::{OsProcessControl, StdProcessRunner};

            proptest! {
                #[test]
                fn mutably_returns_injected_control(_seed in any::<u8>()) {
                    let mut runner = StdProcessRunner::with_clock_and_control(
                        ManualClock::new(),
                        OsProcessControl::new(),
                    );
                    prop_assert_eq!(runner.control_mut(), &mut OsProcessControl::new());
                }
            }
        }

        proptest! {
            #[test]
            fn parse_proc_stat_pgid_handles_arbitrary_raw_comm_bytes(
                pid in 1u32..100_000,
                comm in prop::collection::vec(any::<u8>(), 0..=32),
                ppid in 0u32..100_000,
                pgid in 1u32..100_000,
                sid in 1u32..100_000,
            ) {
                let mut record = format!("{pid} (").into_bytes();
                record.extend_from_slice(&comm);
                record.extend_from_slice(format!(") S {ppid} {pgid} {sid}\n").as_bytes());
                prop_assert_eq!(parse_proc_stat_pgid(&record), Some(pgid));
            }

            #[test]
            fn proc_mountinfo_accepts_only_unrestricted_hidepid_modes(
                mode_idx in 0usize..8,
                in_mount_opts in any::<bool>(),
            ) {
                const MODES: [(&str, bool); 8] = [
                    ("", true),
                    ("hidepid=0", true),
                    ("hidepid=off", true),
                    ("hidepid=1", false),
                    ("hidepid=2", false),
                    ("hidepid=noaccess", false),
                    ("hidepid=invisible", false),
                    ("hidepid=ptraceable", false),
                ];
                let (opt, expected) = MODES[mode_idx];
                let line = if opt.is_empty() {
                    "24 22 0:21 / /proc rw,relatime - proc proc rw\n".to_owned()
                } else if in_mount_opts {
                    format!("24 22 0:21 / /proc rw,{opt} - proc proc rw\n")
                } else {
                    format!("24 22 0:21 / /proc rw,relatime - proc proc rw,{opt}\n")
                };
                prop_assert_eq!(proc_mountinfo_has_unrestricted_visibility(&line), expected);
            }
        }
    }

    mod threaded_process_spawner {
        mod with_clock {
            use proptest::prelude::*;
            use symbiote_runtime::{ClockPort as _, ManualClock, MonotonicInstant};

            use super::super::super::{FakeProcessRunner, ThreadedProcessSpawner};

            proptest! {
                #[test]
                fn preserves_clock_origin(ms in 0u64..100_000) {
                    let clock = ManualClock::new();
                    let _ = clock.advance_millis(ms);
                    let spawner =
                        ThreadedProcessSpawner::with_clock(FakeProcessRunner::new(), clock);
                    prop_assert_eq!(spawner.clock().now(), MonotonicInstant::from_millis(ms));
                }
            }
        }

        mod clock {
            use proptest::prelude::*;
            use symbiote_runtime::{ClockPort as _, ManualClock, MonotonicInstant};

            use super::super::super::{FakeProcessRunner, ThreadedProcessSpawner};

            proptest! {
                #[test]
                fn borrows_current_clock_time(ms in 0u64..100_000) {
                    let clock = ManualClock::new();
                    let _ = clock.advance_millis(ms);
                    let spawner =
                        ThreadedProcessSpawner::with_clock(FakeProcessRunner::new(), clock);
                    prop_assert_eq!(spawner.clock().now(), MonotonicInstant::from_millis(ms));
                }
            }
        }
    }

    mod boxed_spawned_process {
        use super::super::{BoxedSpawnedProcess, ProcessStopStatus, SpawnedProcess};
        use super::*;

        struct PropHandle {
            stdout: String,
            kill_ok: bool,
            status_idx: u8,
            consume: bool,
        }

        impl SpawnedProcess for PropHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(Some(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    self.stdout.clone(),
                    String::new(),
                )))
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                if self.kill_ok {
                    Ok(())
                } else {
                    Err(ProcessError::IoFailed("blocked".to_owned()))
                }
            }

            fn poll_stop_status(&mut self) -> ProcessStopStatus {
                match self.status_idx % 3 {
                    0 => ProcessStopStatus::StillRunning,
                    1 => ProcessStopStatus::Inconclusive,
                    _ => ProcessStopStatus::ConfirmedStopped(
                        super::super::ConfirmedTermination::from_reaped_group(
                            super::super::ContainmentTier::ProcessGroupOnly,
                            super::super::SessionEscapeStatus::UnverifiedProcessGroupOnly,
                        ),
                    ),
                }
            }

            fn retain_resource(
                &mut self,
                resource: Box<dyn core::any::Any + Send>,
            ) -> Option<Box<dyn core::any::Any + Send>> {
                if self.consume { None } else { Some(resource) }
            }
        }

        mod new {
            use super::*;

            proptest! {
                #[test]
                fn wraps_any_handle_and_formats_debug(stdout in "[a-z0-9]{0,16}") {
                    let boxed = BoxedSpawnedProcess::new(Box::new(PropHandle {
                        stdout,
                        kill_ok: true,
                        status_idx: 0,
                        consume: false,
                    }));
                    let debug_text = format!("{boxed:?}");
                    prop_assert!(debug_text.contains("BoxedSpawnedProcess"));
                }
            }
        }

        mod spawned_process {
            use super::*;

            mod try_wait {
                use super::*;

                proptest! {
                    #[test]
                    fn forwards_try_wait_output(stdout in "[a-z0-9]{0,16}") {
                        let mut boxed = BoxedSpawnedProcess::new(Box::new(PropHandle {
                            stdout: stdout.clone(),
                            kill_ok: true,
                            status_idx: 0,
                            consume: false,
                        }));
                        let waited = boxed.try_wait();
                        prop_assert_eq!(
                            waited.as_ref().ok().and_then(|o| o.as_ref()).map(|o| o.stdout.as_str()),
                            Some(stdout.as_str())
                        );
                    }
                }
            }

            mod kill {
                use super::*;

                proptest! {
                    #[test]
                    fn forwards_kill_outcome(kill_ok in any::<bool>()) {
                        let mut boxed = BoxedSpawnedProcess::new(Box::new(PropHandle {
                            stdout: String::new(),
                            kill_ok,
                            status_idx: 0,
                            consume: false,
                        }));
                        prop_assert_eq!(boxed.kill().is_ok(), kill_ok);
                    }
                }
            }

            mod poll_stop_status {
                use super::*;

                proptest! {
                    #[test]
                    fn forwards_stop_status(status_idx in 0u8..9) {
                        let mut boxed = BoxedSpawnedProcess::new(Box::new(PropHandle {
                            stdout: String::new(),
                            kill_ok: true,
                            status_idx,
                            consume: false,
                        }));
                        let expected_status = match status_idx % 3 {
                            0 => ProcessStopStatus::StillRunning,
                            1 => ProcessStopStatus::Inconclusive,
                            _ => ProcessStopStatus::ConfirmedStopped(
                                super::super::super::super::ConfirmedTermination::from_reaped_group(
                                    super::super::super::super::ContainmentTier::ProcessGroupOnly,
                                    super::super::super::super::SessionEscapeStatus::UnverifiedProcessGroupOnly,
                                ),
                            ),
                        };
                        prop_assert_eq!(boxed.poll_stop_status(), expected_status);
                    }
                }
            }

            mod retain_resource {
                use super::*;

                proptest! {
                    #[test]
                    fn forwards_resource_retention(consume in any::<bool>()) {
                        let mut boxed = BoxedSpawnedProcess::new(Box::new(PropHandle {
                            stdout: String::new(),
                            kill_ok: true,
                            status_idx: 0,
                            consume,
                        }));
                        prop_assert_eq!(boxed.retain_resource(Box::new(1u8)).is_none(), consume);
                    }
                }
            }
        }
    }

    mod process_failure {
        use super::super::{BoxedSpawnedProcess, ProcessFailure, SpawnedProcess};
        use super::*;

        struct NoopPropHandle;

        impl SpawnedProcess for NoopPropHandle {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(None)
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                Ok(())
            }
        }

        mod from_error {
            use super::*;

            proptest! {
                #[test]
                fn preserves_error_and_omits_stop_handle(
                    detail in "[a-z0-9 ]{0,24}",
                    is_unconfirmed in any::<bool>(),
                ) {
                    if is_unconfirmed {
                        let err = ProcessError::UnconfirmedTermination(detail);
                        let failure = ProcessFailure::from_error(err.clone());
                        let is_unconfirmed_failure = matches!(
                            failure,
                            ProcessFailure::Unconfirmed { error, stop_handle: None } if error == err
                        );
                        prop_assert!(is_unconfirmed_failure);
                    } else {
                        let err = ProcessError::IoFailed(detail);
                        let failure = ProcessFailure::from_error(err.clone());
                        let is_terminal = matches!(
                            failure,
                            ProcessFailure::Terminal(error) if error == err
                        );
                        prop_assert!(is_terminal);
                    }
                }
            }
        }

        mod with_unconfirmed_stop {
            use super::*;

            proptest! {
                #[test]
                fn preserves_error_and_retains_stop_handle(
                    detail in "[a-z0-9 ]{0,24}",
                    is_io in any::<bool>(),
                ) {
                    let err = if is_io {
                        ProcessError::IoFailed(detail)
                    } else {
                        ProcessError::UnconfirmedTermination(detail)
                    };
                    let failure = ProcessFailure::with_unconfirmed_stop(
                        err.clone(),
                        BoxedSpawnedProcess::new(Box::new(NoopPropHandle)),
                    );
                    let retains_handle = matches!(
                        failure,
                        ProcessFailure::Unconfirmed { error, stop_handle: Some(_) } if error == err
                    );
                    prop_assert!(retains_handle);
                }
            }
        }
    }

    mod shared_process_runner {
        use core::num::NonZeroU16;
        use std::sync::atomic::AtomicBool;

        use super::super::SharedProcessRunner;
        use super::*;

        struct PropCappedRunner {
            ceiling: Option<CliTimeoutSecs>,
            inner: FakeProcessRunner,
        }

        impl ProcessRunner for PropCappedRunner {
            fn max_timeout(&self) -> Option<CliTimeoutSecs> {
                self.ceiling
            }

            fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                self.inner.run(spec)
            }
        }

        fn prop_spec(tag: &str) -> Option<CommandSpec> {
            ProgramName::try_new(format!("prop-{tag}")).ok().map(|program| CommandSpec {
                program,
                args: CommandArgs::empty(),
                stdin: CommandStdin::empty(),
                working_dir: None,
            })
        }

        mod new {
            use super::*;

            proptest! {
                #[test]
                fn ceiling_matches_while_mutex_held_or_released(raw in prop::option::of(1u16..=MAX_CLI_TIMEOUT_SECS)) {
                    let ceiling = raw.and_then(NonZeroU16::new).and_then(|nz| CliTimeoutSecs::try_new(nz).ok());
                    let shared = SharedProcessRunner::new(PropCappedRunner {
                        ceiling,
                        inner: FakeProcessRunner::new(),
                    });
                    let clone = shared.clone();
                    prop_assert_eq!(shared.inspect(|_| clone.max_timeout()), Ok(ceiling));
                    prop_assert_eq!(clone.max_timeout(), ceiling);
                }
            }
        }

        mod inspect {
            use super::*;

            proptest! {
                #[test]
                fn observes_queued_response_count_read_only(count in 0usize..=8) {
                    let mut fake = FakeProcessRunner::new();
                    for idx in 0..count {
                        fake.push_stdout(format!("item-{idx}"));
                    }
                    let shared = SharedProcessRunner::new(fake);
                    prop_assert_eq!(shared.inspect(FakeProcessRunner::remaining), Ok(count));
                }
            }
        }

        mod clone {
            use super::*;

            #[expect(
                clippy::module_inception,
                reason = "RTI mirrors trait and method path Clone::clone"
            )]
            mod clone {
                use super::*;

                proptest! {
                    #[test]
                    fn preserves_immutable_ceiling_across_clones(raw in prop::option::of(1u16..=MAX_CLI_TIMEOUT_SECS)) {
                        let ceiling = raw.and_then(NonZeroU16::new).and_then(|nz| CliTimeoutSecs::try_new(nz).ok());
                        let shared = SharedProcessRunner::new(PropCappedRunner {
                            ceiling,
                            inner: FakeProcessRunner::new(),
                        });
                        let cloned = shared.clone();
                        prop_assert_eq!(cloned.max_timeout(), ceiling);
                    }
                }
            }
        }

        mod process_runner {
            use super::*;

            mod max_timeout {
                use super::*;

                proptest! {
                    #[test]
                    fn returns_captured_ceiling_for_any_timeout(raw in prop::option::of(1u16..=MAX_CLI_TIMEOUT_SECS)) {
                        let ceiling = raw.and_then(NonZeroU16::new).and_then(|nz| CliTimeoutSecs::try_new(nz).ok());
                        let shared = SharedProcessRunner::new(PropCappedRunner {
                            ceiling,
                            inner: FakeProcessRunner::new(),
                        });
                        prop_assert_eq!(shared.max_timeout(), ceiling);
                    }
                }
            }

            mod run {
                use super::*;

                proptest! {
                    #[test]
                    fn delegates_run_output(payload in "[a-z0-9]{0,16}") {
                        if let Some(spec) = prop_spec("run") {
                            let mut fake = FakeProcessRunner::new();
                            fake.push_stdout(payload.clone());
                            let mut shared = SharedProcessRunner::new(fake);
                            let out = shared.run(&spec);
                            prop_assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok(payload.as_str()));
                        }
                    }
                }
            }

            mod run_with_timeout {
                use super::*;

                proptest! {
                    #[test]
                    fn delegates_run_with_timeout_output(
                        payload in "[a-z0-9]{0,16}",
                        secs in 1u16..=MAX_CLI_TIMEOUT_SECS,
                    ) {
                        if let (Some(spec), Some(limit)) = (
                            prop_spec("timeout"),
                            NonZeroU16::new(secs).and_then(|nz| CliTimeoutSecs::try_new(nz).ok()),
                        ) {
                            let mut fake = FakeProcessRunner::new();
                            fake.push_stdout(payload.clone());
                            let mut shared = SharedProcessRunner::new(fake);
                            let out = shared.run_with_timeout(&spec, limit);
                            prop_assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok(payload.as_str()));
                        }
                    }
                }
            }

            mod run_with_budget {
                use super::*;

                proptest! {
                    #[test]
                    fn rejects_zero_budget_and_forwards_positive_budget(
                        payload in "[a-z0-9]{0,16}",
                        budget_ms in 0u64..=5_000,
                    ) {
                        if let Some(spec) = prop_spec("budget") {
                            let mut fake = FakeProcessRunner::new();
                            fake.push_stdout(payload.clone());
                            let mut shared = SharedProcessRunner::new(fake);
                            let limit = CliTimeoutSecs::const_new::<5>();
                            let out = shared.run_with_budget(&spec, limit, budget_ms);
                            if budget_ms == 0 {
                                prop_assert_eq!(out, Err(ProcessError::TimedOut { timeout: limit }));
                            } else {
                                prop_assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok(payload.as_str()));
                            }
                        }
                    }
                }
            }

            mod run_cancellable {
                use super::*;

                proptest! {
                    #[test]
                    fn honors_cancellation_flag(
                        payload in "[a-z0-9]{0,16}",
                        is_cancelled in any::<bool>(),
                    ) {
                        if let Some(spec) = prop_spec("cancel") {
                            let mut fake = FakeProcessRunner::new();
                            fake.push_stdout(payload.clone());
                            let mut shared = SharedProcessRunner::new(fake);
                            let out = shared.run_cancellable(&spec, &AtomicBool::new(is_cancelled));
                            if is_cancelled {
                                prop_assert_eq!(out, Ok(None));
                            } else {
                                prop_assert_eq!(
                                    out.as_ref().map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                                    Ok(Some(payload.as_str()))
                                );
                            }
                        }
                    }
                }
            }

            mod run_cancellable_with_timeout {
                use super::*;

                proptest! {
                    #[test]
                    fn honors_cancellation_flag_with_timeout(
                        payload in "[a-z0-9]{0,16}",
                        is_cancelled in any::<bool>(),
                    ) {
                        if let Some(spec) = prop_spec("cancel-timeout") {
                            let mut fake = FakeProcessRunner::new();
                            fake.push_stdout(payload.clone());
                            let mut shared = SharedProcessRunner::new(fake);
                            let limit = CliTimeoutSecs::const_new::<5>();
                            let out = shared.run_cancellable_with_timeout(
                                &spec,
                                limit,
                                &AtomicBool::new(is_cancelled),
                            );
                            if is_cancelled {
                                prop_assert_eq!(out, Ok(None));
                            } else {
                                prop_assert_eq!(
                                    out.as_ref().map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                                    Ok(Some(payload.as_str()))
                                );
                            }
                        }
                    }
                }
            }

            mod run_cancellable_with_budget {
                use super::*;

                proptest! {
                    #[test]
                    fn enforces_zero_budget_and_cancellation(
                        payload in "[a-z0-9]{0,16}",
                        budget_ms in 0u64..=5_000,
                        is_cancelled in any::<bool>(),
                    ) {
                        if let Some(spec) = prop_spec("cancel-budget") {
                            let mut fake = FakeProcessRunner::new();
                            fake.push_stdout(payload.clone());
                            let mut shared = SharedProcessRunner::new(fake);
                            let limit = CliTimeoutSecs::const_new::<5>();
                            let out = shared.run_cancellable_with_budget(
                                &spec,
                                limit,
                                budget_ms,
                                &AtomicBool::new(is_cancelled),
                            );
                            if is_cancelled {
                                prop_assert_eq!(out, Ok(None));
                            } else if budget_ms == 0 {
                                prop_assert_eq!(out, Err(ProcessError::TimedOut { timeout: limit }));
                            } else {
                                prop_assert_eq!(
                                    out.as_ref().map(|o| o.as_ref().map(|p| p.stdout.as_str())),
                                    Ok(Some(payload.as_str()))
                                );
                            }
                        }
                    }
                }
            }

            mod run_with_stop_handle {
                use super::*;

                proptest! {
                    #[test]
                    fn enforces_zero_budget_and_cancellation(
                        payload in "[a-z0-9]{0,16}",
                        budget_ms in prop::option::of(0u64..=5_000),
                        is_cancelled in any::<bool>(),
                    ) {
                        if let Some(spec) = prop_spec("stop-handle") {
                            let mut fake = FakeProcessRunner::new();
                            fake.push_stdout(payload.clone());
                            let mut shared = SharedProcessRunner::new(fake);
                            let limit = CliTimeoutSecs::const_new::<5>();
                            let flag = AtomicBool::new(is_cancelled);
                            let out = shared.run_with_stop_handle(
                                &spec,
                                Some(limit),
                                budget_ms,
                                Some(&flag),
                            );
                            if is_cancelled {
                                prop_assert!(matches!(out, Ok(None)));
                            } else if budget_ms == Some(0) {
                                let timed_out = matches!(
                                    out,
                                    Err(crate::runner::ProcessFailure::Terminal(
                                        ProcessError::TimedOut { .. }
                                    ))
                                );
                                prop_assert!(timed_out);
                            } else {
                                prop_assert_eq!(
                                    out.as_ref().ok().and_then(|o| o.as_ref()).map(|p| p.stdout.as_str()),
                                    Some(payload.as_str())
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    mod process_runner {
        use std::sync::atomic::AtomicBool;

        use super::*;

        #[derive(Default)]
        struct PropBudgetDefaultRunner {
            last_budget_ms: Option<u64>,
            plain_calls: usize,
        }

        impl ProcessRunner for PropBudgetDefaultRunner {
            fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
                self.plain_calls += 1;
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, "plain".to_owned(), String::new()))
            }

            fn run_with_budget(
                &mut self,
                _spec: &CommandSpec,
                _timeout: CliTimeoutSecs,
                budget_ms: u64,
            ) -> Result<ProcessOutput, ProcessError> {
                self.last_budget_ms = Some(budget_ms);
                Ok(ProcessOutput::new(ProcessExit::SUCCESS, "budget".to_owned(), String::new()))
            }

            fn run_cancellable_with_budget(
                &mut self,
                _spec: &CommandSpec,
                _timeout: CliTimeoutSecs,
                budget_ms: u64,
                _cancelled: &AtomicBool,
            ) -> Result<Option<ProcessOutput>, ProcessError> {
                self.last_budget_ms = Some(budget_ms);
                Ok(Some(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    "budget".to_owned(),
                    String::new(),
                )))
            }
        }

        mod run_with_stop_handle {
            use super::*;

            proptest! {
                #[test]
                fn forwards_any_positive_budget_without_timeout_and_rejects_zero(
                    budget_ms in 0u64..=10_000,
                    with_cancel in any::<bool>(),
                ) {
                    if let Ok(program) = ProgramName::try_new("prop-default-run".to_owned()) {
                        let spec = CommandSpec {
                            program,
                            args: CommandArgs::empty(),
                            stdin: CommandStdin::empty(),
                            working_dir: None,
                        };
                        let mut spy = PropBudgetDefaultRunner::default();
                        let flag = AtomicBool::new(false);
                        let res = spy.run_with_stop_handle(
                            &spec,
                            None,
                            Some(budget_ms),
                            with_cancel.then_some(&flag),
                        );
                        prop_assert_eq!(spy.plain_calls, 0);
                        if budget_ms == 0 {
                            let is_timeout = matches!(
                                res,
                                Err(crate::runner::ProcessFailure::Terminal(
                                    ProcessError::TimedOut { .. }
                                ))
                            );
                            prop_assert!(is_timeout);
                        } else {
                            prop_assert!(res.is_ok());
                            prop_assert_eq!(spy.last_budget_ms, Some(budget_ms));
                        }
                    }
                }
            }
        }

        mod run_with_env_policy {
            use super::*;

            proptest! {
                #[test]
                fn default_delegates_to_run_with_stop_handle_for_any_profile_mask(
                    mask in 0u8..8,
                    budget_ms in 1u64..=10_000,
                ) {
                    let mut policy = crate::env_policy::ChildEnvPolicy::minimal();
                    for (idx, &profile) in
                        crate::env_policy::OperationalEnvProfile::members().iter().enumerate()
                    {
                        if (mask & (1u8 << idx)) != 0 {
                            policy = policy.with_profile(profile);
                        }
                    }
                    if let Ok(program) = ProgramName::try_new("prop-env-run".to_owned()) {
                        let spec = CommandSpec {
                            program,
                            args: CommandArgs::empty(),
                            stdin: CommandStdin::empty(),
                            working_dir: None,
                        };
                        let mut spy = PropBudgetDefaultRunner::default();
                        let res = spy.run_with_env_policy(&spec, &policy, None, Some(budget_ms), None);
                        prop_assert!(res.is_ok());
                        prop_assert_eq!(spy.last_budget_ms, Some(budget_ms));
                    }
                }
            }
        }
    }

    mod process_spawner {
        use super::super::{ProcessSpawner, SpawnedProcess};
        use super::*;

        struct PropNoopSpawned;

        impl SpawnedProcess for PropNoopSpawned {
            fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
                Ok(None)
            }

            fn kill(&mut self) -> Result<(), ProcessError> {
                Ok(())
            }
        }

        #[derive(Default)]
        struct PropBudgetDefaultSpawner {
            last_budget_ms: Option<u64>,
            plain_calls: usize,
        }

        impl ProcessSpawner for PropBudgetDefaultSpawner {
            type Handle = PropNoopSpawned;

            fn spawn(&mut self, _spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
                self.plain_calls += 1;
                Ok(PropNoopSpawned)
            }

            fn spawn_with_budget(
                &mut self,
                _spec: &CommandSpec,
                _timeout: CliTimeoutSecs,
                budget_ms: u64,
            ) -> Result<Self::Handle, ProcessError> {
                self.last_budget_ms = Some(budget_ms);
                Ok(PropNoopSpawned)
            }
        }

        mod spawn_with_stop_handle {
            use super::*;

            proptest! {
                #[test]
                fn forwards_any_positive_budget_without_timeout_and_rejects_zero(
                    budget_ms in 0u64..=10_000,
                ) {
                    if let Ok(program) = ProgramName::try_new("prop-default-spawn".to_owned()) {
                        let spec = CommandSpec {
                            program,
                            args: CommandArgs::empty(),
                            stdin: CommandStdin::empty(),
                            working_dir: None,
                        };
                        let mut spy = PropBudgetDefaultSpawner::default();
                        let res = spy.spawn_with_stop_handle(&spec, None, Some(budget_ms));
                        prop_assert_eq!(spy.plain_calls, 0);
                        if budget_ms == 0 {
                            let is_timeout = matches!(
                                res,
                                Err(crate::runner::ProcessFailure::Terminal(
                                    ProcessError::TimedOut { .. }
                                ))
                            );
                            prop_assert!(is_timeout);
                        } else {
                            prop_assert!(res.is_ok());
                            prop_assert_eq!(spy.last_budget_ms, Some(budget_ms));
                        }
                    }
                }
            }
        }

        mod spawn_with_env_policy {
            use super::*;

            proptest! {
                #[test]
                fn default_delegates_to_spawn_with_stop_handle_for_any_profile_mask(
                    mask in 0u8..8,
                    budget_ms in 1u64..=10_000,
                ) {
                    let mut policy = crate::env_policy::ChildEnvPolicy::minimal();
                    for (idx, &profile) in
                        crate::env_policy::OperationalEnvProfile::members().iter().enumerate()
                    {
                        if (mask & (1u8 << idx)) != 0 {
                            policy = policy.with_profile(profile);
                        }
                    }
                    if let Ok(program) = ProgramName::try_new("prop-env-spawn".to_owned()) {
                        let spec = CommandSpec {
                            program,
                            args: CommandArgs::empty(),
                            stdin: CommandStdin::empty(),
                            working_dir: None,
                        };
                        let mut spy = PropBudgetDefaultSpawner::default();
                        let res = spy.spawn_with_env_policy(&spec, &policy, None, Some(budget_ms));
                        prop_assert!(res.is_ok());
                        prop_assert_eq!(spy.last_budget_ms, Some(budget_ms));
                    }
                }
            }
        }
    }
}
