//! Bounded command, exit, and timeout domain types for local CLI execution.

use core::borrow::Borrow;
use core::cmp::Ordering;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::num::NonZeroU16;
use core::ops::Deref;
use core::str::FromStr;
use core::time::Duration;
use std::ffi::OsStr;

use symbiote_kernel::PathText;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, View, int, reveal_strlit, use_type_invariant};
#[cfg(verus_keep_ghost)]
use vstd::std_specs::iter::IteratorSpec;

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
                1 <= self@ && self@ <= 3_600,
                out == (self@ as u64) * 1_000,
                1_000 <= out && out <= 3_600_000,
        {
            (self.as_u16() as u64) * 1_000
        }

        /// Clamp `raw` into the valid timeout domain `1..=3_600`.
        #[inline]
        #[must_use]
        pub(crate) const fn saturating_from_u16(raw: u16) -> (out: Self)
            ensures
                raw == 0 ==> out@ == 1,
                1 <= raw && raw <= 3_600 ==> out@ == raw,
                raw > 3_600 ==> out@ == 3_600,
        {
            match NonZeroU16::new(raw) {
                None => Self::const_new::<1>(),
                Some(nz) => match Self::try_new(nz) {
                    Ok(val) => val,
                    Err(_) => Self::const_new::<3_600>(),
                },
            }
        }
    }
}

impl Default for CliTimeoutSecs {
    #[inline]
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Default per-job liveness inactivity timeout in seconds (`120`).
pub const DEFAULT_LIVENESS_TIMEOUT_SECS: u16 = 120;

/// Maximum permitted per-job liveness inactivity timeout in seconds (`3_600`).
pub const MAX_LIVENESS_TIMEOUT_SECS: u16 = MAX_CLI_TIMEOUT_SECS;

/// Bounded per-job liveness inactivity timeout in seconds (`1..=3_600`).
///
/// Backed by [`NonZeroU16`] so `0` is unrepresentable in layout and
/// `Option<LivenessTimeoutSecs>` carries zero size overhead.
#[verin::domain(1..=3_600)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LivenessTimeoutSecs(NonZeroU16);

const _: () =
    assert!(core::mem::size_of::<Option<LivenessTimeoutSecs>>() == core::mem::size_of::<u16>());

impl LivenessTimeoutSecs {
    /// Default bounded liveness inactivity timeout (`120s`).
    pub const DEFAULT: Self = Self::const_new::<DEFAULT_LIVENESS_TIMEOUT_SECS>();

    /// Maximum bounded liveness inactivity timeout (`3_600s`).
    pub const MAX: Self = Self::const_new::<MAX_LIVENESS_TIMEOUT_SECS>();

    /// Return the liveness timeout as a [`Duration`].
    #[inline]
    #[must_use]
    pub const fn as_duration(self) -> Duration {
        Duration::from_secs(self.as_u16() as u64)
    }
}

impl Default for LivenessTimeoutSecs {
    #[inline]
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Closed three-state evaluation of a running worker against a [`LivenessPolicy`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LivenessState {
    /// Worker is within both hard wall-clock and liveness inactivity bounds.
    #[verin(wire = "active")]
    Active,
    /// Worker emitted zero activity beyond its liveness bound before the hard timeout.
    #[verin(wire = "stalled")]
    Stalled,
    /// Worker reached its hard wall-clock timeout bound.
    #[verin(wire = "hard_timed_out")]
    HardTimedOut,
}

verin::verus! {
    impl LivenessTimeoutSecs {
        /// Return the underlying liveness timeout duration in seconds (`1..=3_600`).
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                1 <= out && out <= 3_600,
        {
            self.as_inner().get()
        }

        /// Return the liveness timeout duration in milliseconds (`1_000..=3_600_000`).
        #[inline]
        #[must_use]
        pub const fn as_millis(self) -> (out: u64)
            ensures
                1 <= self@ && self@ <= 3_600,
                out == (self@ as u64) * 1_000,
                1_000 <= out && out <= 3_600_000,
        {
            (self.as_u16() as u64) * 1_000
        }
    }

    /// Combined hard wall-clock and optional liveness-inactivity timeout policy.
    ///
    /// Allows workers making active progress to run up to `hard_timeout` while
    /// terminating silent or stalled workers once inactivity reaches
    /// `liveness_timeout`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct LivenessPolicy {
        hard_timeout: CliTimeoutSecs,
        liveness_timeout: Option<LivenessTimeoutSecs>,
    }

    impl LivenessPolicy {
        /// Spec projection of this [`LivenessPolicy`]'s hard wall-clock timeout.
        pub closed spec fn spec_hard_timeout(self) -> CliTimeoutSecs {
            self.hard_timeout
        }

        /// Spec projection of this [`LivenessPolicy`]'s optional liveness timeout.
        pub closed spec fn spec_liveness_timeout(self) -> Option<LivenessTimeoutSecs> {
            self.liveness_timeout
        }

        /// Spec classification of `(total_elapsed_ms, idle_elapsed_ms)` under this policy.
        pub open spec fn spec_evaluate_elapsed_ms(
            self,
            total_elapsed_ms: u64,
            idle_elapsed_ms: u64,
        ) -> LivenessState {
            if total_elapsed_ms >= (self.spec_hard_timeout()@ as u64) * 1_000 {
                LivenessState::HardTimedOut
            } else {
                match self.spec_liveness_timeout() {
                    Some(live) if idle_elapsed_ms >= (live@ as u64) * 1_000 => LivenessState::Stalled,
                    _ => LivenessState::Active,
                }
            }
        }

        /// Construct a [`LivenessPolicy`] combining a hard wall-clock cap with an
        /// optional liveness inactivity bound.
        #[inline]
        #[must_use]
        pub const fn new(
            hard_timeout: CliTimeoutSecs,
            liveness_timeout: Option<LivenessTimeoutSecs>,
        ) -> (out: Self)
            ensures
                out.spec_hard_timeout() == hard_timeout,
                out.spec_liveness_timeout() == liveness_timeout,
        {
            Self { hard_timeout, liveness_timeout }
        }

        /// Return the configured hard wall-clock [`CliTimeoutSecs`].
        #[inline]
        #[must_use]
        pub const fn hard_timeout(self) -> (out: CliTimeoutSecs)
            ensures
                out == self.spec_hard_timeout(),
        {
            self.hard_timeout
        }

        /// Return the configured optional [`LivenessTimeoutSecs`].
        #[inline]
        #[must_use]
        pub const fn liveness_timeout(self) -> (out: Option<LivenessTimeoutSecs>)
            ensures
                out == self.spec_liveness_timeout(),
        {
            self.liveness_timeout
        }

        /// Return the effective liveness inactivity threshold in milliseconds,
        /// clamped to `hard_timeout.as_millis()`.
        #[inline]
        #[must_use]
        pub const fn effective_liveness_ms(self) -> (out: Option<u64>)
            ensures
                match (self.spec_liveness_timeout(), out) {
                    (None, None) => true,
                    (Some(live), Some(ms)) => {
                        let hard_ms = (self.spec_hard_timeout()@ as u64) * 1_000;
                        let live_ms = (live@ as u64) * 1_000;
                        ms == if live_ms <= hard_ms { live_ms } else { hard_ms }
                            && ms <= hard_ms
                    }
                    _ => false,
                },
        {
            match self.liveness_timeout {
                None => None,
                Some(live) => {
                    let hard_ms = self.hard_timeout.as_millis();
                    let live_ms = live.as_millis();
                    if live_ms <= hard_ms {
                        Some(live_ms)
                    } else {
                        Some(hard_ms)
                    }
                }
            }
        }

        /// Evaluate total elapsed milliseconds and idle inactivity milliseconds
        /// against this [`LivenessPolicy`].
        #[inline]
        #[must_use]
        pub const fn evaluate_elapsed_ms(
            self,
            total_elapsed_ms: u64,
            idle_elapsed_ms: u64,
        ) -> (out: LivenessState)
            ensures
                out == self.spec_evaluate_elapsed_ms(total_elapsed_ms, idle_elapsed_ms),
                total_elapsed_ms >= (self.spec_hard_timeout()@ as u64) * 1_000
                    ==> out == LivenessState::HardTimedOut,
                self.spec_liveness_timeout().is_none() ==> out != LivenessState::Stalled,
        {
            if total_elapsed_ms >= self.hard_timeout.as_millis() {
                return LivenessState::HardTimedOut;
            }
            match self.liveness_timeout {
                Some(live) => {
                    if idle_elapsed_ms >= live.as_millis() {
                        LivenessState::Stalled
                    } else {
                        LivenessState::Active
                    }
                }
                None => LivenessState::Active,
            }
        }
    }

    /// Formal proof that hard wall-clock expiry dominates liveness evaluation,
    /// active workers stay [`LivenessState::Active`], and disabled liveness
    /// never classifies a worker as [`LivenessState::Stalled`].
    pub proof fn lemma_liveness_policy_precedence(
        tracked policy: LivenessPolicy,
        total_elapsed_ms: u64,
        idle_elapsed_ms: u64,
    )
        ensures
            total_elapsed_ms >= (policy.spec_hard_timeout()@ as u64) * 1_000
                ==> policy.spec_evaluate_elapsed_ms(total_elapsed_ms, idle_elapsed_ms)
                    == LivenessState::HardTimedOut,
            policy.spec_liveness_timeout().is_none()
                ==> policy.spec_evaluate_elapsed_ms(total_elapsed_ms, idle_elapsed_ms)
                    != LivenessState::Stalled,
            match policy.spec_liveness_timeout() {
                Some(live) => {
                    (live@ as u64) * 1_000 >= 1_000 && (live@ as u64) * 1_000 <= 3_600_000
                }
                None => true,
            },
    {
        match policy.liveness_timeout {
            Some(live) => {
                vstd::prelude::use_type_invariant(&live);
            }
            None => {}
        }
    }
}

verin::verus! {
    /// Maximum number of command-line arguments permitted in [`CommandArgs`].
    pub const MAX_COMMAND_ARGS: usize = 128;

    /// Linux per-argument `execve` C-string byte ceiling on 4 KiB pages
    /// (`MAX_ARG_STRLEN = PAGE_SIZE * 32 = 131_072`, including the trailing NUL byte).
    pub const LINUX_MAX_ARG_STRLEN: usize = 131_072;

    /// Maximum UTF-8 content byte length permitted in a single [`CommandArg`] (`131_071`),
    /// reserving 1 byte for the trailing C-string NUL terminator within [`LINUX_MAX_ARG_STRLEN`].
    pub const MAX_COMMAND_ARG_BYTES: usize = LINUX_MAX_ARG_STRLEN - 1;

    /// Maximum UTF-8 byte length of a [`symbiote_provider_contract::PromptText`] delivered
    /// via `agy --print=<prompt>` (`131_063`), reserving 8 bytes for `--print=` and 1 byte
    /// for the trailing C-string NUL terminator within [`LINUX_MAX_ARG_STRLEN`].
    pub const MAX_AGY_PRINT_PROMPT_BYTES: usize = MAX_COMMAND_ARG_BYTES - 8;

    /// Maximum UTF-8 byte length of a [`ShortCommandArg`] (`16_384`), sized so
    /// concatenating up to [`MAX_SHORT_COMMAND_ARG_PARTS`] parts fits within
    /// [`MAX_COMMAND_ARG_BYTES`].
    pub const MAX_SHORT_COMMAND_ARG_BYTES: usize = 16_384;

    /// Maximum number of [`ShortCommandArg`] parts accepted by [`CommandArg::concat_short`] (`7`).
    ///
    /// `7 * 16_384 = 114_688 <= 131_071 = MAX_COMMAND_ARG_BYTES`.
    pub const MAX_SHORT_COMMAND_ARG_PARTS: usize = 7;

    /// Formal proof that `--print=` (8 bytes) plus a prompt payload and trailing NUL
    /// terminator fits within Linux [`LINUX_MAX_ARG_STRLEN`] if and only if the prompt
    /// byte length is at most [`MAX_AGY_PRINT_PROMPT_BYTES`] (`131_063`).
    pub proof fn lemma_agy_print_prompt_budget_exact(prompt_len: int)
        ensures
            (8 + prompt_len <= MAX_COMMAND_ARG_BYTES as int)
                <==> (prompt_len <= MAX_AGY_PRINT_PROMPT_BYTES as int),
            (8 + prompt_len + 1 <= LINUX_MAX_ARG_STRLEN as int)
                <==> (prompt_len <= MAX_AGY_PRINT_PROMPT_BYTES as int),
    {
    }

    /// Formal proof that concatenating up to [`MAX_SHORT_COMMAND_ARG_PARTS`] short
    /// argument fragments fits within [`MAX_COMMAND_ARG_BYTES`] and with its trailing
    /// NUL byte within Linux [`LINUX_MAX_ARG_STRLEN`].
    pub proof fn lemma_short_command_arg_concat_fits_linux_max_arg_strlen()
        ensures
            MAX_SHORT_COMMAND_ARG_PARTS * MAX_SHORT_COMMAND_ARG_BYTES <= MAX_COMMAND_ARG_BYTES,
            MAX_SHORT_COMMAND_ARG_PARTS * MAX_SHORT_COMMAND_ARG_BYTES + 1 <= LINUX_MAX_ARG_STRLEN,
    {
    }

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

verin::verus! {
    /// Maximum captured byte length permitted per child output stream (`4 MiB`).
    ///
    /// Prevents an unbounded child writing infinite `stdout` or `stderr` from
    /// causing unbounded buffer allocation while draining background pipes.
    pub const MAX_PROCESS_OUTPUT_BYTES: usize = 4_194_304;
}

enum CustomProgram {}

type CustomProgramName = PathText<CustomProgram, 256>;

#[derive(Debug, Clone)]
enum ProgramNameRepr {
    Builtin(&'static str),
    Custom(CustomProgramName),
}

/// Typed error returned when constructing a [`ProgramName`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ProgramNameError(String);

/// Validated non-empty single-line executable name or path (`1..=256` safe single-line UTF-8 bytes).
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

    /// POSIX shell executable (`"/bin/sh"`).
    pub const POSIX_SHELL: Self = Self(ProgramNameRepr::Builtin("/bin/sh"));

    /// System process-signaling helper executable (`"/bin/kill"`).
    pub const KILL: Self = Self(ProgramNameRepr::Builtin("/bin/kill"));

    /// System process-table inspection helper executable (`"/bin/ps"`).
    pub const PS: Self = Self(ProgramNameRepr::Builtin("/bin/ps"));

    /// Validate `raw` and construct a [`ProgramName`].
    ///
    /// # Errors
    ///
    /// Returns [`ProgramNameError`] if `raw` is empty after ASCII trimming,
    /// exceeds `256` bytes, or contains a character that [`PathText`] disallows.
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
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("ProgramName")
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("symbiote_adapter_cli::ProgramName")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        CustomProgramName::json_schema(generator)
    }
}

verin::verus! {
    /// Role for [`WorkingDir`].
    pub struct WorkingDirectory;
}

/// Validated non-empty single-line working directory path (`1..=4096` safe single-line UTF-8 bytes).
pub type WorkingDir = PathText<WorkingDirectory, 4096>;

#[verin::domain(len(0..=128))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ValidCommandArgs(Vec<String>);

/// Typed error returned when constructing [`CommandArg`] or [`CommandArgs`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct CommandArgsError(String);

mod nul_free_sealed {
    pub trait NulFreeSealed {}
}

/// Marker proving a [`verin::CharPredicate`] excludes NUL (`'\0'`).
pub trait NulFreeChar: nul_free_sealed::NulFreeSealed {
    /// Compile-time guard verified whenever this predicate is used to construct [`CommandArg`].
    const ASSERT_NO_NUL: () = ();
}

/// Marker witnessing that a string predicate itself excludes NUL (`'\0'`), such as
/// [`verin::EachChar`] over a [`NulFreeChar`].
#[derive(Debug, Clone, Copy)]
pub struct NulFreeHere;

impl nul_free_sealed::NulFreeSealed for NulFreeHere {}

/// Marker witnessing that the left branch of [`verin::And`] excludes NUL (`'\0'`).
#[derive(Debug, Clone, Copy)]
pub struct NulFreeLeft<M>(core::marker::PhantomData<fn() -> M>);

impl<M: nul_free_sealed::NulFreeSealed> nul_free_sealed::NulFreeSealed for NulFreeLeft<M> {}

/// Marker witnessing that the right branch of [`verin::And`] excludes NUL (`'\0'`).
#[derive(Debug, Clone, Copy)]
pub struct NulFreeRight<M>(core::marker::PhantomData<fn() -> M>);

impl<M: nul_free_sealed::NulFreeSealed> nul_free_sealed::NulFreeSealed for NulFreeRight<M> {}

/// Marker proving a `verin` string predicate excludes NUL (`'\0'`) from every string it accepts.
///
/// Both the predicate and its proof-path marker `M` are sealed, so downstream code cannot
/// certify a NUL-permitting predicate with a local marker type:
///
/// ```compile_fail
/// use symbiote_adapter_cli::NulFreeStrPredicate;
/// use symbiote_runtime::SteeringGuidance;
///
/// struct ForgeMarker;
/// impl NulFreeStrPredicate<ForgeMarker>
///     for <SteeringGuidance as verin::DomainType>::Predicate
/// {}
/// ```
pub trait NulFreeStrPredicate<M: nul_free_sealed::NulFreeSealed>:
    nul_free_sealed::NulFreeSealed
{
    /// Compile-time guard verified whenever this predicate is used to construct [`CommandArg`].
    const ASSERT_NO_NUL: () = ();
}

impl nul_free_sealed::NulFreeSealed for verin::PrintableLineChar {}
impl NulFreeChar for verin::PrintableLineChar {}

impl nul_free_sealed::NulFreeSealed for verin::AsciiAlphanumeric {}
impl NulFreeChar for verin::AsciiAlphanumeric {}

impl nul_free_sealed::NulFreeSealed for verin::AsciiAlphabetic {}
impl NulFreeChar for verin::AsciiAlphabetic {}

impl nul_free_sealed::NulFreeSealed for verin::AsciiDigit {}
impl NulFreeChar for verin::AsciiDigit {}

impl nul_free_sealed::NulFreeSealed for verin::AsciiHexDigit {}
impl NulFreeChar for verin::AsciiHexDigit {}

impl nul_free_sealed::NulFreeSealed for verin::AsciiHexLower {}
impl NulFreeChar for verin::AsciiHexLower {}

impl nul_free_sealed::NulFreeSealed for verin::AsciiHexUpper {}
impl NulFreeChar for verin::AsciiHexUpper {}

impl nul_free_sealed::NulFreeSealed for verin::AsciiLowercase {}
impl NulFreeChar for verin::AsciiLowercase {}

impl nul_free_sealed::NulFreeSealed for verin::AsciiUppercase {}
impl NulFreeChar for verin::AsciiUppercase {}

impl<const B: u8> nul_free_sealed::NulFreeSealed for verin::AsciiByte<B> {}
impl<const B: u8> NulFreeChar for verin::AsciiByte<B> {
    const ASSERT_NO_NUL: () = {
        assert!(B != 0, "NulFreeChar cannot include NUL");
    };
}

impl<const C: char> nul_free_sealed::NulFreeSealed for verin::CharLiteral<C> {}
impl<const C: char> NulFreeChar for verin::CharLiteral<C> {
    const ASSERT_NO_NUL: () = {
        assert!(C != '\0', "NulFreeChar cannot include NUL");
    };
}

impl<A: NulFreeChar, B: NulFreeChar> nul_free_sealed::NulFreeSealed for verin::CharOr<A, B> {}
impl<A: NulFreeChar, B: NulFreeChar> NulFreeChar for verin::CharOr<A, B> {
    const ASSERT_NO_NUL: () = {
        let () = A::ASSERT_NO_NUL;
        let () = B::ASSERT_NO_NUL;
    };
}

impl<C: NulFreeChar> nul_free_sealed::NulFreeSealed for verin::EachChar<C> {}
impl<C: NulFreeChar> NulFreeStrPredicate<NulFreeHere> for verin::EachChar<C> {
    const ASSERT_NO_NUL: () = C::ASSERT_NO_NUL;
}

impl<L, R> nul_free_sealed::NulFreeSealed for verin::And<L, R> {}
impl<L: NulFreeStrPredicate<M>, R, M: nul_free_sealed::NulFreeSealed>
    NulFreeStrPredicate<NulFreeLeft<M>> for verin::And<L, R>
{
    const ASSERT_NO_NUL: () = L::ASSERT_NO_NUL;
}
impl<L, R: NulFreeStrPredicate<M>, M: nul_free_sealed::NulFreeSealed>
    NulFreeStrPredicate<NulFreeRight<M>> for verin::And<L, R>
{
    const ASSERT_NO_NUL: () = R::ASSERT_NO_NUL;
}

impl<P> nul_free_sealed::NulFreeSealed for verin::StrRule<P> {}
impl<P: NulFreeStrPredicate<M>, M: nul_free_sealed::NulFreeSealed> NulFreeStrPredicate<M>
    for verin::StrRule<P>
{
    const ASSERT_NO_NUL: () = P::ASSERT_NO_NUL;
}

/// Marker proving a `verin` string predicate bounds every accepted UTF-8 string
/// to a compile-time byte ceiling `MAX_BYTES`.
///
/// Both the predicate and its proof-path marker `M` are sealed, so downstream code
/// cannot forge an upper byte bound with a local marker type.
pub trait CommandArgBoundedStrPredicate<M: nul_free_sealed::NulFreeSealed>:
    nul_free_sealed::NulFreeSealed
{
    /// Compile-time upper UTF-8 byte bound proven by this predicate.
    const MAX_BYTES: usize;

    /// Compile-time guard verifying `Self::MAX_BYTES <= MAX_COMMAND_ARG_BYTES`.
    const ASSERT_FITS_COMMAND_ARG: () = {
        assert!(
            Self::MAX_BYTES <= MAX_COMMAND_ARG_BYTES,
            "domain byte bound must fit within MAX_COMMAND_ARG_BYTES"
        );
    };

    /// Compile-time guard verifying `Self::MAX_BYTES <= MAX_SHORT_COMMAND_ARG_BYTES`.
    const ASSERT_FITS_SHORT_COMMAND_ARG: () = {
        assert!(
            Self::MAX_BYTES <= MAX_SHORT_COMMAND_ARG_BYTES,
            "domain byte bound must fit within MAX_SHORT_COMMAND_ARG_BYTES"
        );
    };
}

impl<const MIN: usize, const MAX: usize> nul_free_sealed::NulFreeSealed
    for verin::LenBytes<MIN, MAX>
{
}
impl<const MIN: usize, const MAX: usize> CommandArgBoundedStrPredicate<NulFreeHere>
    for verin::LenBytes<MIN, MAX>
{
    const MAX_BYTES: usize = MAX;
}

impl<const A: usize, const B: usize> nul_free_sealed::NulFreeSealed
    for verin::LenBytesEither<A, B>
{
}
impl<const A: usize, const B: usize> CommandArgBoundedStrPredicate<NulFreeHere>
    for verin::LenBytesEither<A, B>
{
    const MAX_BYTES: usize = if A >= B { A } else { B };
}

impl<const MIN: usize, const MAX: usize> nul_free_sealed::NulFreeSealed
    for verin::LenChars<MIN, MAX>
{
}
impl<const MIN: usize, const MAX: usize> CommandArgBoundedStrPredicate<NulFreeHere>
    for verin::LenChars<MIN, MAX>
{
    const MAX_BYTES: usize = MAX.saturating_mul(4);
}

impl<L: CommandArgBoundedStrPredicate<M>, R, M: nul_free_sealed::NulFreeSealed>
    CommandArgBoundedStrPredicate<NulFreeLeft<M>> for verin::And<L, R>
{
    const MAX_BYTES: usize = L::MAX_BYTES;
}

impl<L, R: CommandArgBoundedStrPredicate<M>, M: nul_free_sealed::NulFreeSealed>
    CommandArgBoundedStrPredicate<NulFreeRight<M>> for verin::And<L, R>
{
    const MAX_BYTES: usize = R::MAX_BYTES;
}

impl<P: CommandArgBoundedStrPredicate<M>, M: nul_free_sealed::NulFreeSealed>
    CommandArgBoundedStrPredicate<M> for verin::StrRule<P>
{
    const MAX_BYTES: usize = P::MAX_BYTES;
}

/// Compile-time static string witness for [`CommandArg::from_static`] and
/// [`ShortCommandArg::from_static`].
pub trait StaticCommandArg {
    /// Static string literal checked at compile time to contain no NUL (`\0`) byte.
    const VALUE: &'static str;
}

verin::verus! {
    /// Single Unicode scalar value guaranteed not to be NUL (`'\0'`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct CommandChar(char);

    #[cfg(verus_keep_ghost)]
    impl View for CommandChar {
        type V = char;

        closed spec fn view(&self) -> char {
            self.0
        }
    }

    impl CommandChar {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.0 != '\0'
        }

        /// Return the underlying non-NUL `char`.
        #[inline]
        #[must_use]
        pub const fn as_char(self) -> (out: char)
            ensures
                out == self@,
                out != '\0',
        {
            proof {
                use_type_invariant(&self);
            }
            self.0
        }

        /// Return the ASCII-uppercase equivalent of this non-NUL character inside Verus.
        #[inline]
        #[must_use]
        pub const fn to_ascii_uppercase(self) -> (out: Self)
            ensures
                out@ == if 'a' <= self@ && self@ <= 'z' {
                    ((self@ as u32) - 32) as char
                } else {
                    self@
                },
                out@ != '\0',
        {
            proof {
                use_type_invariant(&self);
            }
            let c = self.0;
            if 'a' <= c && c <= 'z' {
                Self(((c as u8) - 32) as char)
            } else {
                Self(c)
            }
        }
    }

