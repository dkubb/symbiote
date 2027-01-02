//! CLI provider gateway translating between Symbiote jobs and local `agy` or `codex` CLIs.
//!
//! Mirrors each provider's non-interactive command-line arguments and structured
//! output format (plain text, `agy` JSON receipt, `agy` `stream-json` NDJSON,
//! and `codex exec --json` JSONL events) fail-closed.

use core::ops::Deref;

use serde_json::Value;
use symbiote_kernel::PathText;
use symbiote_provider_contract::{
    ModelName, PromptText, ResponseSchemaProfile, parse_strict_json_value,
    provider_response_json_schema, serde_json_error_summary,
};

use crate::env_policy::{
    ChildEnvPolicy, ChildEnvPolicyError, OperationalEnvVarName, SecretEnvVarName,
    SharedBuildCacheMode,
};
use crate::runner::{
    CliTimeoutSecs, CommandArg, CommandArgs, CommandSpec, CommandStdin, LINUX_MAX_ARG_STRLEN,
    LivenessPolicy, LivenessTimeoutSecs, MAX_AGY_PRINT_PROMPT_BYTES, MAX_COMMAND_ARG_BYTES,
    ProgramName, WorkingDir,
};
use crate::static_command_arg;

verin::verus! {
    /// Maximum number of additional provider-specific CLI arguments permitted in [`ExtraCliArgs`].
    pub const MAX_EXTRA_CLI_ARGS: usize = 64;
}

/// Validated single-line extra CLI argument (`1..=4096` printable bytes).
#[verin::domain(bytes(1..=4096), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CliArg(String);

/// Role for [`OutputSchemaPath`].
pub enum OutputSchemaFile {}

/// Validated path of the file that holds the output schema for `codex` (`1..=4096` safe
/// single-line UTF-8 bytes).
pub type OutputSchemaPath = PathText<OutputSchemaFile, 4096>;

#[verin::domain(len(0..=64))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ValidExtraCliArgs(Vec<CliArg>);

/// Typed error returned when constructing [`ExtraCliArgs`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ExtraCliArgsError(String);

/// Every option that Symbiote itself passes to a provider CLI.
///
/// Commands are built from these members and [`ExtraCliArgs`] refuses each of them, so a
/// new member is reserved as soon as it exists.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum BuiltInOption {
    /// Sandbox switch of `agy` and sandbox mode of `codex`.
    #[verin(wire = "--sandbox")]
    Sandbox,
    /// Execution mode of `agy`.
    #[verin(wire = "--mode")]
    Mode,
    /// Model of either provider.
    #[verin(wire = "--model")]
    Model,
    /// Prompt of `agy`.
    #[verin(wire = "--print")]
    Print,
    /// Output format of `agy`.
    #[verin(wire = "--output-format")]
    OutputFormat,
    /// Output format of `codex`.
    #[verin(wire = "--json")]
    Json,
    /// Colour of the output of `codex`.
    #[verin(wire = "--color")]
    Color,
    /// Response schema of `agy`.
    #[verin(wire = "--json-schema")]
    JsonSchema,
    /// Response schema file of `codex`.
    #[verin(wire = "--output-schema")]
    OutputSchema,
    /// Switch that keeps `codex` from storing its session.
    #[verin(wire = "--ephemeral")]
    Ephemeral,
}

impl BuiltInOption {
    const fn reserved_for(self) -> ReservedFor {
        match self {
            Self::Sandbox | Self::Mode => ReservedFor::ExecutionMode,
            Self::Model => ReservedFor::Model,
            Self::Print => ReservedFor::Prompt,
            Self::OutputFormat
            | Self::Json
            | Self::Color
            | Self::JsonSchema
            | Self::OutputSchema
            | Self::Ephemeral => ReservedFor::Output,
        }
    }
}

