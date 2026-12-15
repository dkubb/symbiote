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

    /// Formal proof that every valid [`symbiote_provider_contract::PromptText`] byte bound
    /// fits within [`MAX_COMMAND_STDIN_BYTES`] so prompt-to-stdin conversion is
    /// total and infallible.
    pub proof fn lemma_prompt_bytes_fit_in_command_stdin()
        ensures
            symbiote_provider_contract::MAX_PROMPT_BYTES <= MAX_COMMAND_STDIN_BYTES,
    {
    }
}

const _: () = assert!(
    symbiote_provider_contract::MAX_PROMPT_BYTES <= MAX_COMMAND_STDIN_BYTES,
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
        model: Option<&symbiote_provider_contract::ModelName>,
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
        /// [`symbiote_provider_contract::PromptText`].
        #[inline]
        #[must_use]
        pub fn from_owned_prompt(prompt: symbiote_provider_contract::PromptText) -> (out: Self)
            ensures
                out@ == prompt@,
                1 <= out@.len() && out@.len() <= symbiote_provider_contract::MAX_PROMPT_BYTES,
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
    /// [`symbiote_provider_contract::PromptText`].
    #[inline]
    #[must_use]
    pub fn from_prompt(prompt: &symbiote_provider_contract::PromptText) -> Self {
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

impl From<symbiote_provider_contract::PromptText> for CommandStdin {
    #[inline]
    fn from(prompt: symbiote_provider_contract::PromptText) -> Self {
        Self::from_owned_prompt(prompt)
    }
}

impl From<&symbiote_provider_contract::PromptText> for CommandStdin {
    #[inline]
    fn from(prompt: &symbiote_provider_contract::PromptText) -> Self {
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
#[path = "../tests/unit/runner.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/runner.rs"]
mod proptests;