    /// Spec predicate asserting `bytes` contains no embedded NUL (`0x00`) byte.
    pub open spec fn spec_cli_bytes_nul_free(bytes: Seq<u8>) -> bool {
        forall|i: int| 0 <= i < bytes.len() ==> (#[trigger] bytes[i]) != 0u8
    }

    pub(crate) proof fn lemma_cli_non_nul_char_utf8_nul_free(ch: char)
        requires
            ch != '\0',
        ensures
            spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(vstd::prelude::seq![ch])),
            vstd::utf8::encode_utf8(vstd::prelude::seq![ch]) == vstd::utf8::encode_scalar(ch as u32),
            1 <= vstd::utf8::encode_utf8(vstd::prelude::seq![ch]).len()
                && vstd::utf8::encode_utf8(vstd::prelude::seq![ch]).len() <= 4,
    {
        let s = vstd::prelude::seq![ch];
        vstd::utf8::encode_utf8_first_scalar(s);
        assert(s.skip(1) =~= Seq::<char>::empty());
        assert(vstd::utf8::encode_utf8(Seq::<char>::empty()) =~= Seq::<u8>::empty());
        let cp = ch as u32;
        let scalar = vstd::utf8::encode_scalar(cp);
        assert(vstd::utf8::encode_utf8(s) =~= scalar);
        if cp < 0x80 {
            assert(scalar.len() == 1);
            assert(scalar[0] == vstd::utf8::leading_byte_width_1(cp));
            assert(vstd::utf8::leading_byte_width_1(cp) != 0u8) by (bit_vector)
                requires
                    cp != 0u32 && cp < 0x80u32;
        } else if cp < 0x800 {
            assert(scalar.len() == 2);
            assert(vstd::utf8::leading_byte_width_2(cp) != 0u8) by (bit_vector);
            assert(vstd::utf8::last_continuation_byte(cp) != 0u8) by (bit_vector);
        } else if cp < 0x10000 {
            assert(scalar.len() == 3);
            assert(vstd::utf8::leading_byte_width_3(cp) != 0u8) by (bit_vector);
            assert(vstd::utf8::second_last_continuation_byte(cp) != 0u8) by (bit_vector);
            assert(vstd::utf8::last_continuation_byte(cp) != 0u8) by (bit_vector);
        } else {
            assert(scalar.len() == 4);
            assert(vstd::utf8::leading_byte_width_4(cp) != 0u8) by (bit_vector);
            assert(vstd::utf8::third_last_continuation_byte(cp) != 0u8) by (bit_vector);
            assert(vstd::utf8::second_last_continuation_byte(cp) != 0u8) by (bit_vector);
            assert(vstd::utf8::last_continuation_byte(cp) != 0u8) by (bit_vector);
        }
    }

    pub(crate) const fn verified_char_len_utf8(ch: char) -> (out: usize)
        ensures
            out == vstd::utf8::encode_scalar(ch as u32).len(),
            1 <= out && out <= 4,
    {
        let code = ch as u32;
        if code < 0x80 {
            1
        } else if code < 0x800 {
            2
        } else if code < 0x10000 {
            3
        } else {
            4
        }
    }