verin::verus! {
    impl BuiltInOption {
        /// Spec UTF-8 wire bytes for each reserved [`BuiltInOption`] flag.
        pub(crate) open spec fn spec_wire_bytes(self) -> vstd::prelude::Seq<u8> {
            match self {
                Self::Sandbox => vstd::utf8::encode_utf8("--sandbox"@),
                Self::Mode => vstd::utf8::encode_utf8("--mode"@),
                Self::Model => vstd::utf8::encode_utf8("--model"@),
                Self::Print => vstd::utf8::encode_utf8("--print"@),
                Self::OutputFormat => vstd::utf8::encode_utf8("--output-format"@),
                Self::Json => vstd::utf8::encode_utf8("--json"@),
                Self::Color => vstd::utf8::encode_utf8("--color"@),
                Self::JsonSchema => vstd::utf8::encode_utf8("--json-schema"@),
                Self::OutputSchema => vstd::utf8::encode_utf8("--output-schema"@),
                Self::Ephemeral => vstd::utf8::encode_utf8("--ephemeral"@),
            }
        }

        /// Return the canonical NUL-free CLI flag string verified inside Verus
        /// and compile-time locked to [`BuiltInOption::as_str`].
        #[must_use]
        pub(crate) const fn wire_str(self) -> (out: &'static str)
            ensures
                vstd::utf8::encode_utf8(out@) == self.spec_wire_bytes(),
                vstd::utf8::encode_utf8(out@).len() <= crate::runner::types::MAX_COMMAND_ARG_BYTES,
                crate::runner::types::spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
        {
            match self {
                Self::Sandbox => {
                    proof {
                        vstd::prelude::reveal_strlit("--sandbox");
                        crate::runner::types::lemma_cli_ascii_encode_utf8_len("--sandbox"@);
                    }
                    "--sandbox"
                }
                Self::Mode => {
                    proof {
                        vstd::prelude::reveal_strlit("--mode");
                        crate::runner::types::lemma_cli_ascii_encode_utf8_len("--mode"@);
                    }
                    "--mode"
                }
                Self::Model => {
                    proof {
                        vstd::prelude::reveal_strlit("--model");
                        crate::runner::types::lemma_cli_ascii_encode_utf8_len("--model"@);
                    }
                    "--model"
                }
                Self::Print => {
                    proof {
                        vstd::prelude::reveal_strlit("--print");
                        crate::runner::types::lemma_cli_ascii_encode_utf8_len("--print"@);
                    }
                    "--print"
                }
                Self::OutputFormat => {
                    proof {
                        vstd::prelude::reveal_strlit("--output-format");
                        crate::runner::types::lemma_cli_ascii_encode_utf8_len("--output-format"@);
                    }
                    "--output-format"
                }
                Self::Json => {
                    proof {
                        vstd::prelude::reveal_strlit("--json");
                        crate::runner::types::lemma_cli_ascii_encode_utf8_len("--json"@);
                    }
                    "--json"
                }
                Self::Color => {
                    proof {
                        vstd::prelude::reveal_strlit("--color");
                        crate::runner::types::lemma_cli_ascii_encode_utf8_len("--color"@);
                    }
                    "--color"
                }
                Self::JsonSchema => {
                    proof {
                        vstd::prelude::reveal_strlit("--json-schema");
                        crate::runner::types::lemma_cli_ascii_encode_utf8_len("--json-schema"@);
                    }
                    "--json-schema"
                }
                Self::OutputSchema => {
                    proof {
                        vstd::prelude::reveal_strlit("--output-schema");
                        crate::runner::types::lemma_cli_ascii_encode_utf8_len("--output-schema"@);
                    }
                    "--output-schema"
                }
                Self::Ephemeral => {
                    proof {
                        vstd::prelude::reveal_strlit("--ephemeral");
                        crate::runner::types::lemma_cli_ascii_encode_utf8_len("--ephemeral"@);
                    }
                    "--ephemeral"
                }
            }
        }
    }
}

const _: () = {
    let members = BuiltInOption::members();
    let mut i = 0;
    while i < members.len() {
        let a = members[i].wire_str().as_bytes();
        let b = members[i].as_str().as_bytes();
        assert!(
            a.len() == b.len(),
            "BuiltInOption::wire_str length must match BuiltInOption::as_str"
        );
        let mut j = 0;
        while j < a.len() {
            assert!(a[j] == b[j], "BuiltInOption::wire_str bytes must match BuiltInOption::as_str");
            j += 1;
        }
        i += 1;
    }
};

/// What Symbiote sets or records itself, so that no extra argument may set it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReservedFor {
    ExecutionMode,
    WorkingDir,
    Model,
    Instructions,
    Prompt,
    Output,
    Several,
}

impl ReservedFor {
    const fn advice(self) -> &'static str {
        match self {
            Self::ExecutionMode => {
                "only `CliProviderConfig.execution_mode` sets what a worker may do"
            }
            Self::WorkingDir => "only `CliProviderConfig.working_dir` gives a worker a directory",
            Self::Model => "set `CliProviderConfig.model` instead, which is recorded",
            Self::Instructions => "set the instructions of the task route instead",
            Self::Prompt => "Symbiote sends and records the prompt itself",
            Self::Output => "Symbiote sets the output and its schema itself",
            Self::Several => "only the fields of `CliProviderConfig` set these",
        }
    }

    /// Classify the long name of an option that does what a built-in one does.
    fn from_alias(name: &str) -> Option<Self> {
        match name {
            "full-auto" | "yolo" | "ask-for-approval" | "approve-for-me" | "approval-mode"
            | "permission-mode" | "ignore-rules" | "trust" | "bypass-hook-trust" => {
                Some(Self::ExecutionMode)
            }
            "cd" | "cwd" | "working-dir" | "add-dir" | "worktree" => Some(Self::WorkingDir),
            "profile" | "oss" | "local-provider" => Some(Self::Model),
            "prompt" | "prompt-interactive" | "input-format" => Some(Self::Prompt),
            "output-last-message" | "experimental-json" => Some(Self::Output),
            "settings" => Some(Self::Several),
            _ => name.starts_with("dangerously-").then_some(Self::ExecutionMode),
        }
    }

    /// Classify a `key=value` of codex `--config`. The key may be a quoted or dotted TOML key.
    fn from_config(setting: &str) -> Option<Self> {
        let path = setting.split('=').next().unwrap_or_default();
        let key = path.split('.').next().unwrap_or_default();
        let key = key.trim_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '\''));
        match key {
            "model" | "model_provider" | "model_providers" | "profile" | "profiles" => {
                Some(Self::Model)
            }
            "approval_policy" | "default_permissions" | "permissions" | "projects" => {
                Some(Self::ExecutionMode)
            }
            _ if key.starts_with("sandbox") => Some(Self::ExecutionMode),
            _ => path.contains("instructions").then_some(Self::Instructions),
        }
    }

    /// Classify an option with one dash and its short name first.
    fn from_short(rest: &str) -> Option<Self> {
        let mut chars = rest.chars();
        match chars.next() {
            Some('s' | 'a') => Some(Self::ExecutionMode),
            Some('C') => Some(Self::WorkingDir),
            Some('m' | 'p') => Some(Self::Model),
            Some('o') => Some(Self::Output),
            Some('c') => {
                let setting = chars.as_str();
                Self::from_config(setting.strip_prefix('=').unwrap_or(setting))
            }
            _ => None,
        }
    }

    /// Classify `arg`, given the option before it that may still take it as its value.
    fn classify(open_option: Option<&str>, arg: &str) -> Option<Self> {
        if open_option.is_some_and(is_config_option)
            && let Some(reserved) = Self::from_config(arg)
        {
            return Some(reserved);
        }
        let Some(rest) = arg.strip_prefix('-') else {
            // A word that is no value of an option is the prompt.
            return open_option.is_none().then_some(Self::Prompt);
        };
        // Some CLIs also take a long name after one dash.
        let option = rest.strip_prefix('-').unwrap_or(rest);
        if option.is_empty() {
            // `-` reads the prompt from stdin and `--` makes a prompt of what follows.
            return Some(Self::Prompt);
        }
        let (name, value) = option.split_once('=').unwrap_or((option, ""));
        BuiltInOption::parse(&format!("--{name}"))
            .ok()
            .map(BuiltInOption::reserved_for)
            .or_else(|| Self::from_alias(name))
            .or_else(|| if name == "config" { Self::from_config(value) } else { None })
            .or_else(|| if rest == option { Self::from_short(rest) } else { None })
    }
}

