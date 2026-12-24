//! Bounded token usage, micro-USD cost accounting, and tool-calling domain types.
//!
//! Models fine-grained provider token accounting (`TokenCount`, `TokenUsage`),
//! deterministic integer micro-USD cost estimation (`CostMicros`,
//! `MicrosPerMillionTokens`, `TokenPricing`), and validated tool definitions
//! and invocations (`ToolName`, `ToolDescription`, `ToolCallId`,
//! `ToolDefinition`, `ToolDefinitions`, `ToolCall`, `ToolCallDto`) with Verus
//! bounds and invariant proofs.

use core::fmt;
use core::ops::Deref;

use serde_json::Value;
use symbiote_provider_contract::{parse_strict_json_value, serde_json_error_summary};

#[cfg(verus_keep_ghost)]
use vstd::prelude::int;

verin::verus! {
    /// Maximum token count representable in a single [`TokenCount`] (`1_000_000_000`).
    pub const MAX_TOKEN_COUNT: u64 = 1_000_000_000;

    /// Maximum micro-USD cost representable in a single [`CostMicros`] (`1_000_000_000_000`, i.e., `$1,000,000`).
    pub const MAX_COST_MICROS: u64 = 1_000_000_000_000;

    /// Maximum price per million tokens in micro-USD (`1_000_000_000`, i.e., `$1,000 / 1M tokens`).
    pub const MAX_MICROS_PER_MILLION_TOKENS: u64 = 1_000_000_000;

    /// Maximum number of [`ToolDefinition`] entries permitted in [`ToolDefinitions`].
    pub const MAX_TOOL_DEFINITIONS: usize = 64;

    /// Tokens per pricing unit (`1_000_000`).
    const TOKENS_PER_MILLION: u64 = 1_000_000;

    /// Proof that worst-case `tokens * rate + (TOKENS_PER_MILLION - 1)` fits in `u64`
    /// without overflow and its ceiling quotient stays within [`MAX_COST_MICROS`].
    proof fn lemma_cost_product_within_u64_and_max_cost(tokens: u64, rate: u64)
        requires
            tokens <= MAX_TOKEN_COUNT,
            rate <= MAX_MICROS_PER_MILLION_TOKENS,
        ensures
            (tokens as int) * (rate as int) + ((TOKENS_PER_MILLION - 1) as int) <= u64::MAX as int,
            ((tokens as int) * (rate as int) + ((TOKENS_PER_MILLION - 1) as int))
                / (TOKENS_PER_MILLION as int) <= MAX_COST_MICROS as int,
    {
        assert((tokens as int) * (rate as int)
            <= (MAX_TOKEN_COUNT as int) * (MAX_MICROS_PER_MILLION_TOKENS as int)) by (nonlinear_arith)
            requires
                0 <= tokens <= MAX_TOKEN_COUNT,
                0 <= rate <= MAX_MICROS_PER_MILLION_TOKENS;
    }
}

/// Bounded non-negative token counter (`0..=1_000_000_000`).
#[verin::domain(0..=1_000_000_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TokenCount(u32);

const _: () = assert!(core::mem::size_of::<TokenCount>() == core::mem::size_of::<u32>());

impl TokenCount {
    /// Zero tokens (`0`).
    pub const ZERO: Self = Self::const_new::<0>();
}

impl Default for TokenCount {
    #[inline]
    fn default() -> Self {
        Self::ZERO
    }
}