    pub(crate) proof fn lemma_cli_ascii_encode_utf8_len(chars: Seq<char>)
        requires
            forall|i: int| 0 <= i < chars.len() ==> ((#[trigger] chars[i]) as u32) < 0x80,
        ensures
            vstd::utf8::encode_utf8(chars).len() == chars.len(),
            forall|i: int|
                0 <= i < chars.len()
                    ==> (#[trigger] vstd::utf8::encode_utf8(chars)[i]) == (chars[i] as u8),
        decreases chars.len(),
    {
        if chars.len() > 0 {
            vstd::utf8::encode_utf8_first_scalar(chars);
            let cp = chars[0] as u32;
            assert(vstd::utf8::leading_byte_width_1(cp) == (cp as u8)) by (bit_vector)
                requires cp < 0x80u32;
            lemma_cli_ascii_encode_utf8_len(chars.skip(1));
        }
    }

    /// Return `true` iff `bytes` contains no embedded NUL (`0x00`) byte.
    const fn bytes_are_nul_free(bytes: &[u8]) -> (out: bool)
        ensures
            out <==> spec_cli_bytes_nul_free(bytes@),
    {
        let mut i: usize = 0;
        while i < bytes.len()
            invariant
                0 <= i <= bytes.len(),
                forall|j: int| 0 <= j < i ==> (#[trigger] bytes@[j]) != 0u8,
            decreases bytes.len() - i,
        {
            if bytes[i] == 0 {
                return false;
            }
            i += 1;
        }
        true
    }

    /// Validated NUL-free `&'static str` witness bounded to at most
    /// [`MAX_COMMAND_ARG_BYTES`] (`131_071`) UTF-8 bytes carrying its exact byte view
    /// into Verus for infallible [`CommandArg::from_static_str`] construction.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct StaticArgStr {
        value: &'static str,
    }

    #[cfg(verus_keep_ghost)]
    impl View for StaticArgStr {
        type V = Seq<u8>;

        closed spec fn view(&self) -> Seq<u8> {
            vstd::utf8::encode_utf8(self.value@)
        }
    }

    impl StaticArgStr {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(self.value@))
                && vstd::utf8::encode_utf8(self.value@).len() <= MAX_COMMAND_ARG_BYTES
        }

        /// Empty validated NUL-free static command argument (`""`).
        #[inline]
        #[must_use]
        pub const fn empty() -> (out: Self)
            ensures
                out@ == vstd::utf8::encode_utf8(""@),
                out@.len() == 0,
                spec_cli_bytes_nul_free(out@),
        {
            proof {
                reveal_strlit("");
            }
            Self { value: "" }
        }

        /// Validate `value` against [`MAX_COMMAND_ARG_BYTES`] and embedded NUL bytes
        /// inside Verus and construct [`StaticArgStr`].
        #[inline]
        #[must_use]
        pub const fn try_new(value: &'static str) -> (out: Option<Self>)
            ensures
                out is Some <==> (spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(value@))
                    && vstd::utf8::encode_utf8(value@).len() <= MAX_COMMAND_ARG_BYTES),
                out matches Some(s) ==> s@ == vstd::utf8::encode_utf8(value@),
        {
            let bytes = value.as_bytes();
            if bytes.len() <= MAX_COMMAND_ARG_BYTES && bytes_are_nul_free(bytes) {
                Some(Self { value })
            } else {
                None
            }
        }

        /// Borrow the underlying validated static string slice.
        #[inline]
        #[must_use]
        pub const fn as_str(self) -> (out: &'static str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                vstd::utf8::encode_utf8(out@).len() <= MAX_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
        {
            proof {
                use_type_invariant(&self);
            }
            self.value
        }
    }

    /// Validated single command-line argument guaranteed free of embedded NUL (`\0`) bytes
    /// and bounded to at most [`MAX_COMMAND_ARG_BYTES`] (`131_071`) UTF-8 bytes so that
    /// `bytes + NUL <= LINUX_MAX_ARG_STRLEN` (`131_072`).
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct CommandArg {
        inner: String,
    }

    #[cfg(verus_keep_ghost)]
    impl View for CommandArg {
        type V = Seq<u8>;

        closed spec fn view(&self) -> Seq<u8> {
            vstd::utf8::encode_utf8(self.inner@)
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum CommandArgRawError {
        TooLong { actual: usize },
        EmbeddedNul,
    }

    impl CommandArg {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(self.inner@))
                && vstd::utf8::encode_utf8(self.inner@).len() <= MAX_COMMAND_ARG_BYTES
        }

        /// Proof that every [`CommandArg`] plus its trailing NUL byte fits within
        /// Linux [`LINUX_MAX_ARG_STRLEN`] (`131_072`).
        pub proof fn lemma_command_arg_fits_linux_max_arg_strlen(tracked arg: CommandArg)
            ensures
                arg@.len() <= MAX_COMMAND_ARG_BYTES,
                arg@.len() + 1 <= LINUX_MAX_ARG_STRLEN,
                spec_cli_bytes_nul_free(arg@),
        {
            use_type_invariant(&arg);
        }

        /// Validate `raw` against [`MAX_COMMAND_ARG_BYTES`] and embedded NUL bytes
        /// inside Verus and construct [`CommandArg`].
        fn try_new_verified(raw: String) -> (out: Result<Self, CommandArgRawError>)
            ensures
                match out {
                    Ok(arg) => {
                        arg@ == vstd::utf8::encode_utf8(raw@)
                            && arg@.len() <= MAX_COMMAND_ARG_BYTES
                            && spec_cli_bytes_nul_free(arg@)
                    }
                    Err(CommandArgRawError::TooLong { actual }) => {
                        actual == vstd::utf8::encode_utf8(raw@).len()
                            && actual > MAX_COMMAND_ARG_BYTES
                    }
                    Err(CommandArgRawError::EmbeddedNul) => {
                        vstd::utf8::encode_utf8(raw@).len() <= MAX_COMMAND_ARG_BYTES
                            && !spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(raw@))
                    }
                },
        {
            #[expect(
                clippy::redundant_as_str,
                reason = "Verus specs str::as_bytes on String via as_str"
            )]
            let bytes = raw.as_str().as_bytes();
            if bytes.len() > MAX_COMMAND_ARG_BYTES {
                return Err(CommandArgRawError::TooLong { actual: bytes.len() });
            }
            if !bytes_are_nul_free(bytes) {
                return Err(CommandArgRawError::EmbeddedNul);
            }
            Ok(Self { inner: raw })
        }

        /// Validate a [`symbiote_provider_contract::PromptText`] against
        /// [`MAX_COMMAND_ARG_BYTES`] (`131_071`) inside Verus and construct [`CommandArg`].
        fn try_from_prompt_verified(
            prompt: &symbiote_provider_contract::PromptText,
        ) -> (out: Result<Self, usize>)
            ensures
                match out {
                    Ok(arg) => {
                        arg@ == prompt@
                            && arg@.len() <= MAX_COMMAND_ARG_BYTES
                            && spec_cli_bytes_nul_free(arg@)
                    }
                    Err(actual) => actual == prompt@.len() && actual > MAX_COMMAND_ARG_BYTES,
                },
        {
            let raw = prompt.as_str();
            if raw.len() > MAX_COMMAND_ARG_BYTES {
                return Err(raw.len());
            }
            Ok(Self { inner: raw.to_owned() })
        }

        /// Build the `agy` `--print=<prompt>` [`CommandArg`] inside Verus, failing closed
        /// when `prompt` exceeds [`MAX_AGY_PRINT_PROMPT_BYTES`] (`131_063`) so the
        /// encoded argv string plus its trailing NUL byte fits within Linux
        /// [`LINUX_MAX_ARG_STRLEN`] (`131_072`).
        pub(crate) fn try_agy_print_prompt(
            prompt: &symbiote_provider_contract::PromptText,
        ) -> (out: Result<Self, usize>)
            ensures
                match out {
                    Ok(arg) => {
                        prompt@.len() <= MAX_AGY_PRINT_PROMPT_BYTES
                            && arg@ == crate::provider::BuiltInOption::Print.spec_wire_bytes()
                                + vstd::utf8::encode_utf8("="@)
                                + prompt@
                            && arg@.len() == 8 + prompt@.len()
                            && arg@.len() <= MAX_COMMAND_ARG_BYTES
                            && arg@.len() + 1 <= LINUX_MAX_ARG_STRLEN
                            && spec_cli_bytes_nul_free(arg@)
                    }
                    Err(actual) => {
                        actual == prompt@.len()
                            && actual > MAX_AGY_PRINT_PROMPT_BYTES
                            && 8 + actual + 1 > LINUX_MAX_ARG_STRLEN
                    }
                },
        {
            let prompt_str = prompt.as_str();
            if prompt_str.len() > MAX_AGY_PRINT_PROMPT_BYTES {
                proof {
                    lemma_agy_print_prompt_budget_exact(prompt@.len() as int);
                }
                return Err(prompt_str.len());
            }
            let flag = crate::provider::BuiltInOption::Print.wire_str();
            let mut combined = String::new();
            combined.push_str(flag);
            #[cfg(verus_keep_ghost)]
            let ghost after_flag = combined@;
            combined.push('=');
            #[cfg(verus_keep_ghost)]
            let ghost after_eq = combined@;
            combined.push_str(prompt_str);
            proof {
                reveal_strlit("--print");
                reveal_strlit("=");
                lemma_cli_ascii_encode_utf8_len("--print"@);
                lemma_cli_ascii_encode_utf8_len("="@);
                assert(vstd::prelude::seq!['='] =~= "="@);
                assert(after_eq =~= after_flag + "="@);
                assert(vstd::utf8::encode_utf8(after_flag)
                    =~= crate::provider::BuiltInOption::Print.spec_wire_bytes());
                vstd::utf8::encode_utf8_concat(after_flag, "="@);
                vstd::utf8::encode_utf8_concat(after_eq, prompt_str@);
                Self::lemma_cli_bytes_nul_free_concat(
                    vstd::utf8::encode_utf8(after_flag),
                    vstd::utf8::encode_utf8("="@),
                );
                Self::lemma_cli_bytes_nul_free_concat(
                    vstd::utf8::encode_utf8(after_eq),
                    vstd::utf8::encode_utf8(prompt_str@),
                );
                lemma_agy_print_prompt_budget_exact(prompt@.len() as int);
            }
            Ok(Self { inner: combined })
        }