/// Return whether `option` is `--config` of codex without its value, also with one dash.
fn is_config_option(option: &str) -> bool {
    matches!(option, "-c" | "-config" | "--config")
}

/// Return whether `option` is known to take no value, so that a word after it is a prompt.
fn is_switch(option: &str) -> bool {
    matches!(option, "--skip-git-repo-check" | "--ignore-user-config" | "--strict-config")
}

/// Return the option that may take the argument after `arg` as its value.
fn option_left_open<'a>(open_option: Option<&'a str>, arg: &'a str) -> Option<&'a str> {
    if !arg.starts_with('-') {
        // Some options take several values, but `--config` takes one.
        return open_option.filter(|&option| !is_config_option(option));
    }
    (!arg.contains('=') && !is_switch(arg)).then_some(arg)
}

verin::verus! {
    /// Bounded sequence of validated extra CLI arguments (`0..=64` entries).
    ///
    /// Refuses each option that Symbiote passes itself, and a list of others that set the same
    /// things: the sandbox, the execution and approval mode, the working directory, the model,
    /// the instructions, the prompt, and the output with its schema. The list is not complete:
    /// `-i` is a prompt for `agy` but an image for `codex`, so it stays valid.
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct ExtraCliArgs {
        items: Vec<CliArg>,
    }

    #[cfg(verus_keep_ghost)]
    impl vstd::prelude::View for ExtraCliArgs {
        type V = vstd::prelude::Seq<CliArg>;

        closed spec fn view(&self) -> vstd::prelude::Seq<CliArg> {
            self.items@
        }
    }

    /// Length-verified intermediate holding at most [`MAX_EXTRA_CLI_ARGS`] [`CliArg`] entries
    /// before reserved-option validation constructs [`ExtraCliArgs`].
    struct VerifiedExtraCliVec {
        items: Vec<CliArg>,
    }

    #[cfg(verus_keep_ghost)]
    impl vstd::prelude::View for VerifiedExtraCliVec {
        type V = vstd::prelude::Seq<CliArg>;

        closed spec fn view(&self) -> vstd::prelude::Seq<CliArg> {
            self.items@
        }
    }

    impl VerifiedExtraCliVec {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.items@.len() <= MAX_EXTRA_CLI_ARGS
        }

        fn try_new(items: Vec<CliArg>) -> (out: Result<Self, usize>)
            ensures
                match out {
                    Ok(bounded) => bounded@ == items@ && items@.len() <= MAX_EXTRA_CLI_ARGS,
                    Err(actual) => actual == items@.len() && items@.len() > MAX_EXTRA_CLI_ARGS,
                },
        {
            if items.len() > MAX_EXTRA_CLI_ARGS {
                Err(items.len())
            } else {
                Ok(Self { items })
            }
        }

        #[inline]
        fn as_slice(&self) -> (out: &[CliArg])
            ensures
                out@ == self@,
                out@.len() <= MAX_EXTRA_CLI_ARGS,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.items.as_slice()
        }

        #[inline]
        fn into_extra_cli_args(self) -> (out: ExtraCliArgs)
            ensures
                out@ == self@,
                out@.len() <= MAX_EXTRA_CLI_ARGS,
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            ExtraCliArgs { items: self.items }
        }
    }

    impl ExtraCliArgs {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.items@.len() <= MAX_EXTRA_CLI_ARGS
        }

        /// Construct an empty [`ExtraCliArgs`] list.
        #[inline]
        #[must_use]
        pub const fn empty() -> (out: Self)
            ensures
                out@.len() == 0,
        {
            Self { items: Vec::new() }
        }

        /// Borrow the underlying slice of validated [`CliArg`] entries.
        #[inline]
        #[must_use]
        pub fn as_slice(&self) -> (out: &[CliArg])
            ensures
                out@ == self@,
                out@.len() <= MAX_EXTRA_CLI_ARGS,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.items.as_slice()
        }
    }
}