verin::verus! {
    /// Specification of a token total clamped at [`MAX_TOKEN_COUNT`].
    pub open spec fn spec_saturated_tokens(total: int) -> int {
        if total <= MAX_TOKEN_COUNT {
            total
        } else {
            MAX_TOKEN_COUNT as int
        }
    }

    impl TokenCount {
        /// Return the underlying `u32` token count in `0..=MAX_TOKEN_COUNT`.
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                out <= MAX_TOKEN_COUNT,
        {
            *self.as_inner()
        }

        /// Return the underlying token count widened to `u64` (`0..=MAX_TOKEN_COUNT`).
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                out <= MAX_TOKEN_COUNT,
        {
            self.as_u32() as u64
        }

        /// Validate `raw` (`0..=MAX_TOKEN_COUNT`) and construct a [`TokenCount`].
        #[inline]
        #[must_use]
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Verus proves raw <= u32::MAX before narrowing to u32"
        )]
        pub fn try_from_u64(raw: u64) -> (out: Option<Self>)
            ensures
                (raw <= MAX_TOKEN_COUNT) <==> out is Some,
                out matches Some(count) ==> count@ == raw,
        {
            if raw > 4_294_967_295u64 {
                None
            } else {
                Self::try_new(raw as u32).ok()
            }
        }

        /// Construct a [`TokenCount`] by clamping `raw` at [`MAX_TOKEN_COUNT`].
        #[inline]
        #[must_use]
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Verus proves raw <= u32::MAX before narrowing to u32"
        )]
        pub fn saturating_from_u64(raw: u64) -> (out: Self)
            ensures
                out@ == if raw <= MAX_TOKEN_COUNT { raw as int } else { MAX_TOKEN_COUNT as int },
        {
            if raw > 4_294_967_295u64 {
                return Self::const_new::<1_000_000_000>();
            }
            match Self::try_new(raw as u32) {
                Ok(val) => val,
                Err(_) => Self::const_new::<1_000_000_000>(),
            }
        }

        /// Add `rhs` to `self`, clamping at [`MAX_TOKEN_COUNT`].
        #[inline]
        #[must_use]
        pub fn saturating_add(self, rhs: Self) -> (out: Self)
            ensures
                out@ == if self@ + rhs@ <= MAX_TOKEN_COUNT {
                    self@ + rhs@
                } else {
                    MAX_TOKEN_COUNT as int
                },
        {
            let sum = self.as_u64() + rhs.as_u64();
            Self::saturating_from_u64(sum)
        }
    }
}

verin::verus! {
    /// Typed error returned when constructing [`TokenUsage`] violates a cross-field invariant.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum TokenUsageError {
        /// Reported `cached_input_tokens` exceeded `input_tokens`.
        CachedExceedsInput {
            /// Reported cached input token count.
            cached: u64,
            /// Reported total input token count.
            input: u64,
        },
        /// Reported `reasoning_tokens` exceeded `output_tokens`.
        ReasoningExceedsOutput {
            /// Reported reasoning token count.
            reasoning: u64,
            /// Reported total output token count.
            output: u64,
        },
    }
}

impl fmt::Display for TokenUsageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CachedExceedsInput { cached, input } => {
                write!(f, "cached input tokens ({cached}) exceed total input tokens ({input})")
            }
            Self::ReasoningExceedsOutput { reasoning, output } => {
                write!(f, "reasoning tokens ({reasoning}) exceed total output tokens ({output})")
            }
        }
    }
}

impl core::error::Error for TokenUsageError {}