        /// Append one validated non-NUL [`CommandChar`] inside Verus if the resulting
        /// UTF-8 byte length stays within [`MAX_COMMAND_ARG_BYTES`], returning
        /// `Err((self, actual))` with the original value unchanged on overflow.
        fn try_push_char_verified(self, ch: CommandChar) -> (out: Result<Self, (Self, usize)>)
            ensures
                match out {
                    Ok(next) => {
                        next@ == self@ + vstd::utf8::encode_utf8(vstd::prelude::seq![ch@])
                            && next@.len() <= MAX_COMMAND_ARG_BYTES
                            && spec_cli_bytes_nul_free(next@)
                    }
                    Err((unchanged, actual)) => {
                        unchanged@ == self@
                            && actual > MAX_COMMAND_ARG_BYTES
                            && (actual == self@.len() + vstd::utf8::encode_scalar(ch@ as u32).len()
                                || (actual == usize::MAX
                                    && self@.len() + vstd::utf8::encode_scalar(ch@ as u32).len()
                                        >= usize::MAX))
                    }
                },
        {
            proof {
                use_type_invariant(&self);
            }
            let scalar = ch.as_char();
            let char_len = verified_char_len_utf8(scalar);
            let mut inner = self.inner;
            let cur_slice = inner.as_str();
            #[expect(
                clippy::needless_as_bytes,
                reason = "Verus proves UTF-8 byte length <= usize::MAX via str::as_bytes"
            )]
            let cur_len = cur_slice.as_bytes().len();
            let next_len = cur_len.saturating_add(char_len);
            if next_len > MAX_COMMAND_ARG_BYTES {
                return Err((Self { inner }, next_len));
            }
            #[cfg(verus_keep_ghost)]
            let ghost before = inner@;
            inner.push(scalar);
            proof {
                let s = vstd::prelude::seq![scalar];
                assert(inner@ =~= before + s);
                lemma_cli_non_nul_char_utf8_nul_free(scalar);
                vstd::utf8::encode_utf8_concat(before, s);
                Self::lemma_cli_bytes_nul_free_concat(
                    vstd::utf8::encode_utf8(before),
                    vstd::utf8::encode_utf8(s),
                );
            }
            Ok(Self { inner })
        }

        proof fn lemma_safe_unicode_scalar_utf8_nul_free(ch: char)
            requires
                symbiote_kernel::spec_is_safe_unicode_scalar(ch as u32),
            ensures
                spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(vstd::prelude::seq![ch])),
        {
            let chars = vstd::prelude::seq![ch];
            vstd::utf8::encode_utf8_first_scalar(chars);
            assert(chars.skip(1) =~= Seq::empty());
            assert(vstd::utf8::encode_utf8(Seq::empty()) =~= Seq::empty());
            let cp = ch as u32;
            let bytes = vstd::utf8::encode_scalar(cp);
            assert(vstd::utf8::encode_utf8(chars) =~= bytes);
            assert(cp >= 0x20u32);
            if cp <= 0x7fu32 {
                assert(bytes.len() == 1);
                assert(vstd::utf8::leading_byte_width_1(cp) != 0u8) by (bit_vector)
                    requires
                        0x20u32 <= cp && cp <= 0x7fu32;
                assert(bytes[0] == vstd::utf8::leading_byte_width_1(cp));
            } else if cp <= 0x7ffu32 {
                assert(bytes.len() == 2);
                assert(vstd::utf8::leading_byte_width_2(cp) != 0u8) by (bit_vector);
                assert(vstd::utf8::last_continuation_byte(cp) != 0u8) by (bit_vector);
            } else if cp <= 0xffffu32 {
                assert(bytes.len() == 3);
                assert(vstd::utf8::leading_byte_width_3(cp) != 0u8) by (bit_vector);
                assert(vstd::utf8::second_last_continuation_byte(cp) != 0u8) by (bit_vector);
                assert(vstd::utf8::last_continuation_byte(cp) != 0u8) by (bit_vector);
            } else {
                assert(bytes.len() == 4);
                assert(vstd::utf8::leading_byte_width_4(cp) != 0u8) by (bit_vector);
                assert(vstd::utf8::third_last_continuation_byte(cp) != 0u8) by (bit_vector);
                assert(vstd::utf8::second_last_continuation_byte(cp) != 0u8) by (bit_vector);
                assert(vstd::utf8::last_continuation_byte(cp) != 0u8) by (bit_vector);
            }
        }

        proof fn lemma_safe_unicode_line_bytes_nul_free(chars: Seq<char>)
            requires
                symbiote_kernel::spec_chars_safe_unicode_line(chars),
            ensures
                spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(chars)),
            decreases chars.len(),
        {
            if chars.len() == 0 {
                assert(vstd::utf8::encode_utf8(chars).len() == 0);
            } else {
                let first = vstd::prelude::seq![chars[0]];
                let rest = chars.skip(1);
                assert(chars =~= first + rest);
                assert(symbiote_kernel::spec_is_safe_unicode_scalar(chars[0] as u32));
                Self::lemma_safe_unicode_scalar_utf8_nul_free(chars[0]);
                assert forall|i: int| 0 <= i < rest.len() implies
                    symbiote_kernel::spec_is_safe_unicode_scalar((#[trigger] rest[i]) as u32) by {
                    assert(rest[i] == chars[i + 1]);
                };
                Self::lemma_safe_unicode_line_bytes_nul_free(rest);
                vstd::utf8::encode_utf8_concat(first, rest);
                Self::lemma_cli_bytes_nul_free_concat(
                    vstd::utf8::encode_utf8(first),
                    vstd::utf8::encode_utf8(rest),
                );
            }
        }

        /// Construct [`CommandArg`] inside Verus from a validated [`PathText`] whose
        /// compile-time `MAX_BYTES` fits within [`MAX_COMMAND_ARG_BYTES`].
        fn from_path_text_verified<Role, const MAX_BYTES: usize>(
            path: &PathText<Role, MAX_BYTES>,
        ) -> (out: Self)
            requires
                MAX_BYTES <= MAX_COMMAND_ARG_BYTES,
            ensures
                out@ == vstd::utf8::encode_utf8(path@),
                out@.len() <= MAX_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(out@),
        {
            let raw = path.as_str();
            proof {
                Self::lemma_safe_unicode_line_bytes_nul_free(raw@);
            }
            Self { inner: raw.to_owned() }
        }

        /// Construct [`CommandArg`] infallibly from a validated bounded [`StaticArgStr`],
        /// preserving its exact UTF-8 byte sequence and Verus proofs.
        #[inline]
        #[must_use]
        pub fn from_static_str(value: StaticArgStr) -> (out: Self)
            ensures
                out@ == value@,
                out@.len() <= MAX_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(out@),
        {
            let raw = value.as_str();
            Self { inner: raw.to_owned() }
        }

        /// Construct [`CommandArg`] infallibly from a validated printable-ASCII
        /// [`crate::provider::CliArg`], preserving its Verus length and NUL-freedom proofs.
        #[must_use]
        pub(crate) fn from_cli_arg(arg: &crate::provider::CliArg) -> (out: Self)
            ensures
                out@ == arg@,
                out@.len() <= MAX_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(out@),
        {
            let raw = arg.as_str();
            Self { inner: raw.to_owned() }
        }

        /// Construct [`CommandArg`] infallibly from a validated
        /// [`symbiote_provider_contract::ModelName`], preserving its Verus length and
        /// NUL-freedom proofs.
        #[must_use]
        pub(crate) fn from_model_name(
            model: &symbiote_provider_contract::ModelName,
        ) -> (out: Self)
            ensures
                out@ == model@,
                out@.len() <= MAX_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(out@),
        {
            let raw = model.as_str();
            Self { inner: raw.to_owned() }
        }

        /// Construct [`CommandArg`] infallibly from a reserved [`crate::provider::BuiltInOption`],
        /// proving every built-in CLI flag wire token is bounded and NUL-free inside Verus.
        #[must_use]
        pub(crate) fn from_built_in_option(option: crate::provider::BuiltInOption) -> (out: Self)
            ensures
                out@ == option.spec_wire_bytes(),
                out@.len() <= MAX_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(out@),
        {
            let raw = option.wire_str();
            Self { inner: raw.to_owned() }
        }

        /// Spec UTF-8 byte concatenation of a sequence of validated [`CommandArg`] parts.
        pub open spec fn spec_concat_bytes(parts: Seq<CommandArg>) -> Seq<u8>
            decreases parts.len(),
        {
            if parts.len() == 0 {
                Seq::empty()
            } else {
                Self::spec_concat_bytes(parts.drop_last()) + parts.last()@
            }
        }

        proof fn lemma_cli_bytes_nul_free_concat(a: Seq<u8>, b: Seq<u8>)
            requires
                spec_cli_bytes_nul_free(a),
                spec_cli_bytes_nul_free(b),
            ensures
                spec_cli_bytes_nul_free(a + b),
        {
            assert forall|i: int| 0 <= i < (a + b).len() implies (#[trigger] (a + b)[i]) != 0u8 by {
                if i < a.len() {
                    assert((a + b)[i] == a[i]);
                } else {
                    assert((a + b)[i] == b[i - a.len()]);
                }
            };
        }

        /// Concatenate a slice of validated NUL-free [`CommandArg`] parts inside Verus,
        /// failing closed before allocation with the complete saturating total byte length
        /// if the combined UTF-8 bytes exceed [`MAX_COMMAND_ARG_BYTES`].
        fn try_concat_slice_verified(parts: &[CommandArg]) -> (out: Result<Self, usize>)
            ensures
                match out {
                    Ok(arg) => {
                        arg@ == Self::spec_concat_bytes(parts@)
                            && arg@.len() <= MAX_COMMAND_ARG_BYTES
                            && spec_cli_bytes_nul_free(arg@)
                    }
                    Err(actual) => {
                        actual > MAX_COMMAND_ARG_BYTES
                            && Self::spec_concat_bytes(parts@).len() > MAX_COMMAND_ARG_BYTES
                            && (actual == Self::spec_concat_bytes(parts@).len()
                                || (actual == usize::MAX
                                    && Self::spec_concat_bytes(parts@).len() >= usize::MAX))
                    }
                },
        {
            let mut total: usize = 0;
            let mut check_idx: usize = 0;
            while check_idx < parts.len()
                invariant
                    0 <= check_idx <= parts@.len(),
                    total as int == if Self::spec_concat_bytes(parts@.take(check_idx as int)).len()
                        <= usize::MAX as int
                    {
                        Self::spec_concat_bytes(parts@.take(check_idx as int)).len() as int
                    } else {
                        usize::MAX as int
                    },
                decreases parts@.len() - check_idx,
            {
                #[expect(
                    clippy::needless_as_bytes,
                    reason = "Verus proves UTF-8 byte length <= usize::MAX via str::as_bytes"
                )]
                let part_len = parts[check_idx].as_str().as_bytes().len();
                proof {
                    assert(
                        parts@.take((check_idx + 1) as int).drop_last()
                            =~= parts@.take(check_idx as int)
                    );
                    assert(parts@.take((check_idx + 1) as int).last() == parts@[check_idx as int]);
                }
                total = total.saturating_add(part_len);
                check_idx += 1;
            }
            proof {
                assert(parts@.take(parts@.len() as int) =~= parts@);
            }
            if total > MAX_COMMAND_ARG_BYTES {
                return Err(total);
            }

            let mut combined = String::new();
            let mut i: usize = 0;
            while i < parts.len()
                invariant
                    0 <= i <= parts@.len(),
                    Self::spec_concat_bytes(parts@).len() == total,
                    total <= MAX_COMMAND_ARG_BYTES,
                    vstd::utf8::encode_utf8(combined@)
                        == Self::spec_concat_bytes(parts@.take(i as int)),
                    spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(combined@)),
                decreases parts@.len() - i,
            {
                let part_str = parts[i].as_str();
                #[cfg(verus_keep_ghost)]
                let ghost prev_chars = combined@;
                combined.push_str(part_str);
                proof {
                    vstd::utf8::encode_utf8_concat(prev_chars, part_str@);
                    Self::lemma_cli_bytes_nul_free_concat(
                        vstd::utf8::encode_utf8(prev_chars),
                        vstd::utf8::encode_utf8(part_str@),
                    );
                    assert(parts@.take((i + 1) as int).drop_last() =~= parts@.take(i as int));
                    assert(parts@.take((i + 1) as int).last() == parts@[i as int]);
                }
                i += 1;
            }
            proof {
                assert(parts@.take(parts@.len() as int) =~= parts@);
            }
            Ok(Self { inner: combined })
        }

        /// Borrow the underlying validated argument string.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                vstd::utf8::encode_utf8(out@).len() <= MAX_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
        {
            proof {
                use_type_invariant(self);
            }
            self.inner.as_str()
        }

        /// Consume this [`CommandArg`] and return the underlying validated `String`.
        #[inline]
        #[must_use]
        pub fn into_inner(self) -> (out: String)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                vstd::utf8::encode_utf8(out@).len() <= MAX_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
        {
            proof {
                use_type_invariant(&self);
            }
            self.inner
        }

        /// Clone this [`CommandArg`] inside Verus, preserving its exact UTF-8 bytes
        /// and bounded NUL-free invariant.
        fn clone_verified(&self) -> (out: Self)
            ensures
                out@ == self@,
                out@.len() <= MAX_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(out@),
        {
            proof {
                use_type_invariant(self);
            }
            Self { inner: self.inner.as_str().to_owned() }
        }

        /// Spec UTF-8 byte concatenation of a sequence of validated [`ShortCommandArg`] parts.
        pub open spec fn spec_concat_short_bytes(parts: Seq<ShortCommandArg>) -> Seq<u8>
            decreases parts.len(),
        {
            if parts.len() == 0 {
                Seq::empty()
            } else {
                Self::spec_concat_short_bytes(parts.drop_last()) + parts.last()@
            }
        }

        /// Concatenate at most [`MAX_SHORT_COMMAND_ARG_PARTS`] validated [`ShortCommandArg`]
        /// fragments inside Verus, proving NUL-freedom and that the combined UTF-8 bytes
        /// fit within [`MAX_COMMAND_ARG_BYTES`].
        fn concat_short_slice(parts: &[ShortCommandArg]) -> (out: Self)
            requires
                parts@.len() <= MAX_SHORT_COMMAND_ARG_PARTS,
            ensures
                out@ == Self::spec_concat_short_bytes(parts@),
                out@.len() <= MAX_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(out@),
        {
            let mut combined = String::new();
            let mut i: usize = 0;
            while i < parts.len()
                invariant
                    0 <= i <= parts@.len(),
                    parts@.len() <= MAX_SHORT_COMMAND_ARG_PARTS,
                    vstd::utf8::encode_utf8(combined@)
                        == Self::spec_concat_short_bytes(parts@.take(i as int)),
                    vstd::utf8::encode_utf8(combined@).len()
                        <= i * MAX_SHORT_COMMAND_ARG_BYTES,
                    spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(combined@)),
                decreases parts@.len() - i,
            {
                let part_str = parts[i].as_str();
                #[cfg(verus_keep_ghost)]
                let ghost prev_chars = combined@;
                combined.push_str(part_str);
                proof {
                    vstd::utf8::encode_utf8_concat(prev_chars, part_str@);
                    Self::lemma_cli_bytes_nul_free_concat(
                        vstd::utf8::encode_utf8(prev_chars),
                        vstd::utf8::encode_utf8(part_str@),
                    );
                    assert(parts@.take((i + 1) as int).drop_last() =~= parts@.take(i as int));
                    assert(parts@.take((i + 1) as int).last() == parts@[i as int]);
                }
                i += 1;
            }
            proof {
                assert(parts@.take(parts@.len() as int) =~= parts@);
                lemma_short_command_arg_concat_fits_linux_max_arg_strlen();
            }
            Self { inner: combined }
        }
    }

    /// Validated NUL-free command-line argument fragment bounded to at most
    /// [`MAX_SHORT_COMMAND_ARG_BYTES`] (`16_384`) UTF-8 bytes for infallible
    /// compile-time-bounded assembly into [`CommandArg`].
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct ShortCommandArg {
        inner: String,
    }

    #[cfg(verus_keep_ghost)]
    impl View for ShortCommandArg {
        type V = Seq<u8>;

        closed spec fn view(&self) -> Seq<u8> {
            vstd::utf8::encode_utf8(self.inner@)
        }
    }

    impl ShortCommandArg {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(self.inner@))
                && vstd::utf8::encode_utf8(self.inner@).len() <= MAX_SHORT_COMMAND_ARG_BYTES
        }

        /// Spec JSON escape sequence for one safe single-line Unicode scalar.
        pub open spec fn spec_escape_path_json_char(ch: char) -> Seq<char> {
            if ch == '\\' {
                vstd::prelude::seq!['\\', '\\']
            } else if ch == '"' {
                vstd::prelude::seq!['\\', '"']
            } else {
                vstd::prelude::seq![ch]
            }
        }

        /// Spec JSON string body escaping `"` and `\` inside safe single-line Unicode text.
        pub open spec fn spec_escape_path_json_chars(chars: Seq<char>) -> Seq<char>
            decreases chars.len(),
        {
            if chars.len() == 0 {
                Seq::empty()
            } else {
                Self::spec_escape_path_json_chars(chars.drop_last())
                    + Self::spec_escape_path_json_char(chars.last())
            }
        }

        fn from_path_text_verified<Role, const MAX_BYTES: usize>(
            path: &PathText<Role, MAX_BYTES>,
        ) -> (out: Self)
            requires
                MAX_BYTES <= MAX_SHORT_COMMAND_ARG_BYTES,
            ensures
                out@ == vstd::utf8::encode_utf8(path@),
                out@.len() <= MAX_SHORT_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(out@),
        {
            let raw = path.as_str();
            proof {
                CommandArg::lemma_safe_unicode_line_bytes_nul_free(raw@);
            }
            Self { inner: raw.to_owned() }
        }

        fn push_json_escaped_path_char(mut out: String, ch: char) -> (res: String)
            requires
                symbiote_kernel::spec_is_safe_unicode_scalar(ch as u32),
                spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
            ensures
                res@ == out@ + Self::spec_escape_path_json_char(ch),
                vstd::utf8::encode_utf8(res@).len()
                    <= vstd::utf8::encode_utf8(out@).len()
                        + 2 * vstd::utf8::encode_utf8(vstd::prelude::seq![ch]).len(),
                spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(res@)),
        {
            #[cfg(verus_keep_ghost)]
            let ghost prev = out@;
            match ch {
                '\\' => {
                    out.push('\\');
                    out.push('\\');
                    proof {
                        let bs2 = vstd::prelude::seq!['\\', '\\'];
                        assert(out@ =~= prev + bs2);
                        lemma_cli_ascii_encode_utf8_len(vstd::prelude::seq!['\\']);
                        lemma_cli_ascii_encode_utf8_len(bs2);
                        vstd::utf8::encode_utf8_concat(prev, bs2);
                        CommandArg::lemma_cli_bytes_nul_free_concat(
                            vstd::utf8::encode_utf8(prev),
                            vstd::utf8::encode_utf8(bs2),
                        );
                    }
                }
                '"' => {
                    out.push('\\');
                    out.push('"');
                    proof {
                        let bq = vstd::prelude::seq!['\\', '"'];
                        assert(out@ =~= prev + bq);
                        lemma_cli_ascii_encode_utf8_len(vstd::prelude::seq!['"']);
                        lemma_cli_ascii_encode_utf8_len(bq);
                        vstd::utf8::encode_utf8_concat(prev, bq);
                        CommandArg::lemma_cli_bytes_nul_free_concat(
                            vstd::utf8::encode_utf8(prev),
                            vstd::utf8::encode_utf8(bq),
                        );
                    }
                }
                other => {
                    out.push(other);
                    proof {
                        let one = vstd::prelude::seq![other];
                        assert(out@ =~= prev + one);
                        CommandArg::lemma_safe_unicode_scalar_utf8_nul_free(other);
                        vstd::utf8::encode_utf8_concat(prev, one);
                        CommandArg::lemma_cli_bytes_nul_free_concat(
                            vstd::utf8::encode_utf8(prev),
                            vstd::utf8::encode_utf8(one),
                        );
                    }
                }
            }
            out
        }

        fn from_json_quoted_path_text_verified<Role, const MAX_BYTES: usize>(
            path: &PathText<Role, MAX_BYTES>,
        ) -> (out: Self)
            requires
                MAX_BYTES <= (MAX_SHORT_COMMAND_ARG_BYTES - 2) / 2,
            ensures
                out@ == vstd::utf8::encode_utf8(
                    vstd::prelude::seq!['"']
                        + Self::spec_escape_path_json_chars(path@)
                        + vstd::prelude::seq!['"'],
                ),
                out@.len() <= 2 + 2 * vstd::utf8::encode_utf8(path@).len(),
                out@.len() <= MAX_SHORT_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(out@),
        {
            let raw = path.as_str();
            let mut out = String::new();
            out.push('"');
            proof {
                lemma_cli_ascii_encode_utf8_len(vstd::prelude::seq!['"']);
                assert(out@ =~= vstd::prelude::seq!['"']);
                assert(vstd::utf8::encode_utf8(out@).len() == 1);
                assert(spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(out@)));
                assert(raw@.take(0) =~= Seq::empty());
                assert(vstd::utf8::encode_utf8(raw@.take(0)) =~= Seq::empty());
            }
            let mut chars = raw.chars();
            #[cfg(verus_keep_ghost)]
            let ghost mut consumed: int = 0;

            loop
                invariant_except_break
                    chars.remaining() == raw@.skip(consumed),
                    chars.obeys_prophetic_iter_laws(),
                invariant
                    0 <= consumed <= raw@.len(),
                    symbiote_kernel::spec_chars_safe_unicode_line(raw@),
                    vstd::utf8::encode_utf8(raw@).len() <= MAX_BYTES,
                    MAX_BYTES <= (MAX_SHORT_COMMAND_ARG_BYTES - 2) / 2,
                    out@ == vstd::prelude::seq!['"']
                        + Self::spec_escape_path_json_chars(raw@.take(consumed)),
                    vstd::utf8::encode_utf8(out@).len()
                        <= 1 + 2 * vstd::utf8::encode_utf8(raw@.take(consumed)).len(),
                    spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
                ensures
                    consumed == raw@.len(),
                    out@ == vstd::prelude::seq!['"'] + Self::spec_escape_path_json_chars(raw@),
                    vstd::utf8::encode_utf8(out@).len()
                        <= 1 + 2 * vstd::utf8::encode_utf8(raw@).len(),
                    spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
                decreases raw@.len() - consumed,
            {
                match chars.next() {
                    None => {
                        proof {
                            assert(consumed == raw@.len());
                            assert(raw@.take(consumed) =~= raw@);
                        }
                        break;
                    }
                    Some(ch) => {
                        #[cfg(verus_keep_ghost)]
                        let ghost prev_raw = raw@.take(consumed);
                        proof {
                            assert(raw@[consumed] == ch);
                            assert(symbiote_kernel::spec_is_safe_unicode_scalar(ch as u32));
                            assert(raw@.take(consumed + 1) =~= prev_raw + vstd::prelude::seq![ch]);
                            assert(raw@.take(consumed + 1).drop_last() =~= prev_raw);
                            assert(raw@.take(consumed + 1).last() == ch);
                            vstd::utf8::encode_utf8_concat(prev_raw, vstd::prelude::seq![ch]);
                        }
                        out = Self::push_json_escaped_path_char(out, ch);
                        #[cfg(verus_keep_ghost)]
                        proof {
                            assert(
                                vstd::prelude::seq!['"']
                                    + Self::spec_escape_path_json_chars(prev_raw)
                                    + Self::spec_escape_path_json_char(ch)
                                    =~= vstd::prelude::seq!['"']
                                        + Self::spec_escape_path_json_chars(
                                            raw@.take(consumed + 1)
                                        )
                            );
                            consumed = consumed + 1;
                        }
                    }
                }
            }

            #[cfg(verus_keep_ghost)]
            let ghost before_close = out@;
            out.push('"');
            proof {
                let q = vstd::prelude::seq!['"'];
                assert(out@ =~= before_close + q);
                lemma_cli_ascii_encode_utf8_len(q);
                vstd::utf8::encode_utf8_concat(before_close, q);
                CommandArg::lemma_cli_bytes_nul_free_concat(
                    vstd::utf8::encode_utf8(before_close),
                    vstd::utf8::encode_utf8(q),
                );
            }
            Self { inner: out }
        }

        /// Borrow the underlying validated short argument string.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                vstd::utf8::encode_utf8(out@).len() <= MAX_SHORT_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
        {
            proof {
                use_type_invariant(self);
            }
            self.inner.as_str()
        }

        /// Construct an empty [`ShortCommandArg`] (`""`).
        #[inline]
        #[must_use]
        pub fn empty() -> (out: Self)
            ensures
                out@.len() == 0,
                spec_cli_bytes_nul_free(out@),
        {
            Self { inner: String::new() }
        }

        /// Spec predicate asserting every byte in `bytes` is an ASCII decimal digit (`b'0'..=b'9'`).
        pub open spec fn spec_bytes_are_ascii_digits(bytes: Seq<u8>) -> bool {
            forall|i: int|
                0 <= i < bytes.len()
                    ==> (b'0' <= (#[trigger] bytes[i]) && bytes[i] <= b'9')
        }

        /// Spec base-10 integer value of a sequence of ASCII decimal digit bytes.
        pub open spec fn spec_ascii_decimal_value(bytes: Seq<u8>) -> int
            decreases bytes.len(),
        {
            if bytes.len() == 0 {
                0
            } else {
                Self::spec_ascii_decimal_value(bytes.drop_last()) * 10
                    + ((bytes.last() - b'0') as int)
            }
        }

        /// Spec predicate asserting `bytes` is the canonical base-10 ASCII encoding of `value`.
        pub open spec fn spec_is_canonical_u64_decimal(bytes: Seq<u8>, value: u64) -> bool {
            1 <= bytes.len()
                && bytes.len() <= 20
                && Self::spec_bytes_are_ascii_digits(bytes)
                && (bytes.len() > 1 ==> bytes[0] != b'0')
                && Self::spec_ascii_decimal_value(bytes) == value as int
        }

        spec fn spec_pow10(exp: int) -> int
            decreases exp,
        {
            if exp <= 0 {
                1
            } else {
                10 * Self::spec_pow10(exp - 1)
            }
        }

        spec fn spec_rev_digits_value(digits: Seq<char>) -> int
            decreases digits.len(),
        {
            if digits.len() == 0 {
                0
            } else {
                Self::spec_rev_digits_value(digits.drop_last())
                    + (((digits.last() as u8) - b'0') as int)
                        * Self::spec_pow10(digits.len() - 1)
            }
        }

        /// Append one validated non-NUL [`CommandChar`] if the resulting UTF-8 byte
        /// length fits within `limit.min(MAX_SHORT_COMMAND_ARG_BYTES)`, returning
        /// `(self, false)` unchanged on overflow.
        #[must_use]
        pub fn try_push_char_within(self, ch: CommandChar, limit: usize) -> (out: (Self, bool))
            ensures
                out.0@.len() <= MAX_SHORT_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(out.0@),
                out.1 <==> (self@.len() + vstd::utf8::encode_scalar(ch@ as u32).len()
                    <= limit as int
                    && self@.len() + vstd::utf8::encode_scalar(ch@ as u32).len()
                        <= MAX_SHORT_COMMAND_ARG_BYTES as int),
                !out.1 ==> out.0@ == self@,
                out.1 ==> (out.0@
                    == self@ + vstd::utf8::encode_utf8(vstd::prelude::seq![ch@])
                    && out.0@.len()
                        == self@.len() + vstd::utf8::encode_scalar(ch@ as u32).len()
                    && out.0@.len() <= limit as int),
        {
            proof {
                use_type_invariant(&self);
            }
            let cap =
                if limit <= MAX_SHORT_COMMAND_ARG_BYTES { limit } else { MAX_SHORT_COMMAND_ARG_BYTES };
            let scalar = ch.as_char();
            let char_len = verified_char_len_utf8(scalar);
            let mut inner = self.inner;
            let cur_slice = inner.as_str();
            #[expect(
                clippy::needless_as_bytes,
                reason = "Verus proves UTF-8 byte length <= usize::MAX via str::as_bytes"
            )]
            let cur_len = cur_slice.as_bytes().len();
            if cur_len > cap || char_len > cap - cur_len {
                return (Self { inner }, false);
            }
            #[cfg(verus_keep_ghost)]
            let ghost before = inner@;
            inner.push(scalar);
            proof {
                let s = vstd::prelude::seq![scalar];
                assert(inner@ =~= before + s);
                lemma_cli_non_nul_char_utf8_nul_free(scalar);
                vstd::utf8::encode_utf8_concat(before, s);
                CommandArg::lemma_cli_bytes_nul_free_concat(
                    vstd::utf8::encode_utf8(before),
                    vstd::utf8::encode_utf8(s),
                );
            }
            (Self { inner }, true)
        }

        fn u64_to_rev_digits(value: u64) -> (digits: Vec<char>)
            ensures
                1 <= digits@.len() && digits@.len() <= 20,
                Self::spec_rev_digits_value(digits@) == value as int,
                digits@.len() > 1 ==> digits@.last() != '0',
                forall|k: int|
                    0 <= k < digits@.len()
                        ==> '0' <= (#[trigger] digits@[k]) && digits@[k] <= '9',
        {
            let mut digits: Vec<char> = Vec::new();
            let mut rem = value;
            loop
                invariant_except_break
                    digits@.len() < 20,
                    digits@.len() == 0 ==> rem == value,
                    digits@.len() > 0 ==> rem > 0,
                    digits@.len() == 1 ==> rem <= 1_844_674_407_370_955_161u64,
                    digits@.len() == 2 ==> rem <= 184_467_440_737_095_516u64,
                    digits@.len() == 3 ==> rem <= 18_446_744_073_709_551u64,
                    digits@.len() == 4 ==> rem <= 1_844_674_407_370_955u64,
                    digits@.len() == 5 ==> rem <= 184_467_440_737_095u64,
                    digits@.len() == 6 ==> rem <= 18_446_744_073_709u64,
                    digits@.len() == 7 ==> rem <= 1_844_674_407_370u64,
                    digits@.len() == 8 ==> rem <= 184_467_440_737u64,
                    digits@.len() == 9 ==> rem <= 18_446_744_073u64,
                    digits@.len() == 10 ==> rem <= 1_844_674_407u64,
                    digits@.len() == 11 ==> rem <= 184_467_440u64,
                    digits@.len() == 12 ==> rem <= 18_446_744u64,
                    digits@.len() == 13 ==> rem <= 1_844_674u64,
                    digits@.len() == 14 ==> rem <= 184_467u64,
                    digits@.len() == 15 ==> rem <= 18_446u64,
                    digits@.len() == 16 ==> rem <= 1_844u64,
                    digits@.len() == 17 ==> rem <= 184u64,
                    digits@.len() == 18 ==> rem <= 18u64,
                    digits@.len() == 19 ==> rem <= 1u64,
                invariant
                    (rem as int) * Self::spec_pow10(digits@.len() as int)
                        + Self::spec_rev_digits_value(digits@)
                        == value as int,
                    forall|k: int|
                        0 <= k < digits@.len()
                            ==> '0' <= (#[trigger] digits@[k]) && digits@[k] <= '9',
                ensures
                    1 <= digits@.len() && digits@.len() <= 20,
                    rem == 0,
                    Self::spec_rev_digits_value(digits@) == value as int,
                    digits@.len() > 1 ==> digits@.last() != '0',
                decreases rem, if digits@.len() == 0 { 1int } else { 0int },
            {
                #[cfg(verus_keep_ghost)]
                let ghost prev_digits = digits@;
                #[cfg(verus_keep_ghost)]
                let ghost prev_rem = rem;
                let digit = ((rem % 10) as u8 + b'0') as char;
                digits.push(digit);
                rem /= 10;
                proof {
                    let k = prev_digits.len() as int;
                    let d = (prev_rem % 10) as int;
                    let q = (prev_rem / 10) as int;
                    assert(digits@.drop_last() =~= prev_digits);
                    assert(digits@.last() == digit);
                    assert(((digit as u8) - b'0') as int == d);
                    assert(Self::spec_pow10(k + 1) == 10 * Self::spec_pow10(k));
                    assert(q * 10 + d == prev_rem as int);
                    assert(
                        q * Self::spec_pow10(k + 1) + d * Self::spec_pow10(k)
                            == (prev_rem as int) * Self::spec_pow10(k)
                    ) by (nonlinear_arith)
                        requires
                            q * 10 + d == prev_rem as int,
                            Self::spec_pow10(k + 1) == 10 * Self::spec_pow10(k);
                }
                if rem == 0 {
                    break;
                }
            }
            digits
        }

        /// Format a `u64` in canonical base-10 ASCII inside Verus as a validated [`ShortCommandArg`].
        #[must_use]
        pub fn from_u64_verified(value: u64) -> (out: Self)
            ensures
                Self::spec_is_canonical_u64_decimal(out@, value),
                1 <= out@.len() && out@.len() <= 20,
                spec_cli_bytes_nul_free(out@),
        {
            let digits = Self::u64_to_rev_digits(value);
            let mut inner = String::new();
            let mut idx = digits.len();
            proof {
                assert(digits@.take(idx as int) =~= digits@);
                lemma_cli_ascii_encode_utf8_len(inner@);
            }
            while idx > 0
                invariant
                    idx <= digits@.len(),
                    1 <= digits@.len() && digits@.len() <= 20,
                    Self::spec_rev_digits_value(digits@) == value as int,
                    digits@.len() > 1 ==> digits@.last() != '0',
                    inner@.len() == digits@.len() - idx,
                    inner@.len() > 0 ==> inner@[0] == digits@.last(),
                    forall|k: int|
                        0 <= k < digits@.len()
                            ==> '0' <= (#[trigger] digits@[k]) && digits@[k] <= '9',
                    forall|k: int|
                        0 <= k < inner@.len()
                            ==> '0' <= (#[trigger] inner@[k]) && inner@[k] <= '9',
                    Self::spec_ascii_decimal_value(vstd::utf8::encode_utf8(inner@))
                        * Self::spec_pow10(idx as int)
                        + Self::spec_rev_digits_value(digits@.take(idx as int))
                        == value as int,
                decreases idx,
            {
                #[cfg(verus_keep_ghost)]
                let ghost prev_idx = idx;
                #[cfg(verus_keep_ghost)]
                let ghost prev_inner = inner@;
                idx -= 1;
                let ch = digits[idx];
                inner.push(ch);
                proof {
                    assert(inner@ =~= prev_inner + vstd::prelude::seq![ch]);
                    lemma_cli_ascii_encode_utf8_len(prev_inner);
                    lemma_cli_ascii_encode_utf8_len(inner@);
                    let prev_bytes = vstd::utf8::encode_utf8(prev_inner);
                    let cur_bytes = vstd::utf8::encode_utf8(inner@);
                    assert(cur_bytes.drop_last() =~= prev_bytes);
                    assert(cur_bytes.last() == ch as u8);
                    assert(digits@.take(prev_idx as int).drop_last() =~= digits@.take(idx as int));
                    assert(digits@.take(prev_idx as int).last() == ch);
                    assert(Self::spec_pow10(prev_idx as int) == 10 * Self::spec_pow10(idx as int));
                    let d = ((ch as u8) - b'0') as int;
                    let pv = Self::spec_ascii_decimal_value(prev_bytes);
                    let p = Self::spec_pow10(idx as int);
                    assert((pv * 10 + d) * p == pv * (10 * p) + d * p) by (nonlinear_arith);
                }
            }
            proof {
                lemma_cli_ascii_encode_utf8_len(inner@);
                let bytes = vstd::utf8::encode_utf8(inner@);
                assert forall|k: int| 0 <= k < bytes.len() implies
                    (b'0' <= (#[trigger] bytes[k]) && bytes[k] <= b'9') by {
                    assert(bytes[k] == inner@[k] as u8);
                };
                if bytes.len() > 1 {
                    assert(bytes[0] == inner@[0] as u8);
                }
                assert(idx == 0);
                assert(digits@.take(0) =~= Seq::<char>::empty());
                assert(Self::spec_rev_digits_value(digits@.take(0)) == 0);
                assert(Self::spec_pow10(0) == 1);
                let v = Self::spec_ascii_decimal_value(bytes);
                assert(v * 1 == v) by (nonlinear_arith);
                assert(Self::spec_is_canonical_u64_decimal(bytes, value));
            }
            Self { inner }
        }

        /// Clone this [`ShortCommandArg`] inside Verus, preserving its exact UTF-8 bytes
        /// and bounded NUL-free invariant.
        fn clone_verified(&self) -> (out: Self)
            ensures
                out@ == self@,
                out@.len() <= MAX_SHORT_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(out@),
        {
            proof {
                use_type_invariant(self);
            }
            Self { inner: self.inner.as_str().to_owned() }
        }

        /// Widen this [`ShortCommandArg`] infallibly into a [`CommandArg`].
        #[inline]
        #[must_use]
        pub fn into_command_arg(self) -> (out: CommandArg)
            ensures
                out@ == self@,
                out@.len() <= MAX_SHORT_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(out@),
        {
            proof {
                use_type_invariant(&self);
            }
            CommandArg { inner: self.inner }
        }
    }
}

impl CommandChar {
    /// Construct a [`CommandChar`] at compile time after proving `C != '\0'`.
    ///
    /// Supplying `'\0'` fails the compile-time guard:
    ///
    /// ```compile_fail,E0080
    /// use symbiote_adapter_cli::CommandChar;
    ///
    /// let _nul = CommandChar::const_new::<'\0'>();
    /// ```
    #[inline]
    #[must_use]
    pub const fn const_new<const C: char>() -> Self {
        const {
            assert!(C != '\0', "CommandChar cannot be NUL");
        }
        Self(C)
    }
}

impl Clone for ShortCommandArg {
    #[inline]
    fn clone(&self) -> Self {
        self.clone_verified()
    }
}

impl From<ShortCommandArg> for CommandArg {
    #[inline]
    fn from(arg: ShortCommandArg) -> Self {
        arg.into_command_arg()
    }
}

impl From<u32> for ShortCommandArg {
    #[inline]
    fn from(value: u32) -> Self {
        Self::from_u64_verified(u64::from(value))
    }
}

impl From<u64> for ShortCommandArg {
    #[inline]
    fn from(value: u64) -> Self {
        Self::from_u64_verified(value)
    }
}

impl<Role, const MAX_BYTES: usize> From<&PathText<Role, MAX_BYTES>> for ShortCommandArg {
    #[inline]
    fn from(path: &PathText<Role, MAX_BYTES>) -> Self {
        Self::from_path_text(path)
    }
}

impl ShortCommandArg {
    /// Construct [`ShortCommandArg`] from a compile-time `&'static str` verified to
    /// contain no NUL byte and to fit within [`MAX_SHORT_COMMAND_ARG_BYTES`].
    ///
    /// ```compile_fail,E0080
    /// use symbiote_adapter_cli::{ShortCommandArg, StaticCommandArg};
    ///
    /// struct NulShort;
    /// impl StaticCommandArg for NulShort {
    ///     const VALUE: &'static str = "bad\0short";
    /// }
    ///
    /// let _arg = ShortCommandArg::from_static::<NulShort>();
    /// ```
    #[must_use]
    pub fn from_static<S: StaticCommandArg>() -> Self {
        const {
            assert!(
                S::VALUE.len() <= MAX_SHORT_COMMAND_ARG_BYTES,
                "static short command argument must fit within MAX_SHORT_COMMAND_ARG_BYTES"
            );
            let mut bytes = S::VALUE.as_bytes();
            while let [first, rest @ ..] = bytes {
                assert!(*first != 0, "static short command argument must not contain a NUL byte");
                bytes = rest;
            }
        }
        Self { inner: S::VALUE.to_owned() }
    }

    /// Construct [`ShortCommandArg`] infallibly from any [`verin::DomainType`] whose
    /// carried predicate proves both NUL-freedom and a byte bound within
    /// [`MAX_SHORT_COMMAND_ARG_BYTES`].
    #[must_use]
    pub fn from_domain<D, M, B>(value: &D) -> Self
    where
        D: verin::DomainType<Raw = String>,
        M: nul_free_sealed::NulFreeSealed,
        B: nul_free_sealed::NulFreeSealed,
        D::Predicate: NulFreeStrPredicate<M> + CommandArgBoundedStrPredicate<B>,
    {
        const {
            let () = <D::Predicate as NulFreeStrPredicate<M>>::ASSERT_NO_NUL;
            let () =
                <D::Predicate as CommandArgBoundedStrPredicate<B>>::ASSERT_FITS_SHORT_COMMAND_ARG;
        }
        Self { inner: value.as_refined().as_inner().clone() }
    }

    /// Construct [`ShortCommandArg`] infallibly from a validated [`PathText`] whose
    /// compile-time `MAX_BYTES` fits within [`MAX_SHORT_COMMAND_ARG_BYTES`].
    ///
    /// ```compile_fail,E0080
    /// use symbiote_adapter_cli::ShortCommandArg;
    /// use symbiote_kernel::PathText;
    ///
    /// enum TooBig {}
    /// let path = PathText::<TooBig, 16_385>::try_new("x".to_owned()).unwrap();
    /// let _arg = ShortCommandArg::from_path_text(&path);
    /// ```
    #[must_use]
    pub fn from_path_text<Role, const MAX_BYTES: usize>(path: &PathText<Role, MAX_BYTES>) -> Self {
        const {
            assert!(
                MAX_BYTES <= MAX_SHORT_COMMAND_ARG_BYTES,
                "PathText byte bound must fit within MAX_SHORT_COMMAND_ARG_BYTES"
            );
        }
        Self::from_path_text_verified(path)
    }

    /// Encode a validated [`PathText`] as an RFC 8259 JSON string literal inside a
    /// [`ShortCommandArg`], verified at compile time to fit within
    /// [`MAX_SHORT_COMMAND_ARG_BYTES`].
    ///
    /// ```compile_fail,E0080
    /// use symbiote_adapter_cli::ShortCommandArg;
    /// use symbiote_kernel::PathText;
    ///
    /// enum TooBigJson {}
    /// let path = PathText::<TooBigJson, 8_192>::try_new("x".to_owned()).unwrap();
    /// let _arg = ShortCommandArg::from_json_quoted_path_text(&path);
    /// ```
    #[must_use]
    pub fn from_json_quoted_path_text<Role, const MAX_BYTES: usize>(
        path: &PathText<Role, MAX_BYTES>,
    ) -> Self {
        const {
            assert!(
                MAX_BYTES <= (MAX_SHORT_COMMAND_ARG_BYTES - 2) / 2,
                "JSON-quoted PathText must fit within MAX_SHORT_COMMAND_ARG_BYTES"
            );
        }
        Self::from_json_quoted_path_text_verified(path)
    }

    /// Collect validated non-NUL [`CommandChar`] items up to `max_bytes` UTF-8 bytes
    /// (clamped to [`MAX_SHORT_COMMAND_ARG_BYTES`]) without splitting any character.
    #[must_use]
    pub fn from_chars_capped(
        chars: impl IntoIterator<Item = CommandChar>,
        max_bytes: usize,
    ) -> Self {
        let mut out = Self::empty();
        for ch in chars {
            let (next, pushed) = out.try_push_char_within(ch, max_bytes);
            out = next;
            if !pushed {
                break;
            }
        }
        out
    }
}

/// Construct a [`ShortCommandArg`] from a compile-time `&'static str` literal
/// verified to contain no NUL (`\0`) byte and fit within [`MAX_SHORT_COMMAND_ARG_BYTES`].
#[macro_export]
macro_rules! short_command_arg {
    ($lit:expr) => {{
        struct StaticShortArg;
        impl $crate::StaticCommandArg for StaticShortArg {
            const VALUE: &'static str = $lit;
        }
        $crate::ShortCommandArg::from_static::<StaticShortArg>()
    }};
}

impl Clone for CommandArg {
    #[inline]
    fn clone(&self) -> Self {
        self.clone_verified()
    }
}

impl Deref for CommandArg {
    type Target = str;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl AsRef<str> for CommandArg {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<OsStr> for CommandArg {
    #[inline]
    fn as_ref(&self) -> &OsStr {
        OsStr::new(self.as_str())
    }
}

impl AsRef<std::path::Path> for CommandArg {
    #[inline]
    fn as_ref(&self) -> &std::path::Path {
        std::path::Path::new(self.as_str())
    }
}

impl Borrow<str> for CommandArg {
    #[inline]
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for CommandArg {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq<str> for CommandArg {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for CommandArg {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for CommandArg {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl serde::Serialize for CommandArg {
    #[inline]
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl schemars::JsonSchema for CommandArg {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("CommandArg")
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("symbiote_adapter_cli::CommandArg")
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "description": "Single NUL-free CLI argument. JSON Schema maxLength counts Unicode characters, and deserialization additionally enforces at most 131,071 UTF-8 bytes (131,072 bytes including trailing NUL).",
            "maxLength": MAX_COMMAND_ARG_BYTES,
            "pattern": "^[^\\u0000]*$"
        })
    }
}

impl<Role, const MAX_BYTES: usize> From<&PathText<Role, MAX_BYTES>> for CommandArg {
    #[inline]
    fn from(path: &PathText<Role, MAX_BYTES>) -> Self {
        Self::from_path_text(path)
    }
}

impl TryFrom<&symbiote_provider_contract::PromptText> for CommandArg {
    type Error = CommandArgsError;

    #[inline]
    fn try_from(prompt: &symbiote_provider_contract::PromptText) -> Result<Self, Self::Error> {
        Self::try_from_prompt(prompt)
    }
}

impl From<crate::provider::BuiltInOption> for CommandArg {
    #[inline]
    fn from(option: crate::provider::BuiltInOption) -> Self {
        Self::from_built_in_option(option)
    }
}

impl CommandArg {
    /// Validate that `raw` fits within [`MAX_COMMAND_ARG_BYTES`] (`131_071`) and
    /// contains no embedded NUL (`\0`) byte and construct [`CommandArg`].
    ///
    /// # Errors
    ///
    /// Returns [`CommandArgsError`] if `raw` exceeds [`MAX_COMMAND_ARG_BYTES`] or
    /// contains a NUL (`\0`) byte, without echoing the argument contents.
    pub fn try_new(raw: String) -> Result<Self, CommandArgsError> {
        Self::try_new_verified(raw).map_err(|err| match err {
            CommandArgRawError::TooLong { actual } => CommandArgsError(format!(
                "command argument byte length {actual} exceeds maximum {MAX_COMMAND_ARG_BYTES}"
            )),
            CommandArgRawError::EmbeddedNul => {
                CommandArgsError("command argument contains a NUL byte".to_owned())
            }
        })
    }

    /// Validate that a NUL-free [`symbiote_provider_contract::PromptText`] fits
    /// within [`MAX_COMMAND_ARG_BYTES`] (`131_071`) and construct [`CommandArg`].
    ///
    /// # Errors
    ///
    /// Returns [`CommandArgsError`] if `prompt` exceeds [`MAX_COMMAND_ARG_BYTES`]
    /// (for example a maximum `131_072`-byte stdin prompt), without echoing text.
    pub fn try_from_prompt(
        prompt: &symbiote_provider_contract::PromptText,
    ) -> Result<Self, CommandArgsError> {
        Self::try_from_prompt_verified(prompt).map_err(|actual| {
            CommandArgsError(format!(
                "command argument byte length {actual} exceeds maximum {MAX_COMMAND_ARG_BYTES}"
            ))
        })
    }

    /// Construct [`CommandArg`] infallibly from a validated [`PathText`] whose
    /// compile-time `MAX_BYTES` fits within [`MAX_COMMAND_ARG_BYTES`].
    ///
    /// Supplying a `PathText` whose byte bound exceeds [`MAX_COMMAND_ARG_BYTES`]
    /// fails the compile-time guard:
    ///
    /// ```compile_fail,E0080
    /// use symbiote_adapter_cli::CommandArg;
    /// use symbiote_kernel::PathText;
    ///
    /// enum TooBigPath {}
    /// let path = PathText::<TooBigPath, 131_072>::try_new("x".to_owned()).unwrap();
    /// let _arg = CommandArg::from_path_text(&path);
    /// ```
    #[must_use]
    pub fn from_path_text<Role, const MAX_BYTES: usize>(path: &PathText<Role, MAX_BYTES>) -> Self {
        const {
            assert!(
                MAX_BYTES <= MAX_COMMAND_ARG_BYTES,
                "PathText byte bound must fit within MAX_COMMAND_ARG_BYTES"
            );
        }
        Self::from_path_text_verified(path)
    }

    /// Construct [`CommandArg`] from a compile-time `&'static str` verified to contain no
    /// NUL byte and to fit within [`MAX_COMMAND_ARG_BYTES`].
    ///
    /// Static literals containing an embedded NUL (`\0`) byte fail the compile-time guard:
    ///
    /// ```compile_fail,E0080
    /// use symbiote_adapter_cli::{CommandArg, StaticCommandArg};
    ///
    /// struct NulFlag;
    /// impl StaticCommandArg for NulFlag {
    ///     const VALUE: &'static str = "--bad\0flag";
    /// }
    ///
    /// let _arg = CommandArg::from_static::<NulFlag>();
    /// ```
    #[must_use]
    pub fn from_static<S: StaticCommandArg>() -> Self {
        const {
            assert!(
                S::VALUE.len() <= MAX_COMMAND_ARG_BYTES,
                "static command argument must fit within MAX_COMMAND_ARG_BYTES"
            );
            let mut bytes = S::VALUE.as_bytes();
            while let [first, rest @ ..] = bytes {
                assert!(*first != 0, "static command argument must not contain a NUL byte");
                bytes = rest;
            }
        }
        Self { inner: S::VALUE.to_owned() }
    }

    /// Construct [`CommandArg`] infallibly from any [`verin::DomainType`] whose
    /// carried predicate proves every value is free of NUL (`\0`) bytes.
    ///
    /// Reads the string directly from [`verin::DomainType::as_refined`] so a custom
    /// `DomainType` implementation cannot bypass the carried predicate proof.
    ///
    /// NUL-permitting domain types such as `SteeringGuidance` are rejected at compile time:
    ///
    /// ```compile_fail
    /// use symbiote_adapter_cli::CommandArg;
    /// use symbiote_runtime::SteeringGuidance;
    ///
    /// let guidance = SteeringGuidance::try_new("bad\0guidance".to_owned()).unwrap();
    /// let _arg = CommandArg::from_domain(&guidance);
    /// ```
    ///
    /// Trait-eligible bounded domains whose character predicate permits `CharLiteral<'\0'>`
    /// fail the compile-time `ASSERT_NO_NUL` guard:
    ///
    /// ```compile_fail,E0080
    /// use symbiote_adapter_cli::CommandArg;
    /// use verin::{And, CharLiteral, DomainType, EachChar, LenBytes, Refined, Schema, StrRule, Value};
    ///
    /// #[derive(Value)]
    /// struct NulCharDomain(Refined<String, StrRule<And<LenBytes<1, 16>, EachChar<CharLiteral<'\0'>>>>>);
    /// impl DomainType for NulCharDomain {
    ///     type Raw = String;
    ///     type Predicate = StrRule<And<LenBytes<1, 16>, EachChar<CharLiteral<'\0'>>>>;
    ///     type Error = ();
    ///
    ///     fn try_new(raw: String) -> Result<Self, ()> {
    ///         Refined::try_new(raw).map(Self).map_err(|_| ())
    ///     }
    ///     fn as_inner(&self) -> &String { self.0.as_inner() }
    ///     fn into_inner(self) -> String { self.0.into_inner() }
    ///     fn as_refined(&self) -> &Refined<String, Self::Predicate> { &self.0 }
    ///     fn into_refined(self) -> Refined<String, Self::Predicate> { self.0 }
    ///     fn from_refined(refined: Refined<String, Self::Predicate>) -> Self { Self(refined) }
    ///     fn schema() -> Schema { Schema::Empty }
    /// }
    ///
    /// let domain = NulCharDomain::try_new("\0".to_owned()).unwrap();
    /// let _arg = CommandArg::from_domain(&domain);
    /// ```
    ///
    /// Trait-eligible bounded domains whose character predicate permits `AsciiByte<0>` also
    /// fail the compile-time `ASSERT_NO_NUL` guard:
    ///
    /// ```compile_fail,E0080
    /// use symbiote_adapter_cli::CommandArg;
    /// use verin::{And, AsciiByte, DomainType, EachChar, LenBytes, Refined, Schema, StrRule, Value};
    ///
    /// #[derive(Value)]
    /// struct NulByteDomain(Refined<String, StrRule<And<LenBytes<1, 16>, EachChar<AsciiByte<0>>>>>);
    /// impl DomainType for NulByteDomain {
    ///     type Raw = String;
    ///     type Predicate = StrRule<And<LenBytes<1, 16>, EachChar<AsciiByte<0>>>>;
    ///     type Error = ();
    ///
    ///     fn try_new(raw: String) -> Result<Self, ()> {
    ///         Refined::try_new(raw).map(Self).map_err(|_| ())
    ///     }
    ///     fn as_inner(&self) -> &String { self.0.as_inner() }
    ///     fn into_inner(self) -> String { self.0.into_inner() }
    ///     fn as_refined(&self) -> &Refined<String, Self::Predicate> { &self.0 }
    ///     fn into_refined(self) -> Refined<String, Self::Predicate> { self.0 }
    ///     fn from_refined(refined: Refined<String, Self::Predicate>) -> Self { Self(refined) }
    ///     fn schema() -> Schema { Schema::Empty }
    /// }
    ///
    /// let domain = NulByteDomain::try_new("\0".to_owned()).unwrap();
    /// let _arg = CommandArg::from_domain(&domain);
    /// ```
    ///
    /// Trait-eligible NUL-free domains whose carried length bound exceeds
    /// [`MAX_COMMAND_ARG_BYTES`] (`131_071`) fail the compile-time `ASSERT_FITS_COMMAND_ARG`
    /// guard:
    ///
    /// ```compile_fail,E0080
    /// use symbiote_adapter_cli::CommandArg;
    /// use verin::{
    ///     And, DomainType, EachChar, LenBytes, PrintableLineChar, Refined, Schema, StrRule, Value,
    /// };
    ///
    /// #[derive(Value)]
    /// struct OversizedDomain(
    ///     Refined<String, StrRule<And<LenBytes<1, 131_072>, EachChar<PrintableLineChar>>>>,
    /// );
    /// impl DomainType for OversizedDomain {
    ///     type Raw = String;
    ///     type Predicate = StrRule<And<LenBytes<1, 131_072>, EachChar<PrintableLineChar>>>;
    ///     type Error = ();
    ///
    ///     fn try_new(raw: String) -> Result<Self, ()> {
    ///         Refined::try_new(raw).map(Self).map_err(|_| ())
    ///     }
    ///     fn as_inner(&self) -> &String { self.0.as_inner() }
    ///     fn into_inner(self) -> String { self.0.into_inner() }
    ///     fn as_refined(&self) -> &Refined<String, Self::Predicate> { &self.0 }
    ///     fn into_refined(self) -> Refined<String, Self::Predicate> { self.0 }
    ///     fn from_refined(refined: Refined<String, Self::Predicate>) -> Self { Self(refined) }
    ///     fn schema() -> Schema { Schema::Empty }
    /// }
    ///
    /// let domain = OversizedDomain::try_new("hello".to_owned()).unwrap();
    /// let _arg = CommandArg::from_domain(&domain);
    /// ```
    #[must_use]
    pub fn from_domain<D, M, B>(value: &D) -> Self
    where
        D: verin::DomainType<Raw = String>,
        M: nul_free_sealed::NulFreeSealed,
        B: nul_free_sealed::NulFreeSealed,
        D::Predicate: NulFreeStrPredicate<M> + CommandArgBoundedStrPredicate<B>,
    {
        const {
            let () = <D::Predicate as NulFreeStrPredicate<M>>::ASSERT_NO_NUL;
            let () = <D::Predicate as CommandArgBoundedStrPredicate<B>>::ASSERT_FITS_COMMAND_ARG;
        }
        Self { inner: value.as_refined().as_inner().clone() }
    }

    /// Construct [`CommandArg`] from a [`serde_json::Value`], failing closed if its
    /// compact JSON serialization exceeds [`MAX_COMMAND_ARG_BYTES`].
    ///
    /// # Errors
    ///
    /// Returns [`CommandArgsError`] if the compact JSON encoding exceeds
    /// [`MAX_COMMAND_ARG_BYTES`], without echoing the JSON payload.
    pub fn try_from_json(value: &serde_json::Value) -> Result<Self, CommandArgsError> {
        Self::try_new(value.to_string())
    }

    /// Concatenate a slice of validated NUL-free [`CommandArg`] parts, failing closed
    /// with the complete saturating total byte length if the combined UTF-8 bytes
    /// exceed [`MAX_COMMAND_ARG_BYTES`].
    ///
    /// # Errors
    ///
    /// Returns [`CommandArgsError`] if the combined UTF-8 byte length exceeds
    /// [`MAX_COMMAND_ARG_BYTES`], without echoing argument contents.
    pub fn try_concat_slice(parts: &[Self]) -> Result<Self, CommandArgsError> {
        Self::try_concat_slice_verified(parts).map_err(|actual| {
            CommandArgsError(format!(
                "command argument byte length {actual} exceeds maximum {MAX_COMMAND_ARG_BYTES}"
            ))
        })
    }

    /// Concatenate a fixed-size sequence of validated NUL-free [`CommandArg`] parts,
    /// failing closed if the combined UTF-8 bytes exceed [`MAX_COMMAND_ARG_BYTES`].
    ///
    /// # Errors
    ///
    /// Returns [`CommandArgsError`] if the combined UTF-8 byte length exceeds
    /// [`MAX_COMMAND_ARG_BYTES`], without echoing argument contents.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "owned fixed-array ergonomics delegate to Verus-verified try_concat_slice"
    )]
    pub fn try_concat<const N: usize>(parts: [Self; N]) -> Result<Self, CommandArgsError> {
        Self::try_concat_slice(&parts)
    }

    /// Concatenate at most [`MAX_SHORT_COMMAND_ARG_PARTS`] validated [`ShortCommandArg`]
    /// fragments infallibly into a [`CommandArg`], proven at compile time and in Verus
    /// to fit within [`MAX_COMMAND_ARG_BYTES`].
    ///
    /// Supplying more than [`MAX_SHORT_COMMAND_ARG_PARTS`] parts fails at compile time:
    ///
    /// ```compile_fail,E0080
    /// use symbiote_adapter_cli::{CommandArg, short_command_arg};
    ///
    /// let _too_many = CommandArg::concat_short([
    ///     short_command_arg!("1"),
    ///     short_command_arg!("2"),
    ///     short_command_arg!("3"),
    ///     short_command_arg!("4"),
    ///     short_command_arg!("5"),
    ///     short_command_arg!("6"),
    ///     short_command_arg!("7"),
    ///     short_command_arg!("8"),
    /// ]);
    /// ```
    #[expect(
        clippy::needless_pass_by_value,
        reason = "owned fixed-array ergonomics delegate to Verus-verified concat_short_slice"
    )]
    #[must_use]
    pub fn concat_short<const N: usize>(parts: [ShortCommandArg; N]) -> Self {
        const {
            assert!(
                N <= MAX_SHORT_COMMAND_ARG_PARTS,
                "concat_short accepts at most MAX_SHORT_COMMAND_ARG_PARTS fragments"
            );
        }
        Self::concat_short_slice(&parts)
    }

    /// Iterate over the validated non-NUL characters of this argument.
    pub fn chars(&self) -> impl Iterator<Item = CommandChar> + '_ {
        self.inner.chars().map(CommandChar)
    }

    /// Append one validated non-NUL [`CommandChar`] to this argument if the
    /// resulting UTF-8 bytes stay within [`MAX_COMMAND_ARG_BYTES`].
    ///
    /// # Errors
    ///
    /// Returns [`CommandArgsError`] if appending `ch` would exceed
    /// [`MAX_COMMAND_ARG_BYTES`], leaving `self` unchanged.
    pub fn try_push_char(&mut self, ch: CommandChar) -> Result<(), CommandArgsError> {
        let prev = core::mem::replace(self, ShortCommandArg::empty().into_command_arg());
        match prev.try_push_char_verified(ch) {
            Ok(next) => {
                *self = next;
                Ok(())
            }
            Err((unchanged, actual)) => {
                *self = unchanged;
                Err(CommandArgsError(format!(
                    "command argument byte length {actual} exceeds maximum {MAX_COMMAND_ARG_BYTES}"
                )))
            }
        }
    }

    /// Remove and return the last [`CommandChar`], if any.
    pub fn pop(&mut self) -> Option<CommandChar> {
        self.inner.pop().map(CommandChar)
    }
}

impl From<u32> for CommandArg {
    #[inline]
    fn from(value: u32) -> Self {
        ShortCommandArg::from(value).into_command_arg()
    }
}

impl From<u64> for CommandArg {
    #[inline]
    fn from(value: u64) -> Self {
        ShortCommandArg::from(value).into_command_arg()
    }
}

/// Construct a [`CommandArg`] from a compile-time `&'static str` literal verified
/// to contain no embedded NUL (`\0`) byte.
#[macro_export]
macro_rules! static_command_arg {
    ($lit:expr) => {{
        struct StaticArg;
        impl $crate::StaticCommandArg for StaticArg {
            const VALUE: &'static str = $lit;
        }
        $crate::CommandArg::from_static::<StaticArg>()
    }};
}

verin::verus! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum CommandArgsRawError {
        TooMany(usize),
        TooLong { index: usize, actual: usize },
        EmbeddedNul { index: usize },
    }

    /// Validate every raw argument string in `args` inside Verus against
    /// [`MAX_COMMAND_ARG_BYTES`] and NUL-byte freedom.
    fn validate_command_args_verified(
        args: &[String],
    ) -> (out: Result<Vec<CommandArg>, CommandArgsRawError>)
        ensures
            match out {
                Ok(validated) => {
                    validated@.len() == args@.len()
                        && forall|i: int|
                            0 <= i < validated@.len()
                                ==> (#[trigger] validated@[i])@
                                    == vstd::utf8::encode_utf8(args@[i]@)
                }
                Err(CommandArgsRawError::TooLong { index, actual }) => {
                    index < args@.len()
                        && actual == vstd::utf8::encode_utf8(args@[index as int]@).len()
                        && actual > MAX_COMMAND_ARG_BYTES
                        && forall|k: int|
                            0 <= k < index as int
                                ==> (vstd::utf8::encode_utf8((#[trigger] args@[k])@).len()
                                    <= MAX_COMMAND_ARG_BYTES
                                    && spec_cli_bytes_nul_free(
                                        vstd::utf8::encode_utf8(args@[k]@),
                                    ))
                }
                Err(CommandArgsRawError::EmbeddedNul { index }) => {
                    index < args@.len()
                        && vstd::utf8::encode_utf8(args@[index as int]@).len()
                            <= MAX_COMMAND_ARG_BYTES
                        && !spec_cli_bytes_nul_free(
                            vstd::utf8::encode_utf8(args@[index as int]@),
                        )
                        && forall|k: int|
                            0 <= k < index as int
                                ==> (vstd::utf8::encode_utf8((#[trigger] args@[k])@).len()
                                    <= MAX_COMMAND_ARG_BYTES
                                    && spec_cli_bytes_nul_free(
                                        vstd::utf8::encode_utf8(args@[k]@),
                                    ))
                }
                Err(CommandArgsRawError::TooMany(_)) => false,
            },
    {
        let mut validated: Vec<CommandArg> = Vec::with_capacity(args.len());
        let mut idx: usize = 0;
        while idx < args.len()
            invariant
                0 <= idx <= args@.len(),
                validated@.len() == idx,
                forall|k: int|
                    0 <= k < idx
                        ==> (#[trigger] validated@[k])@
                            == vstd::utf8::encode_utf8(args@[k]@),
                forall|k: int|
                    0 <= k < idx
                        ==> (vstd::utf8::encode_utf8((#[trigger] args@[k])@).len()
                            <= MAX_COMMAND_ARG_BYTES
                            && spec_cli_bytes_nul_free(
                                vstd::utf8::encode_utf8(args@[k]@),
                            )),
            decreases args@.len() - idx,
        {
            let raw = args[idx].as_str().to_owned();
            match CommandArg::try_new_verified(raw) {
                Ok(arg) => {
                    validated.push(arg);
                    idx += 1;
                }
                Err(CommandArgRawError::TooLong { actual }) => {
                    return Err(CommandArgsRawError::TooLong { index: idx, actual });
                }
                Err(CommandArgRawError::EmbeddedNul) => {
                    return Err(CommandArgsRawError::EmbeddedNul { index: idx });
                }
            }
        }
        Ok(validated)
    }

    /// Bounded sequence of validated NUL-free command-line arguments (`0..=128` entries).
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct CommandArgs {
        items: Vec<CommandArg>,
    }

    #[cfg(verus_keep_ghost)]
    impl View for CommandArgs {
        type V = Seq<CommandArg>;

        closed spec fn view(&self) -> Seq<CommandArg> {
            self.items@
        }
    }

    impl CommandArgs {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.items@.len() <= MAX_COMMAND_ARGS
        }

        /// Construct an empty [`CommandArgs`] list.
        #[inline]
        #[must_use]
        pub const fn empty() -> (out: Self)
            ensures
                out@.len() == 0,
        {
            Self { items: Vec::new() }
        }

        /// Validate raw argument strings against [`MAX_COMMAND_ARGS`],
        /// [`MAX_COMMAND_ARG_BYTES`], and NUL-byte freedom inside Verus, discharging
        /// the type invariant without unverified caller preconditions.
        fn try_from_raw_slice_verified(args: &[String]) -> (out: Result<Self, CommandArgsRawError>)
            ensures
                match out {
                    Ok(validated) => {
                        args@.len() <= MAX_COMMAND_ARGS
                            && validated@.len() == args@.len()
                            && forall|i: int|
                                0 <= i < validated@.len()
                                    ==> (#[trigger] validated@[i])@
                                        == vstd::utf8::encode_utf8(args@[i]@)
                    }
                    Err(CommandArgsRawError::TooMany(actual)) => {
                        actual == args@.len() && args@.len() > MAX_COMMAND_ARGS
                    }
                    Err(CommandArgsRawError::TooLong { index, actual }) => {
                        args@.len() <= MAX_COMMAND_ARGS
                            && index < args@.len()
                            && actual == vstd::utf8::encode_utf8(args@[index as int]@).len()
                            && actual > MAX_COMMAND_ARG_BYTES
                            && forall|k: int|
                                0 <= k < index as int
                                    ==> (vstd::utf8::encode_utf8((#[trigger] args@[k])@).len()
                                        <= MAX_COMMAND_ARG_BYTES
                                        && spec_cli_bytes_nul_free(
                                            vstd::utf8::encode_utf8(args@[k]@),
                                        ))
                    }
                    Err(CommandArgsRawError::EmbeddedNul { index }) => {
                        args@.len() <= MAX_COMMAND_ARGS
                            && index < args@.len()
                            && vstd::utf8::encode_utf8(args@[index as int]@).len()
                                <= MAX_COMMAND_ARG_BYTES
                            && !spec_cli_bytes_nul_free(
                                vstd::utf8::encode_utf8(args@[index as int]@),
                            )
                            && forall|k: int|
                                0 <= k < index as int
                                    ==> (vstd::utf8::encode_utf8((#[trigger] args@[k])@).len()
                                        <= MAX_COMMAND_ARG_BYTES
                                        && spec_cli_bytes_nul_free(
                                            vstd::utf8::encode_utf8(args@[k]@),
                                        ))
                    }
                },
        {
            if args.len() > MAX_COMMAND_ARGS {
                return Err(CommandArgsRawError::TooMany(args.len()));
            }
            match validate_command_args_verified(args) {
                Ok(items) => Ok(Self { items }),
                Err(err) => Err(err),
            }
        }

        /// Construct [`CommandArgs`] infallibly from a fixed-size array of
        /// validated NUL-free [`CommandArg`] values whose length is verified at
        /// compile time against [`MAX_COMMAND_ARGS`].
        #[expect(
            clippy::needless_pass_by_value,
            reason = "owned fixed-array API delegates to Verus-verified append_cloned_args"
        )]
        #[must_use]
        pub fn from_validated_array<const N: usize>(args: [CommandArg; N]) -> (out: Self)
            requires
                N <= MAX_COMMAND_ARGS,
            ensures
                out@.len() == N,
                Self::spec_arg_bytes(out@) == Self::spec_arg_bytes(args@),
        {
            #[cfg(not(verus_keep_ghost))]
            const {
                assert!(
                    N <= MAX_COMMAND_ARGS,
                    "command arguments must fit within MAX_COMMAND_ARGS"
                );
            }
            let items = Self::append_cloned_args(Vec::new(), &args);
            proof {
                assert(Self::spec_arg_bytes(items@) =~= Self::spec_arg_bytes(args@));
            }
            Self { items }
        }

        /// Spec byte-sequence projection of a validated [`CommandArg`] sequence.
        pub open spec fn spec_arg_bytes(args: Seq<CommandArg>) -> Seq<Seq<u8>> {
            args.map_values(|arg: CommandArg| arg@)
        }

        /// Spec canonical ordered byte sequence assembled by [`Self::from_verified_provider_parts`]:
        /// `prefix + schema_flag? + model? + [prompt] + extra`.
        pub(crate) open spec fn spec_provider_parts_bytes(
            prefix: Seq<CommandArg>,
            schema_flag: Option<(crate::provider::BuiltInOption, CommandArg)>,
            model: Option<CommandArg>,
            prompt: CommandArg,
            extra: Seq<CommandArg>,
        ) -> Seq<Seq<u8>> {
            let schema_seq = match schema_flag {
                Some((flag, schema)) => vstd::prelude::seq![flag.spec_wire_bytes(), schema@],
                None => Seq::empty(),
            };
            let model_seq = match model {
                Some(model_arg) => vstd::prelude::seq![
                    crate::provider::BuiltInOption::Model.spec_wire_bytes(),
                    model_arg@,
                ],
                None => Seq::empty(),
            };
            Self::spec_arg_bytes(prefix)
                + schema_seq
                + model_seq
                + vstd::prelude::seq![prompt@]
                + Self::spec_arg_bytes(extra)
        }

        fn append_cloned_args(
            mut items: Vec<CommandArg>,
            src: &[CommandArg],
        ) -> (out: Vec<CommandArg>)
            ensures
                out@.len() == items@.len() + src@.len(),
                Self::spec_arg_bytes(out@)
                    == Self::spec_arg_bytes(items@) + Self::spec_arg_bytes(src@),
        {
            #[cfg(verus_keep_ghost)]
            let ghost base = items@;
            let mut idx: usize = 0;
            while idx < src.len()
                invariant
                    0 <= idx <= src@.len(),
                    items@.len() == base.len() + idx,
                    Self::spec_arg_bytes(items@)
                        == Self::spec_arg_bytes(base)
                            + Self::spec_arg_bytes(src@.take(idx as int)),
                decreases src@.len() - idx,
            {
                #[cfg(verus_keep_ghost)]
                let ghost prev_items = items@;
                let cloned = CommandArg { inner: src[idx].as_str().to_owned() };
                items.push(cloned);
                proof {
                    let target = Self::spec_arg_bytes(base)
                        + Self::spec_arg_bytes(src@.take((idx + 1) as int));
                    assert(items@.len() == target.len());
                    assert forall|k: int| 0 <= k < target.len() implies
                        Self::spec_arg_bytes(items@)[k] == (#[trigger] target[k]) by {
                        if k < prev_items.len() {
                            assert(items@[k] == prev_items[k]);
                            if k < base.len() {
                                assert(Self::spec_arg_bytes(prev_items)[k] == base[k]@);
                            } else {
                                let offset = k - base.len();
                                assert(Self::spec_arg_bytes(prev_items)[k]
                                    == src@.take(idx as int)[offset]@);
                            }
                        } else {
                            assert(items@[k]@ == src@[idx as int]@);
                        }
                    };
                    assert(Self::spec_arg_bytes(items@) =~= target);
                }
                idx += 1;
            }
            proof {
                assert(src@.take(src@.len() as int) =~= src@);
            }
            items
        }

        /// Assemble provider CLI arguments inside Verus while preserving every
        /// [`CommandArg`] NUL-freedom invariant, the exact argument order, and
        /// the [`MAX_COMMAND_ARGS`] bound.
        #[expect(
            clippy::single_match,
            reason = "explicit match avoids invalid if-let mutations under Verus mutation testing"
        )]
        fn from_verified_provider_parts(
            prefix: &[CommandArg],
            schema_flag: Option<(crate::provider::BuiltInOption, CommandArg)>,
            model: Option<CommandArg>,
            prompt: CommandArg,
            extra: &[CommandArg],
        ) -> (out: Self)
            requires
                prefix@.len() + 5 + extra@.len() <= MAX_COMMAND_ARGS,
            ensures
                out@.len() <= MAX_COMMAND_ARGS,
                Self::spec_arg_bytes(out@)
                    == Self::spec_provider_parts_bytes(
                        prefix@,
                        schema_flag,
                        model,
                        prompt,
                        extra@,
                    ),
        {
            #[cfg(verus_keep_ghost)]
            let ghost schema_seq = match &schema_flag {
                Some((flag, schema)) => vstd::prelude::seq![flag.spec_wire_bytes(), schema@],
                None => Seq::empty(),
            };
            #[cfg(verus_keep_ghost)]
            let ghost model_seq = match &model {
                Some(model_arg) => vstd::prelude::seq![
                    crate::provider::BuiltInOption::Model.spec_wire_bytes(),
                    model_arg@,
                ],
                None => Seq::empty(),
            };
            #[cfg(verus_keep_ghost)]
            let ghost prompt_bytes = prompt@;

            let mut items: Vec<CommandArg> = Self::append_cloned_args(Vec::new(), prefix);
            proof {
                assert(Self::spec_arg_bytes(items@) =~= Self::spec_arg_bytes(prefix@));
            }
            match schema_flag {
                Some((flag, schema)) => {
                    items.push(CommandArg::from_built_in_option(flag));
                    items.push(schema);
                }
                None => {}
            }
            #[cfg(verus_keep_ghost)]
            let ghost after_schema = items@;
            proof {
                assert(
                    Self::spec_arg_bytes(after_schema)
                        =~= Self::spec_arg_bytes(prefix@) + schema_seq
                );
            }
            match model {
                Some(model_arg) => {
                    items.push(CommandArg::from_built_in_option(
                        crate::provider::BuiltInOption::Model,
                    ));
                    items.push(model_arg);
                }
                None => {}
            }
            items.push(prompt);
            #[cfg(verus_keep_ghost)]
            let ghost before_extra = items@;
            proof {
                assert(
                    Self::spec_arg_bytes(before_extra)
                        =~= Self::spec_arg_bytes(prefix@)
                            + schema_seq
                            + model_seq
                            + vstd::prelude::seq![prompt_bytes]
                );
            }
            let items = Self::append_cloned_args(items, extra);
            proof {
                assert(
                    Self::spec_arg_bytes(items@)
                        =~= Self::spec_provider_parts_bytes(
                            prefix@,
                            schema_flag,
                            model,
                            prompt,
                            extra@,
                        )
                );
            }
            Self { items }
        }

        /// Spec byte-sequence projection of validated [`crate::provider::CliArg`] entries.
        pub(crate) open spec fn spec_cli_arg_bytes(
            args: Seq<crate::provider::CliArg>,
        ) -> Seq<Seq<u8>> {
            args.map_values(|arg: crate::provider::CliArg| arg@)
        }

        /// Spec canonical ordered byte sequence assembled from typed provider inputs:
        /// `prefix + schema_flag? + model? + [prompt] + extra`.
        pub(crate) open spec fn spec_provider_inputs_bytes(
            prefix: Seq<CommandArg>,
            schema_flag: Option<(crate::provider::BuiltInOption, CommandArg)>,
            model: Option<&symbiote_provider_contract::ModelName>,
            prompt: CommandArg,
            extra: Seq<crate::provider::CliArg>,
        ) -> Seq<Seq<u8>> {
            let schema_seq = match schema_flag {
                Some((flag, schema)) => vstd::prelude::seq![flag.spec_wire_bytes(), schema@],
                None => Seq::empty(),
            };
            let model_seq = match model {
                Some(model_name) => vstd::prelude::seq![
                    crate::provider::BuiltInOption::Model.spec_wire_bytes(),
                    model_name@,
                ],
                None => Seq::empty(),
            };
            Self::spec_arg_bytes(prefix)
                + schema_seq
                + model_seq
                + vstd::prelude::seq![prompt@]
                + Self::spec_cli_arg_bytes(extra)
        }

        fn convert_extra_cli_args(
            extra: &[crate::provider::CliArg],
        ) -> (out: Vec<CommandArg>)
            ensures
                out@.len() == extra@.len(),
                Self::spec_arg_bytes(out@) == Self::spec_cli_arg_bytes(extra@),
        {
            let mut out: Vec<CommandArg> = Vec::with_capacity(extra.len());
            let mut idx: usize = 0;
            while idx < extra.len()
                invariant
                    0 <= idx <= extra@.len(),
                    out@.len() == idx,
                    forall|k: int|
                        0 <= k < idx ==> (#[trigger] out@[k])@ == extra@[k]@,
                decreases extra@.len() - idx,
            {
                out.push(CommandArg::from_cli_arg(&extra[idx]));
                idx += 1;
            }
            proof {
                assert(Self::spec_arg_bytes(out@) =~= Self::spec_cli_arg_bytes(extra@));
            }
            out
        }

        #[expect(
            clippy::manual_map,
            reason = "explicit match avoids closure overhead inside Verus"
        )]
        fn from_verified_provider_inputs(
            prefix: &[CommandArg],
            schema_flag: Option<(crate::provider::BuiltInOption, CommandArg)>,
            model: Option<&symbiote_provider_contract::ModelName>,
            prompt: CommandArg,
            extra: &crate::provider::ExtraCliArgs,
        ) -> (out: Self)
            requires
                prefix@.len() + 5 + crate::provider::MAX_EXTRA_CLI_ARGS <= MAX_COMMAND_ARGS,
            ensures
                out@.len() <= MAX_COMMAND_ARGS,
                Self::spec_arg_bytes(out@)
                    == Self::spec_provider_inputs_bytes(
                        prefix@,
                        schema_flag,
                        model,
                        prompt,
                        extra@,
                    ),
        {
            let extra_slice = extra.as_slice();
            let extra_args = Self::convert_extra_cli_args(extra_slice);
            let model_arg = match model {
                Some(model_name) => Some(CommandArg::from_model_name(model_name)),
                None => None,
            };
            let out = Self::from_verified_provider_parts(
                prefix,
                schema_flag,
                model_arg,
                prompt,
                extra_args.as_slice(),
            );
            proof {
                assert(
                    Self::spec_arg_bytes(out@)
                        =~= Self::spec_provider_inputs_bytes(
                            prefix@,
                            schema_flag,
                            model,
                            prompt,
                            extra@,
                        )
                );
            }
            out
        }

        /// Borrow the underlying validated [`CommandArg`] slice.
        #[inline]
        #[must_use]
        pub fn as_slice(&self) -> (out: &[CommandArg])
            ensures
                out@ == self@,
                out@.len() <= MAX_COMMAND_ARGS,
        {
            proof {
                use_type_invariant(self);
            }
            self.items.as_slice()
        }
    }
}

impl Clone for CommandArgs {
    #[inline]
    fn clone(&self) -> Self {
        Self { items: self.items.clone() }
    }
}

impl Default for CommandArgs {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

impl CommandArgs {
    fn try_from_raw_slice(args: &[String]) -> Result<Self, CommandArgsError> {
        Self::try_from_raw_slice_verified(args).map_err(|err| match err {
            CommandArgsRawError::TooMany(actual) => CommandArgsError(format!(
                "command argument count {actual} exceeds maximum {MAX_COMMAND_ARGS}"
            )),
            CommandArgsRawError::TooLong { index, actual } => CommandArgsError(format!(
                "command argument {} byte length {actual} exceeds maximum {MAX_COMMAND_ARG_BYTES}",
                index + 1
            )),
            CommandArgsRawError::EmbeddedNul { index } => {
                CommandArgsError(format!("command argument {} contains a NUL byte", index + 1))
            }
        })
    }

    /// Validate `args` against [`MAX_COMMAND_ARGS`], [`MAX_COMMAND_ARG_BYTES`]
    /// (`131_071` UTF-8 bytes per argument), and NUL-byte freedom and construct
    /// [`CommandArgs`].
    ///
    /// # Errors
    ///
    /// Returns [`CommandArgsError`] if `args.len() > MAX_COMMAND_ARGS`, if any
    /// argument exceeds [`MAX_COMMAND_ARG_BYTES`] UTF-8 bytes, or if any argument
    /// contains a NUL (`\0`) byte, without echoing argument contents.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "public owned Vec API delegates directly to Verus-verified slice validation"
    )]
    pub fn try_new(args: Vec<String>) -> Result<Self, CommandArgsError> {
        Self::try_from_raw_slice(&args)
    }

    /// Validate that every element in the compile-time-bounded array fits within
    /// [`MAX_COMMAND_ARG_BYTES`] (`131_071` UTF-8 bytes) and is free of embedded
    /// NUL (`\0`) bytes and construct [`CommandArgs`].
    ///
    /// # Errors
    ///
    /// Returns [`CommandArgsError`] if any argument exceeds
    /// [`MAX_COMMAND_ARG_BYTES`] UTF-8 bytes or contains a NUL (`\0`) byte,
    /// without echoing argument contents.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "owned fixed-array API delegates to Verus-verified slice validation"
    )]
    pub fn from_array<const N: usize>(args: [String; N]) -> Result<Self, CommandArgsError> {
        const {
            assert!(N <= MAX_COMMAND_ARGS, "command arguments must fit within MAX_COMMAND_ARGS");
        }
        Self::try_from_raw_slice(&args)
    }

    /// Construct [`CommandArgs`] infallibly from validated NUL-free provider prefix
    /// flags, an optional schema flag pair, an optional validated model, the
    /// validated prompt argument, and bounded [`crate::provider::ExtraCliArgs`].
    ///
    /// The extra arguments come last. An option among them that takes a value can then take
    /// nothing that Symbiote passes.
    ///
    /// The maximum argument count is verified at compile time against [`MAX_COMMAND_ARGS`].
    #[must_use]
    pub(crate) fn from_provider_parts<const PREFIX: usize>(
        prefix: &[CommandArg; PREFIX],
        schema_flag: Option<(crate::provider::BuiltInOption, CommandArg)>,
        model: Option<&symbiote_provider_contract::ModelName>,
        prompt: CommandArg,
        extra: &crate::provider::ExtraCliArgs,
    ) -> Self {
        const {
            assert!(
                PREFIX + 5 + crate::provider::MAX_EXTRA_CLI_ARGS <= MAX_COMMAND_ARGS,
                "provider command arguments must fit within MAX_COMMAND_ARGS"
            );
        }
        Self::from_verified_provider_inputs(prefix, schema_flag, model, prompt, extra)
    }
}

impl Deref for CommandArgs {
    type Target = [CommandArg];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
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
        let validated = ValidCommandArgs::deserialize(deserializer)?;
        Self::try_new(validated.into_inner()).map_err(serde::de::Error::custom)
    }
}

impl schemars::JsonSchema for CommandArgs {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("CommandArgs")
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("symbiote_adapter_cli::CommandArgs")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let mut schema = ValidCommandArgs::json_schema(generator);
        let item_schema = CommandArg::json_schema(generator);
        schema.insert(
            "description".to_owned(),
            serde_json::Value::String(
                "Bounded list of NUL-free CLI arguments. Item JSON Schema maxLength counts Unicode characters, and deserialization additionally enforces at most 131,071 UTF-8 bytes per argument."
                    .to_owned(),
            ),
        );
        schema.insert("items".to_owned(), item_schema.into());
        schema
    }
}

#[verin::domain(bytes(0..=4_194_304))]
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct ValidCommandStdin(String);

impl fmt::Debug for ValidCommandStdin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ValidCommandStdin(<redacted {} bytes>)", self.as_str().len())
    }
}

/// Typed error returned when constructing [`CommandStdin`] fails validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct CommandStdinError(String);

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

verin::verus! {
    /// Child-process exit status code (`0..=255`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct ExitCode(u8);
}

impl serde::Serialize for ExitCode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for ExitCode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        u8::deserialize(deserializer).map(Self)
    }
}