impl Clone for ExtraCliArgs {
    #[inline]
    fn clone(&self) -> Self {
        Self { items: self.items.clone() }
    }
}

impl Default for ExtraCliArgs {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

impl ExtraCliArgs {
    /// Validate `args` against [`MAX_EXTRA_CLI_ARGS`] and the settings that Symbiote
    /// reserves, and construct [`ExtraCliArgs`].
    ///
    /// # Errors
    ///
    /// Returns [`ExtraCliArgsError`] if `args.len() > MAX_EXTRA_CLI_ARGS` or if any entry
    /// is an option that Symbiote passes, is on the list of [`ExtraCliArgs`], or is a word
    /// that can only be a prompt.
    pub fn try_new(args: Vec<CliArg>) -> Result<Self, ExtraCliArgsError> {
        let bounded = VerifiedExtraCliVec::try_new(args).map_err(|actual| {
            ExtraCliArgsError(format!(
                "extra CLI argument count {actual} exceeds maximum {MAX_EXTRA_CLI_ARGS}"
            ))
        })?;
        let mut open_option = None;
        for (index, arg) in bounded.as_slice().iter().enumerate() {
            if let Some(reserved) = ReservedFor::classify(open_option, arg.as_str()) {
                // The argument may hold a secret, so the error only counts to it.
                return Err(ExtraCliArgsError(format!(
                    "extra CLI argument {} is reserved: {}",
                    index + 1,
                    reserved.advice()
                )));
            }
            open_option = option_left_open(open_option, arg.as_str());
        }
        Ok(bounded.into_extra_cli_args())
    }
}

impl Deref for ExtraCliArgs {
    type Target = [CliArg];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

impl serde::Serialize for ExtraCliArgs {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.items.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for ExtraCliArgs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let validated = ValidExtraCliArgs::deserialize(deserializer)?;
        Self::try_new(validated.into_inner()).map_err(serde::de::Error::custom)
    }
}

impl schemars::JsonSchema for ExtraCliArgs {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("ExtraCliArgs")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        ValidExtraCliArgs::json_schema(generator)
    }
}

/// Closed set of supported local agent CLI providers.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CliProviderKind {
    /// Google Antigravity CLI (`agy`).
    #[verin(wire = "agy")]
    Agy,
    /// Codex CLI (`codex`).
    #[verin(wire = "codex")]
    Codex,
}

verin::verus! {
    impl CliProviderKind {
        /// Return the maximum [`PromptText`] UTF-8 byte length accepted by this local
        /// CLI provider.
        ///
        /// `agy` delivers prompts via `--print=<prompt>` on argv and enforces
        /// [`MAX_AGY_PRINT_PROMPT_BYTES`] (`131_063`) so the encoded argument plus
        /// trailing NUL byte fits within Linux [`LINUX_MAX_ARG_STRLEN`] (`131_072`).
        /// `codex` delivers prompts on `stdin` and preserves the full
        /// [`symbiote_provider_contract::MAX_PROMPT_BYTES`] (`131_072`).
        #[inline]
        #[must_use]
        pub const fn max_prompt_bytes(self) -> (out: usize)
            ensures
                self == Self::Agy ==> out == MAX_AGY_PRINT_PROMPT_BYTES,
                self == Self::Codex ==> out == symbiote_provider_contract::MAX_PROMPT_BYTES,
                out <= symbiote_provider_contract::MAX_PROMPT_BYTES,
        {
            match self {
                Self::Agy => MAX_AGY_PRINT_PROMPT_BYTES,
                Self::Codex => symbiote_provider_contract::MAX_PROMPT_BYTES,
            }
        }
    }
}

impl CliProviderKind {
    /// Return the default [`ProgramName`] resolved from `PATH`.
    #[inline]
    #[must_use]
    pub const fn default_program(self) -> ProgramName {
        match self {
            Self::Agy => ProgramName::AGY,
            Self::Codex => ProgramName::CODEX,
        }
    }

    /// Return the [`ResponseSchemaProfile`] enforced by this local CLI provider.
    #[inline]
    #[must_use]
    pub const fn schema_profile(self) -> ResponseSchemaProfile {
        match self {
            Self::Agy => ResponseSchemaProfile::Standard,
            Self::Codex => ResponseSchemaProfile::OpenAiStrict,
        }
    }

    /// Return the default non-secret [`ChildEnvPolicy`] for this local CLI
    /// provider (`0` secrets forwarded by default).
    #[inline]
    #[must_use]
    pub fn default_env_policy(self) -> ChildEnvPolicy {
        match self {
            Self::Agy => ChildEnvPolicy::network_proxy_and_ca(),
            Self::Codex => ChildEnvPolicy::codex_operational(),
        }
    }
}

/// Closed set selecting the sandbox execution mode for local CLI workers.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CliExecutionMode {
    /// Read-only sandbox mode (`agy --mode plan`, `codex --sandbox read-only`).
    #[verin(wire = "read-only")]
    ReadOnly,
    /// Workspace-write sandbox mode (`agy --mode auto`, `codex --sandbox workspace-write`).
    #[verin(wire = "workspace-write")]
    WorkspaceWrite,
}

impl Default for CliExecutionMode {
    #[inline]
    fn default() -> Self {
        Self::ReadOnly
    }
}