verin::verus! {
    /// Fine-grained, invariant-checked provider token usage summary.
    ///
    /// Guarantees `cached_input_tokens <= input_tokens` and
    /// `reasoning_tokens <= output_tokens` by construction across both
    /// `OpenResponses` and Gemini wire payloads.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct TokenUsage {
        input: TokenCount,
        cached_input: TokenCount,
        output: TokenCount,
        reasoning: TokenCount,
    }

    impl TokenUsage {
        /// Verus type invariant tying cached input and reasoning subsets to their totals.
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.cached_input@ <= self.input@
                && self.reasoning@ <= self.output@
        }

        /// Ghost view of total input tokens.
        pub closed spec fn spec_input(self) -> int {
            self.input@
        }

        /// Ghost view of cached input tokens.
        pub closed spec fn spec_cached_input(self) -> int {
            self.cached_input@
        }

        /// Ghost view of total output tokens.
        pub closed spec fn spec_output(self) -> int {
            self.output@
        }

        /// Ghost view of reasoning tokens.
        pub closed spec fn spec_reasoning(self) -> int {
            self.reasoning@
        }

        /// Zero token usage across all counters.
        #[inline]
        #[must_use]
        pub const fn zero() -> (out: Self)
            ensures
                out.spec_input() == 0,
                out.spec_cached_input() == 0,
                out.spec_output() == 0,
                out.spec_reasoning() == 0,
        {
            Self {
                input: TokenCount::const_new::<0>(),
                cached_input: TokenCount::const_new::<0>(),
                output: TokenCount::const_new::<0>(),
                reasoning: TokenCount::const_new::<0>(),
            }
        }

        /// Validate cross-field bounds and construct a [`TokenUsage`].
        ///
        /// # Errors
        ///
        /// Returns [`TokenUsageError::CachedExceedsInput`] if
        /// `cached_input_tokens > input_tokens`, or
        /// [`TokenUsageError::ReasoningExceedsOutput`] if
        /// `reasoning_tokens > output_tokens`.
        pub fn try_new(
            input_tokens: TokenCount,
            cached_input_tokens: TokenCount,
            output_tokens: TokenCount,
            reasoning_tokens: TokenCount,
        ) -> (out: Result<Self, TokenUsageError>)
            ensures
                match out {
                    Ok(valid) => {
                        cached_input_tokens@ <= input_tokens@
                            && reasoning_tokens@ <= output_tokens@
                            && valid.spec_input() == input_tokens@
                            && valid.spec_cached_input() == cached_input_tokens@
                            && valid.spec_output() == output_tokens@
                            && valid.spec_reasoning() == reasoning_tokens@
                    }
                    Err(TokenUsageError::CachedExceedsInput { .. }) => {
                        cached_input_tokens@ > input_tokens@
                    }
                    Err(TokenUsageError::ReasoningExceedsOutput { .. }) => {
                        cached_input_tokens@ <= input_tokens@
                            && reasoning_tokens@ > output_tokens@
                    }
                },
        {
            if cached_input_tokens.as_u64() > input_tokens.as_u64() {
                return Err(TokenUsageError::CachedExceedsInput {
                    cached: cached_input_tokens.as_u64(),
                    input: input_tokens.as_u64(),
                });
            }
            if reasoning_tokens.as_u64() > output_tokens.as_u64() {
                return Err(TokenUsageError::ReasoningExceedsOutput {
                    reasoning: reasoning_tokens.as_u64(),
                    output: output_tokens.as_u64(),
                });
            }
            Ok(Self {
                input: input_tokens,
                cached_input: cached_input_tokens,
                output: output_tokens,
                reasoning: reasoning_tokens,
            })
        }

        /// Return total input tokens (cached + uncached).
        #[inline]
        #[must_use]
        pub const fn input_tokens(self) -> (out: TokenCount)
            ensures
                out@ == self.spec_input(),
        {
            self.input
        }

        /// Return cached input tokens served from prompt cache.
        #[inline]
        #[must_use]
        pub const fn cached_input_tokens(self) -> (out: TokenCount)
            ensures
                out@ == self.spec_cached_input(),
                out@ <= self.spec_input(),
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            self.cached_input
        }

        /// Return uncached input tokens (`input_tokens - cached_input_tokens`).
        #[inline]
        #[must_use]
        pub fn uncached_input_tokens(self) -> (out: TokenCount)
            ensures
                out@ == self.spec_input() - self.spec_cached_input(),
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            TokenCount::saturating_from_u64(
                self.input.as_u64() - self.cached_input.as_u64(),
            )
        }

        /// Return total output tokens (including reasoning tokens).
        #[inline]
        #[must_use]
        pub const fn output_tokens(self) -> (out: TokenCount)
            ensures
                out@ == self.spec_output(),
        {
            self.output
        }

        /// Return reasoning or thought tokens accounted within `output_tokens`.
        #[inline]
        #[must_use]
        pub const fn reasoning_tokens(self) -> (out: TokenCount)
            ensures
                out@ == self.spec_reasoning(),
                out@ <= self.spec_output(),
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            self.reasoning
        }

        /// Return saturating total tokens (`input_tokens + output_tokens`).
        #[inline]
        #[must_use]
        pub fn total_tokens(self) -> (out: TokenCount)
            ensures
                out@ == if self.spec_input() + self.spec_output() <= MAX_TOKEN_COUNT {
                    self.spec_input() + self.spec_output()
                } else {
                    MAX_TOKEN_COUNT as int
                },
        {
            self.input.saturating_add(self.output)
        }

        /// Return deterministic integer prompt-cache hit ratio in permille (`0..=1_000`).
        ///
        /// Returns `0` when `input_tokens == 0`.
        #[inline]
        #[must_use]
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Verus proves cached <= input <= MAX_TOKEN_COUNT so (cached * 1_000) / input <= 1_000 fits losslessly in u16"
        )]
        pub fn cache_hit_permille(self) -> (out: u16)
            ensures
                out <= 1_000,
                self.spec_input() == 0 ==> out == 0,
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            let input = self.input.as_u64();
            if input == 0 {
                return 0;
            }
            let cached = self.cached_input.as_u64();
            proof {
                assert((cached as int) * 1_000 <= (input as int) * 1_000) by (nonlinear_arith)
                    requires
                        0 <= cached <= input;
                assert(((cached as int) * 1_000) / (input as int) <= 1_000) by (nonlinear_arith)
                    requires
                        input > 0,
                        (cached as int) * 1_000 <= (input as int) * 1_000;
            }
            ((cached * 1_000) / input) as u16
        }

        /// Accumulate `rhs` into `self` with saturating addition while preserving
        /// both subset invariants (`cached_input <= input` and `reasoning <= output`).
        ///
        /// Each counter stops at [`MAX_TOKEN_COUNT`] on its own. A counter at that maximum
        /// means "at least this many", so a value computed from it, such as the uncached
        /// input or the cache hit ratio, may then be wrong.
        #[must_use]
        pub fn saturating_add(self, rhs: Self) -> (out: Self)
            ensures
                out.spec_input() == spec_saturated_tokens(self.spec_input() + rhs.spec_input()),
                out.spec_cached_input()
                    == spec_saturated_tokens(self.spec_cached_input() + rhs.spec_cached_input()),
                out.spec_output() == spec_saturated_tokens(self.spec_output() + rhs.spec_output()),
                out.spec_reasoning()
                    == spec_saturated_tokens(self.spec_reasoning() + rhs.spec_reasoning()),
                out.spec_cached_input() <= out.spec_input(),
                out.spec_reasoning() <= out.spec_output(),
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
                vstd::prelude::use_type_invariant(&rhs);
            }
            Self {
                input: self.input.saturating_add(rhs.input),
                cached_input: self.cached_input.saturating_add(rhs.cached_input),
                output: self.output.saturating_add(rhs.output),
                reasoning: self.reasoning.saturating_add(rhs.reasoning),
            }
        }
    }
}