impl schemars::JsonSchema for ExitCode {
    fn inline_schema() -> bool {
        u8::inline_schema()
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        u8::schema_name()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        u8::schema_id()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        u8::json_schema(generator)
    }
}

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
}

verin::verus! {
    impl ExitCode {
        /// Spec accessor for the underlying `u8` exit code (`0..=255`).
        pub closed spec fn spec_value(self) -> u8 {
            self.0
        }

        /// Return the underlying `u8` exit code value.
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self.spec_value(),
        {
            self.0
        }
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
#[error("non-zero exit code must be in 1..=255")]
pub struct ZeroExitCodeError;

verin::verus! {
    /// Non-zero child-process exit status code (`1..=255`).
    ///
    /// Backed by [`core::num::NonZeroU8`] so `0` is unrepresentable in layout and
    /// `Option<NonZeroExitCode>` has niche-optimized 1-byte size.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct NonZeroExitCode(core::num::NonZeroU8);
}

impl serde::Serialize for NonZeroExitCode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for NonZeroExitCode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        core::num::NonZeroU8::deserialize(deserializer).map(Self)
    }
}

impl schemars::JsonSchema for NonZeroExitCode {
    fn inline_schema() -> bool {
        core::num::NonZeroU8::inline_schema()
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        core::num::NonZeroU8::schema_name()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        core::num::NonZeroU8::schema_id()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        core::num::NonZeroU8::json_schema(generator)
    }
}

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

    /// Return the underlying [`core::num::NonZeroU8`] value.
    #[inline]
    #[must_use]
    pub const fn as_non_zero(self) -> core::num::NonZeroU8 {
        self.0
    }
}