/// Configuration for invoking a local agent CLI binary as a provider.
///
/// Defaults resolve `agy` or `codex` from `PATH` in [`CliExecutionMode::ReadOnly`]
/// with zero hardcoded machine paths and a non-secret operational
/// [`ChildEnvPolicy`] (`0` secrets forwarded unless explicitly opted in).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CliProviderConfig {
    /// Target local CLI provider kind.
    pub provider: CliProviderKind,
    /// Validated executable binary name resolved via `PATH` or explicit override.
    pub program: ProgramName,
    /// Sandbox execution mode (`read-only` by default; `workspace-write` opt-in).
    pub execution_mode: CliExecutionMode,
    /// Bounded provider-specific CLI arguments, passed after the argument that gives the prompt.
    pub extra_args: ExtraCliArgs,
    /// Optional validated model identifier passed via `--model`.
    pub model: Option<ModelName>,
    /// Optional validated working directory for child process execution.
    pub working_dir: Option<WorkingDir>,
    /// Bounded per-job wall-clock timeout in seconds (`1..=3_600`, default `300`).
    pub timeout_secs: CliTimeoutSecs,
    /// Optional bounded per-job liveness inactivity timeout in seconds (`1..=3_600`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liveness_timeout_secs: Option<LivenessTimeoutSecs>,
    /// Scoped child-process environment passthrough policy (`0` secrets by default).
    pub env_policy: ChildEnvPolicy,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CliProviderConfigWire {
    provider: CliProviderKind,
    program: ProgramName,
    #[serde(default)]
    execution_mode: CliExecutionMode,
    #[serde(default)]
    extra_args: ExtraCliArgs,
    #[serde(default)]
    model: Option<ModelName>,
    #[serde(default)]
    working_dir: Option<WorkingDir>,
    #[serde(default)]
    timeout_secs: CliTimeoutSecs,
    #[serde(default)]
    liveness_timeout_secs: Option<LivenessTimeoutSecs>,
    #[serde(default)]
    env_policy: Option<ChildEnvPolicy>,
}

impl<'de> serde::Deserialize<'de> for CliProviderConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = CliProviderConfigWire::deserialize(deserializer)?;
        let env_policy = wire.env_policy.unwrap_or_else(|| wire.provider.default_env_policy());
        Ok(Self {
            provider: wire.provider,
            program: wire.program,
            execution_mode: wire.execution_mode,
            extra_args: wire.extra_args,
            model: wire.model,
            working_dir: wire.working_dir,
            timeout_secs: wire.timeout_secs,
            liveness_timeout_secs: wire.liveness_timeout_secs,
            env_policy,
        })
    }
}

impl CliProviderConfig {
    /// Construct a default [`CliProviderConfig`] resolving the binary from `PATH`
    /// in [`CliExecutionMode::ReadOnly`] with a zero-secret operational
    /// [`ChildEnvPolicy`].
    #[must_use]
    pub fn new(provider: CliProviderKind) -> Self {
        Self {
            provider,
            program: provider.default_program(),
            execution_mode: CliExecutionMode::ReadOnly,
            extra_args: ExtraCliArgs::empty(),
            model: None,
            working_dir: None,
            timeout_secs: CliTimeoutSecs::DEFAULT,
            liveness_timeout_secs: None,
            env_policy: provider.default_env_policy(),
        }
    }

    /// Construct a default configuration for the `agy` CLI (`0` secrets).
    #[must_use]
    pub fn agy() -> Self {
        Self::new(CliProviderKind::Agy)
    }

    /// Construct a default configuration for the `codex` CLI (`0` secrets).
    #[must_use]
    pub fn codex() -> Self {
        Self::new(CliProviderKind::Codex)
    }

    /// Override the sandbox [`CliExecutionMode`] for this provider configuration.
    #[inline]
    #[must_use]
    pub fn with_execution_mode(mut self, execution_mode: CliExecutionMode) -> Self {
        self.execution_mode = execution_mode;
        self
    }

    /// Override the bounded per-job wall-clock timeout for this provider configuration.
    #[inline]
    #[must_use]
    pub fn with_timeout_secs(mut self, timeout_secs: CliTimeoutSecs) -> Self {
        self.timeout_secs = timeout_secs;
        self
    }

    /// Override the optional bounded per-job liveness inactivity timeout for this
    /// provider configuration.
    #[inline]
    #[must_use]
    pub fn with_liveness_timeout_secs(
        mut self,
        liveness_timeout_secs: Option<LivenessTimeoutSecs>,
    ) -> Self {
        self.liveness_timeout_secs = liveness_timeout_secs;
        self
    }

    /// Return the combined [`LivenessPolicy`] derived from `timeout_secs` and
    /// `liveness_timeout_secs`.
    #[inline]
    #[must_use]
    pub const fn liveness_policy(&self) -> LivenessPolicy {
        LivenessPolicy::new(self.timeout_secs, self.liveness_timeout_secs)
    }

    /// Override the shared Rust build-cache mode injected via [`Self::env_policy`].
    #[inline]
    #[must_use]
    pub fn with_build_cache(mut self, build_cache: SharedBuildCacheMode) -> Self {
        self.env_policy = self.env_policy.with_build_cache(build_cache);
        self
    }

    /// Borrow the active [`SharedBuildCacheMode`] configured on [`Self::env_policy`].
    #[inline]
    #[must_use]
    pub const fn build_cache(&self) -> &SharedBuildCacheMode {
        self.env_policy.build_cache()
    }

    /// Override the scoped [`ChildEnvPolicy`] enforced for this provider's
    /// child invocations.
    #[inline]
    #[must_use]
    pub fn with_env_policy(mut self, env_policy: ChildEnvPolicy) -> Self {
        self.env_policy = env_policy;
        self
    }