impl Default for TokenUsage {
    #[inline]
    fn default() -> Self {
        Self::zero()
    }
}

/// Bounded micro-USD monetary amount (`0..=1_000_000_000_000`, i.e., up to `$1,000,000`).
#[verin::domain(0..=1_000_000_000_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CostMicros(u64);

impl CostMicros {
    /// Zero micro-USD (`$0.000000`).
    pub const ZERO: Self = Self::const_new::<0>();
}

impl Default for CostMicros {
    #[inline]
    fn default() -> Self {
        Self::ZERO
    }
}

verin::verus! {
    impl CostMicros {
        /// Return the underlying `u64` micro-USD value in `0..=MAX_COST_MICROS`.
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                out <= MAX_COST_MICROS,
        {
            *self.as_inner()
        }

        /// Construct a [`CostMicros`] by clamping `raw` at [`MAX_COST_MICROS`].
        #[inline]
        #[must_use]
        pub fn saturating_from_u64(raw: u64) -> (out: Self)
            ensures
                out@ == if raw <= MAX_COST_MICROS { raw as int } else { MAX_COST_MICROS as int },
        {
            match Self::try_new(raw) {
                Ok(val) => val,
                Err(_) => Self::const_new::<MAX_COST_MICROS>(),
            }
        }

        /// Add `rhs` to `self`, clamping at [`MAX_COST_MICROS`].
        #[inline]
        #[must_use]
        pub fn saturating_add(self, rhs: Self) -> (out: Self)
            ensures
                out@ == if self@ + rhs@ <= MAX_COST_MICROS {
                    self@ + rhs@
                } else {
                    MAX_COST_MICROS as int
                },
        {
            let sum = self.as_u64() + rhs.as_u64();
            Self::saturating_from_u64(sum)
        }
    }
}

/// Bounded per-million-token pricing rate in micro-USD (`0..=1_000_000_000`).
///
/// For example, `$2.50 / 1M tokens` is `2_500_000`, and `$0.075 / 1M tokens` is `75_000`.
#[verin::domain(0..=1_000_000_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MicrosPerMillionTokens(u32);

const _: () =
    assert!(core::mem::size_of::<MicrosPerMillionTokens>() == core::mem::size_of::<u32>());