verin::verus! {
    impl NonZeroExitCode {
        /// Spec accessor for the underlying non-zero `u8` exit code (`1..=255`).
        pub closed spec fn spec_value(self) -> u8 {
            self.0.get()
        }

        /// Return the underlying non-zero `u8` exit code value (`1..=255`).
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self.spec_value(),
                1 <= out && out <= 255,
        {
            self.0.get()
        }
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

verin::verus! {
    /// Explicit child-process termination outcome separating normal exit codes from signal termination.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum ProcessExit {
        /// Process exited normally with a bounded [`ExitCode`] (`0..=255`).
        Exited(ExitCode),
        /// Process was terminated by an OS signal and produced no exit code.
        Signaled,
    }
}

impl ProcessExit {
    /// Normal zero-status completion (`ProcessExit::Exited(ExitCode::SUCCESS)`).
    pub const SUCCESS: Self = Self::Exited(ExitCode::SUCCESS);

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

verin::verus! {
    impl ProcessExit {
        /// Spec predicate for [`Self::is_success`].
        pub open spec fn spec_is_success(self) -> bool {
            match self {
                ProcessExit::Exited(code) => code.spec_value() == 0,
                ProcessExit::Signaled => false,
            }
        }

        /// Return `true` if and only if the process exited cleanly with status `0`.
        #[inline]
        #[must_use]
        pub const fn is_success(self) -> (out: bool)
            ensures
                out == self.spec_is_success(),
        {
            match self {
                Self::Exited(code) => code.as_u8() == 0,
                Self::Signaled => false,
            }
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

#[cfg(test)]
#[path = "../../tests/unit/runner_types.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/runner_types.rs"]
mod proptests;