    /// Add one validated non-secret [`OperationalEnvVarName`] to this
    /// provider's scoped [`ChildEnvPolicy`].
    ///
    /// # Errors
    ///
    /// Returns [`ChildEnvPolicyError::TooManyOperationalVars`] when adding a
    /// distinct entry exceeds [`crate::MAX_OPERATIONAL_ENV_VARS`].
    pub fn try_with_operational_env_var(
        mut self,
        var: OperationalEnvVarName,
    ) -> Result<Self, ChildEnvPolicyError> {
        self.env_policy = self.env_policy.try_with_operational_var(var)?;
        Ok(self)
    }

    /// Opt in one explicit [`SecretEnvVarName`] strictly for this provider's
    /// child invocations.
    ///
    /// # Errors
    ///
    /// Returns [`ChildEnvPolicyError::TooManySecretVars`] when adding a
    /// distinct entry exceeds [`crate::MAX_SECRET_ENV_VARS`].
    pub fn try_with_secret_env_var(
        mut self,
        var: SecretEnvVarName,
    ) -> Result<Self, ChildEnvPolicyError> {
        self.env_policy = self.env_policy.try_with_secret_var(var)?;
        Ok(self)
    }
}

/// Typed fail-closed error returned when extracting assistant text from CLI stdout fails.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CliGatewayError {
    /// CLI standard output was empty or whitespace-only.
    #[error("cli provider wrote empty stdout")]
    EmptyOutput,
    /// CLI output reported a provider-side error status or failure event.
    #[error("cli provider reported error: {0}")]
    ProviderReportedError(String),
    /// CLI JSON or JSONL stream could not be decoded according to the provider grammar.
    #[error("malformed cli provider output: {0}")]
    MalformedProviderOutput(String),
    /// CLI stream finished without emitting an assistant response.
    #[error("cli provider output did not include assistant text")]
    MissingAssistantText,
}

/// Typed fail-closed error returned when building a provider [`CommandSpec`]
/// would violate an OS command-line argument boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum CliCommandSpecError {
    /// The provider delivers prompts via argv and the encoded prompt argument plus
    /// trailing NUL byte would exceed Linux [`LINUX_MAX_ARG_STRLEN`] (`131_072`).
    #[error(
        "provider `{provider}` argv prompt length {actual} bytes exceeds maximum {max} bytes (encoded argv with NUL would exceed {LINUX_MAX_ARG_STRLEN} bytes)"
    )]
    ArgvPromptTooLarge {
        /// Target provider whose argv prompt bound was exceeded.
        provider: CliProviderKind,
        /// Observed `PromptText` UTF-8 byte length.
        actual: usize,
        /// Maximum permitted `PromptText` UTF-8 byte length for this provider.
        max: usize,
    },
    /// The provider's inline JSON Schema argument exceeded [`MAX_COMMAND_ARG_BYTES`].
    #[error(
        "provider `{provider}` inline JSON schema length {actual} bytes exceeds maximum {MAX_COMMAND_ARG_BYTES} bytes"
    )]
    JsonSchemaArgTooLarge {
        /// Target provider whose inline schema argument bound was exceeded.
        provider: CliProviderKind,
        /// Observed compact JSON schema UTF-8 byte length.
        actual: usize,
    },
}

fn build_agy_args(
    config: &CliProviderConfig,
    prompt: &PromptText,
    json_schema: &Value,
) -> Result<CommandArgs, CliCommandSpecError> {
    let mode_arg = match config.execution_mode {
        CliExecutionMode::ReadOnly => static_command_arg!("plan"),
        CliExecutionMode::WorkspaceWrite => static_command_arg!("auto"),
    };
    let print_prompt = CommandArg::try_agy_print_prompt(prompt).map_err(|actual| {
        CliCommandSpecError::ArgvPromptTooLarge {
            provider: CliProviderKind::Agy,
            actual,
            max: MAX_AGY_PRINT_PROMPT_BYTES,
        }
    })?;
    let schema_arg = CommandArg::try_from_json(json_schema).map_err(|_| {
        CliCommandSpecError::JsonSchemaArgTooLarge {
            provider: CliProviderKind::Agy,
            actual: json_schema.to_string().len(),
        }
    })?;
    Ok(CommandArgs::from_provider_parts(
        &[
            CommandArg::from(BuiltInOption::Sandbox),
            CommandArg::from(BuiltInOption::OutputFormat),
            static_command_arg!("json"),
            CommandArg::from(BuiltInOption::Mode),
            mode_arg,
        ],
        Some((BuiltInOption::JsonSchema, schema_arg)),
        config.model.as_ref(),
        print_prompt,
        &config.extra_args,
    ))
}