impl MicrosPerMillionTokens {
    /// Free tier rate (`0` micro-USD per million tokens).
    pub const ZERO: Self = Self::const_new::<0>();
}

impl Default for MicrosPerMillionTokens {
    #[inline]
    fn default() -> Self {
        Self::ZERO
    }
}

verin::verus! {
    impl MicrosPerMillionTokens {
        /// Return the underlying `u32` rate in `0..=MAX_MICROS_PER_MILLION_TOKENS`.
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                out <= MAX_MICROS_PER_MILLION_TOKENS,
        {
            *self.as_inner()
        }

        /// Return the underlying rate widened to `u64` (`0..=MAX_MICROS_PER_MILLION_TOKENS`).
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                out <= MAX_MICROS_PER_MILLION_TOKENS,
        {
            self.as_u32() as u64
        }
    }

    /// Specification of the micro-USD cost of `tokens`, rounded up to a whole micro-USD.
    pub open spec fn spec_component_cost(tokens: int, rate: MicrosPerMillionTokens) -> int {
        (tokens * rate@ + 999_999) / 1_000_000
    }

    fn component_cost_micros(tokens: TokenCount, rate: MicrosPerMillionTokens) -> (out: CostMicros)
        ensures
            out@ == spec_component_cost(tokens@ as int, rate),
            out@ <= MAX_COST_MICROS,
    {
        let t = tokens.as_u64();
        let r = rate.as_u64();
        proof {
            lemma_cost_product_within_u64_and_max_cost(t, r);
        }
        let numerator = (t * r) + (TOKENS_PER_MILLION - 1);
        CostMicros::saturating_from_u64(numerator / TOKENS_PER_MILLION)
    }

    /// Deterministic micro-USD pricing table separating uncached input, cached input,
    /// and output token rates.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct TokenPricing {
        /// Micro-USD per million uncached input tokens.
        pub input_micros_per_million: MicrosPerMillionTokens,
        /// Micro-USD per million cached input tokens.
        pub cached_input_micros_per_million: MicrosPerMillionTokens,
        /// Micro-USD per million output tokens (including reasoning tokens).
        pub output_micros_per_million: MicrosPerMillionTokens,
    }

    impl TokenPricing {
        /// Construct a [`TokenPricing`] table from uncached input, cached input, and output rates.
        #[inline]
        #[must_use]
        pub const fn new(
            input_micros_per_million: MicrosPerMillionTokens,
            cached_input_micros_per_million: MicrosPerMillionTokens,
            output_micros_per_million: MicrosPerMillionTokens,
        ) -> Self {
            Self {
                input_micros_per_million,
                cached_input_micros_per_million,
                output_micros_per_million,
            }
        }

        /// Specification of the cost of `usage` before it is clamped at [`MAX_COST_MICROS`].
        pub open spec fn spec_unclamped_cost(self, usage: TokenUsage) -> int {
            spec_component_cost(
                usage.spec_input() - usage.spec_cached_input(),
                self.input_micros_per_million,
            ) + spec_component_cost(
                usage.spec_cached_input(),
                self.cached_input_micros_per_million,
            ) + spec_component_cost(usage.spec_output(), self.output_micros_per_million)
        }

        /// Estimate deterministic ceiling micro-USD cost for `usage` using
        /// overflow-free integer arithmetic.
        ///
        /// The cost is the sum of the uncached input, cached input and output costs, each
        /// rounded up on its own. A larger sum stops at [`MAX_COST_MICROS`], so that value
        /// means "at least this much".
        #[must_use]
        pub fn estimate_cost(self, usage: TokenUsage) -> (out: CostMicros)
            ensures
                out@ == if self.spec_unclamped_cost(usage) <= MAX_COST_MICROS {
                    self.spec_unclamped_cost(usage)
                } else {
                    MAX_COST_MICROS as int
                },
                out@ <= MAX_COST_MICROS,
        {
            let uncached_cost =
                component_cost_micros(usage.uncached_input_tokens(), self.input_micros_per_million);
            let cached_cost = component_cost_micros(
                usage.cached_input_tokens(),
                self.cached_input_micros_per_million,
            );
            let output_cost =
                component_cost_micros(usage.output_tokens(), self.output_micros_per_million);
            uncached_cost.saturating_add(cached_cost).saturating_add(output_cost)
        }
    }

    /// Formal proof that when cached input pricing is at most uncached input pricing,
    /// shifting input tokens into cache never increases total raw micro-USD numerator.
    proof fn lemma_caching_never_increases_input_numerator(
        input: int,
        cached_low: int,
        cached_high: int,
        input_rate: int,
        cached_rate: int,
    )
        requires
            0 <= cached_low <= cached_high <= input,
            0 <= cached_rate <= input_rate,
        ensures
            (input - cached_high) * input_rate + cached_high * cached_rate
                <= (input - cached_low) * input_rate + cached_low * cached_rate,
    {
        assert(
            (input - cached_high) * input_rate + cached_high * cached_rate
                <= (input - cached_low) * input_rate + cached_low * cached_rate
        ) by (nonlinear_arith)
            requires
                cached_low <= cached_high,
                cached_rate <= input_rate;
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTokenPricing {
    #[serde(rename = "input_micros_per_million")]
    input: MicrosPerMillionTokens,
    #[serde(rename = "cached_input_micros_per_million")]
    cached_input: MicrosPerMillionTokens,
    #[serde(rename = "output_micros_per_million")]
    output: MicrosPerMillionTokens,
}

impl serde::Serialize for TokenPricing {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        RawTokenPricing {
            input: self.input_micros_per_million,
            cached_input: self.cached_input_micros_per_million,
            output: self.output_micros_per_million,
        }
        .serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for TokenPricing {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawTokenPricing::deserialize(deserializer)?;
        Ok(Self::new(raw.input, raw.cached_input, raw.output))
    }
}

/// Validated tool/function identifier (`1..=64` ASCII bytes from `[A-Za-z0-9_-]`).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=64),
    each_char(ascii_alphanumeric | '_' | '-')
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ToolName(String);

/// Validated human- and model-facing tool description (`1..=1_024` bytes after trim).
#[verin::domain(normalize(trim_ascii), bytes(1..=1_024))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ToolDescription(String);

/// Validated provider tool-call identifier (`1..=128` printable single-line bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=128), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ToolCallId(String);

/// Validated provider-agnostic tool declaration forwarded in `OpenResponses` and Gemini requests.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDefinition {
    /// Validated tool name (`[A-Za-z0-9_-]`, `1..=64` bytes).
    pub name: ToolName,
    /// Validated tool description (`1..=1_024` bytes).
    pub description: ToolDescription,
    /// JSON Schema object describing the tool's input parameters.
    pub parameters: Value,
    /// Whether to request provider-side strict JSON Schema enforcement where supported.
    #[serde(default)]
    pub strict: bool,
}