/// Build the exact non-interactive [`CommandSpec`] for `config` and `prompt`.
///
/// Pure and deterministic: omits any filesystem-backed `--output-schema` file
/// path. Use [`build_command_spec_with_output_schema`] when supplying an
/// exclusively created JSON Schema file path for [`CliProviderKind::Codex`].
///
/// - For [`CliProviderKind::Agy`], uses `--sandbox --output-format json --mode plan`
///   under [`CliExecutionMode::ReadOnly`] or `--mode auto` under
///   [`CliExecutionMode::WorkspaceWrite`], attaches `--json-schema` carrying the
///   compact [`provider_response_json_schema`] JSON so `agy` natively enforces
///   the structured `ProviderResponseDto` shape, and passes `--print=<prompt>`
///   with empty `stdin` so leading `-` values are never parsed as flags and
///   `stdin` closes immediately.
/// - For [`CliProviderKind::Codex`], uses
///   `exec --json --ephemeral --sandbox read-only --color never` under
///   [`CliExecutionMode::ReadOnly`] or `--sandbox workspace-write` under
///   [`CliExecutionMode::WorkspaceWrite`] with `-` so instructions stream via
///   `stdin` without shell or `ARG_MAX` limits.
///
/// [`CliProviderConfig::extra_args`] come last, so an extra option that takes a value can't take
/// one of Symbiote's own arguments.
///
/// # Errors
///
/// Returns [`CliCommandSpecError::ArgvPromptTooLarge`] when [`CliProviderKind::Agy`]
/// receives a `prompt` exceeding [`MAX_AGY_PRINT_PROMPT_BYTES`] (`131_063`) so the
/// encoded `--print=<prompt>` argument plus trailing NUL never exceeds Linux
/// [`LINUX_MAX_ARG_STRLEN`] (`131_072`).
pub fn build_command_spec(
    config: &CliProviderConfig,
    prompt: &PromptText,
) -> Result<CommandSpec, CliCommandSpecError> {
    build_command_spec_with_output_schema(config, prompt, None)
}

pub(crate) fn build_codex_command_spec(
    config: &CliProviderConfig,
    prompt: &PromptText,
    output_schema_path: Option<&OutputSchemaPath>,
) -> CommandSpec {
    let sandbox_arg = match config.execution_mode {
        CliExecutionMode::ReadOnly => static_command_arg!("read-only"),
        CliExecutionMode::WorkspaceWrite => static_command_arg!("workspace-write"),
    };
    let schema_flag =
        output_schema_path.map(|path| (BuiltInOption::OutputSchema, CommandArg::from(path)));
    let args = CommandArgs::from_provider_parts(
        &[
            static_command_arg!("exec"),
            CommandArg::from(BuiltInOption::Json),
            CommandArg::from(BuiltInOption::Ephemeral),
            CommandArg::from(BuiltInOption::Sandbox),
            sandbox_arg,
            CommandArg::from(BuiltInOption::Color),
            static_command_arg!("never"),
        ],
        schema_flag,
        config.model.as_ref(),
        static_command_arg!("-"),
        &config.extra_args,
    );
    CommandSpec {
        program: config.program.clone(),
        args,
        stdin: CommandStdin::from(prompt),
        working_dir: config.working_dir.clone(),
    }
}

/// Build the exact non-interactive [`CommandSpec`] for `config` and `prompt`,
/// attaching `--output-schema <FILE>` for [`CliProviderKind::Codex`] when
/// `output_schema_path` is provided.
///
/// Pure and deterministic: never performs filesystem I/O. Callers that run
/// `codex` (such as [`crate::CliWorkerPort`] and
/// [`crate::ConcurrentCliWorkerPort`]) manage the RAII temporary schema file
/// lifecycle around child execution and pass its validated path here.
///
/// # Errors
///
/// Returns [`CliCommandSpecError::ArgvPromptTooLarge`] when [`CliProviderKind::Agy`]
/// receives a `prompt` exceeding [`MAX_AGY_PRINT_PROMPT_BYTES`] (`131_063`).
pub fn build_command_spec_with_output_schema(
    config: &CliProviderConfig,
    prompt: &PromptText,
    output_schema_path: Option<&OutputSchemaPath>,
) -> Result<CommandSpec, CliCommandSpecError> {
    match config.provider {
        CliProviderKind::Agy => {
            let args = build_agy_args(config, prompt, &provider_response_json_schema())?;
            Ok(CommandSpec {
                program: config.program.clone(),
                args,
                stdin: CommandStdin::empty(),
                working_dir: config.working_dir.clone(),
            })
        }
        CliProviderKind::Codex => Ok(build_codex_command_spec(config, prompt, output_schema_path)),
    }
}

/// Extract the final assistant text payload from provider-specific CLI `stdout`.
///
/// Supports plain text, `agy` JSON receipts (`.structured_output` or `.response`),
/// `agy` `stream-json` NDJSON streams ending in an `event == "result"` entry,
/// and `codex exec --json` JSONL event streams (`item.completed` or `agent_message`).
///
/// # Errors
///
/// Returns [`CliGatewayError`] when stdout is empty, reports a provider error,
/// contains malformed JSON/JSONL, or lacks an assistant response.
pub fn extract_cli_assistant_text(
    provider: CliProviderKind,
    stdout: &str,
) -> Result<String, CliGatewayError> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err(CliGatewayError::EmptyOutput);
    }
    match provider {
        CliProviderKind::Agy => extract_agy_stdout(trimmed),
        CliProviderKind::Codex => extract_codex_stdout(trimmed),
    }
}

fn is_direct_provider_response_object(map: &serde_json::Map<String, Value>) -> bool {
    map.contains_key("outcome")
        && map.contains_key("context_delta")
        && map.keys().all(|key| matches!(key.as_str(), "outcome" | "context_delta" | "expansion"))
}