impl ToolDefinition {
    /// Construct a validated [`ToolDefinition`].
    #[must_use]
    pub const fn new(
        name: ToolName,
        description: ToolDescription,
        parameters: Value,
        strict: bool,
    ) -> Self {
        Self { name, description, parameters, strict }
    }
}

verin::verus! {
    /// Typed error returned when [`ToolDefinitions`] exceeds [`MAX_TOOL_DEFINITIONS`].
    #[derive(Debug, PartialEq, Eq)]
    pub struct ToolDefinitionsError {
        actual: usize,
        max: usize,
    }

    impl ToolDefinitionsError {
        /// Ghost view of the rejected tool definition count.
        pub closed spec fn spec_actual(&self) -> usize {
            self.actual
        }

        /// Ghost view of the maximum permitted tool definition count.
        pub closed spec fn spec_max(&self) -> usize {
            self.max
        }
    }

    fn validate_tool_definition_count(count: usize) -> (out: Result<(), ToolDefinitionsError>)
        ensures
            match out {
                Ok(()) => count <= MAX_TOOL_DEFINITIONS,
                Err(err) => {
                    count > MAX_TOOL_DEFINITIONS
                        && err.spec_actual() == count
                        && err.spec_max() == MAX_TOOL_DEFINITIONS
                }
            },
    {
        if count > MAX_TOOL_DEFINITIONS {
            return Err(ToolDefinitionsError {
                actual: count,
                max: MAX_TOOL_DEFINITIONS,
            });
        }
        Ok(())
    }
}

/// Bounded ordered list of validated [`ToolDefinition`] declarations (`0..=64`).
#[derive(Debug, PartialEq, Eq)]
pub struct ToolDefinitions {
    items: Vec<ToolDefinition>,
}

impl ToolDefinitions {
    /// Construct an empty [`ToolDefinitions`] list.
    #[inline]
    #[must_use]
    pub const fn empty() -> Self {
        Self { items: Vec::new() }
    }

    /// Validate `tools.len() <= MAX_TOOL_DEFINITIONS` and construct [`ToolDefinitions`].
    ///
    /// # Errors
    ///
    /// Returns [`ToolDefinitionsError`] if `tools.len() > MAX_TOOL_DEFINITIONS`.
    pub fn try_new(tools: Vec<ToolDefinition>) -> Result<Self, ToolDefinitionsError> {
        validate_tool_definition_count(tools.len())?;
        Ok(Self { items: tools })
    }

    /// Borrow the underlying [`ToolDefinition`] slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[ToolDefinition] {
        self.items.as_slice()
    }

    /// Return `true` when zero tool definitions are configured.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

impl Clone for ToolDefinitionsError {
    #[inline]
    fn clone(&self) -> Self {
        Self { actual: self.actual, max: self.max }
    }
}

impl fmt::Display for ToolDefinitionsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "tool definition count {} exceeds maximum {}", self.actual, self.max)
    }
}

impl core::error::Error for ToolDefinitionsError {}

impl Clone for ToolDefinitions {
    #[inline]
    fn clone(&self) -> Self {
        Self { items: self.items.clone() }
    }
}

impl Default for ToolDefinitions {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

impl Deref for ToolDefinitions {
    type Target = [ToolDefinition];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl serde::Serialize for ToolDefinitions {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.as_slice().serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for ToolDefinitions {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = Vec::<ToolDefinition>::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

/// External 1:1 wire DTO for a provider-emitted tool/function call.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCallDto {
    /// Raw provider call identifier.
    pub call_id: String,
    /// Raw provider tool/function name.
    pub name: String,
    /// Raw JSON-encoded object arguments payload.
    pub arguments: String,
}

/// Typed error returned when validating a [`ToolCallDto`] through the Anti-Corruption Layer fails.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ToolCallError {
    /// Tool call identifier failed [`ToolCallId`] validation.
    #[error("invalid tool call_id: {0}")]
    InvalidCallId(String),
    /// Tool name failed [`ToolName`] validation.
    #[error("invalid tool name: {0}")]
    InvalidToolName(String),
    /// Tool arguments string was malformed JSON or contained duplicate object keys.
    #[error("malformed tool arguments JSON: {0}")]
    MalformedArguments(String),
    /// Decoded tool arguments value was not a JSON object.
    #[error("tool call arguments must be a JSON object")]
    NonObjectArguments,
}

/// Validated domain representation of a provider-emitted tool invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    /// Validated provider tool-call identifier.
    pub call_id: ToolCallId,
    /// Validated tool name.
    pub name: ToolName,
    /// Strictly decoded JSON object arguments (zero duplicate keys).
    pub arguments: Value,
}

/// Validate a raw wire [`ToolCallDto`] fail-closed into a domain [`ToolCall`].
///
/// Enforces [`ToolCallId`] and [`ToolName`] domain bounds, parses `arguments`
/// strictly (rejecting duplicate JSON object keys), and requires the decoded
/// arguments value to be a JSON object.
///
/// # Errors
///
/// Returns [`ToolCallError`] whenever any identifier or arguments check fails.
pub fn parse_tool_call_dto(dto: &ToolCallDto) -> Result<ToolCall, ToolCallError> {
    let call_id = ToolCallId::try_new(dto.call_id.clone())
        .map_err(|err| ToolCallError::InvalidCallId(err.to_string()))?;
    let name = ToolName::try_new(dto.name.clone())
        .map_err(|err| ToolCallError::InvalidToolName(err.to_string()))?;
    let arguments = parse_strict_json_value(&dto.arguments)
        .map_err(|err| ToolCallError::MalformedArguments(serde_json_error_summary(&err)))?;
    if !arguments.is_object() {
        return Err(ToolCallError::NonObjectArguments);
    }
    Ok(ToolCall { call_id, name, arguments })
}

#[cfg(test)]
#[path = "../tests/unit/accounting.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/accounting.rs"]
mod proptests;