fn extract_agy_stdout(trimmed: &str) -> Result<String, CliGatewayError> {
    if !trimmed.starts_with('{') {
        return Ok(trimmed.to_owned());
    }

    if let Ok(Value::Object(map)) = parse_strict_json_value(trimmed) {
        if map.contains_key("event") {
            return extract_agy_ndjson(trimmed);
        }
        if map.contains_key("status")
            || map.contains_key("response")
            || map.contains_key("structured_output")
        {
            return extract_agy_receipt(&map);
        }
        if is_direct_provider_response_object(&map) {
            return Ok(trimmed.to_owned());
        }
        return Err(CliGatewayError::MalformedProviderOutput(
            "unrecognized JSON receipt object from agy".to_owned(),
        ));
    }

    if trimmed.contains('\n') {
        return extract_agy_ndjson(trimmed);
    }

    Err(CliGatewayError::MalformedProviderOutput("invalid JSON receipt from agy".to_owned()))
}

fn extract_agy_receipt(map: &serde_json::Map<String, Value>) -> Result<String, CliGatewayError> {
    let Some(status_val) = map.get("status") else {
        return Err(CliGatewayError::MalformedProviderOutput(
            "agy receipt missing string `status` field".to_owned(),
        ));
    };
    let Some(status) = status_val.as_str() else {
        return Err(CliGatewayError::MalformedProviderOutput(
            "agy receipt `status` field must be a string".to_owned(),
        ));
    };
    if status != "SUCCESS" {
        let detail = map.get("error").and_then(Value::as_str).unwrap_or(status);
        return Err(CliGatewayError::ProviderReportedError(detail.to_owned()));
    }

    if let Some(structured) = map.get("structured_output")
        && !structured.is_null()
    {
        return Ok(structured.to_string());
    }

    if let Some(response) = map.get("response").and_then(Value::as_str)
        && !response.trim().is_empty()
    {
        return Ok(response.to_owned());
    }

    Err(CliGatewayError::MissingAssistantText)
}

fn extract_agy_ndjson(trimmed: &str) -> Result<String, CliGatewayError> {
    let mut last_event: Option<serde_json::Map<String, Value>> = None;
    for line in trimmed.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let value = parse_strict_json_value(line).map_err(|err| {
            CliGatewayError::MalformedProviderOutput(serde_json_error_summary(&err))
        })?;
        let Some(obj) = value.as_object() else {
            return Err(CliGatewayError::MalformedProviderOutput(
                "expected JSON object in agy stream-json".to_owned(),
            ));
        };
        last_event = Some(obj.clone());
    }

    let Some(final_obj) =
        last_event.filter(|obj| obj.get("event").and_then(Value::as_str) == Some("result"))
    else {
        return Err(CliGatewayError::MissingAssistantText);
    };

    let Some(result_obj) = final_obj.get("result").and_then(Value::as_object) else {
        return Err(CliGatewayError::MalformedProviderOutput(
            "agy result event missing object `result` field".to_owned(),
        ));
    };

    extract_agy_receipt(result_obj)
}

fn extract_codex_stdout(trimmed: &str) -> Result<String, CliGatewayError> {
    if !trimmed.starts_with('{') {
        return Ok(trimmed.to_owned());
    }

    if !trimmed.contains('\n')
        && let Ok(Value::Object(map)) = parse_strict_json_value(trimmed)
        && !map.contains_key("type")
    {
        return Ok(trimmed.to_owned());
    }

    let mut last_text: Option<String> = None;
    let mut pending_error: Option<String> = None;
    for line in trimmed.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let value = parse_strict_json_value(line).map_err(|err| {
            CliGatewayError::MalformedProviderOutput(serde_json_error_summary(&err))
        })?;
        let Some(obj) = value.as_object() else {
            return Err(CliGatewayError::MalformedProviderOutput(
                "expected JSON object in codex JSONL stream".to_owned(),
            ));
        };

        match obj.get("type").and_then(Value::as_str) {
            Some("error") => {
                let detail = obj.get("message").and_then(Value::as_str).unwrap_or("error");
                pending_error = Some(detail.to_owned());
            }
            Some("turn.failed") => {
                let detail = obj
                    .get("error")
                    .and_then(Value::as_object)
                    .and_then(|err_obj| err_obj.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("turn failed");
                return Err(CliGatewayError::ProviderReportedError(detail.to_owned()));
            }
            Some("turn.started") => {
                last_text = None;
            }
            Some("turn.completed") => {
                pending_error = None;
            }
            Some("item.completed") => {
                if let Some(item) = obj.get("item").and_then(Value::as_object)
                    && let Some(text) = extract_codex_item_text(item)
                {
                    last_text = Some(text);
                }
            }
            Some("agent_message") => {
                if let Some(text) = obj.get("text").and_then(Value::as_str)
                    && !text.trim().is_empty()
                {
                    last_text = Some(text.to_owned());
                }
            }
            _ => {}
        }
    }

    if let Some(detail) = pending_error {
        return Err(CliGatewayError::ProviderReportedError(detail));
    }

    last_text.ok_or(CliGatewayError::MissingAssistantText)
}

fn extract_codex_item_text(item: &serde_json::Map<String, Value>) -> Option<String> {
    match item.get("type").and_then(Value::as_str) {
        Some("agent_message") => item
            .get("text")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(ToOwned::to_owned),
        Some("message") => {
            let mut combined = String::new();
            for part in item.get("content").and_then(Value::as_array).into_iter().flatten() {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    combined.push_str(text);
                }
            }
            (!combined.trim().is_empty()).then_some(combined)
        }
        _ => None,
    }
}

#[cfg(test)]
#[path = "../tests/unit/provider.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/provider.rs"]
mod proptests;
