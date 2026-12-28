//! Bounded `verin` domain types and closed sets for `symbiote-babl`.

use alloc::string::String;
use core::fmt;
use core::num::NonZeroU8;

use thiserror::Error;
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, int, nat, old, seq};
#[cfg(verus_keep_ghost)]
use vstd::std_specs::iter::IteratorSpec as _;
#[cfg(verus_keep_ghost)]
use vstd::string::StringSliceAdditionalSpecFns as _;

/// Maximum number of distinct [`CrateName`] values linked to one signal.
pub const MAX_AFFECTED_CRATES: usize = 64;

/// Maximum number of distinct [`RequirementTag`] values linked to one signal.
pub const MAX_LINKED_TAGS: usize = 64;

/// Maximum number of distinct causal parent `EventId`s linked to one signal.
pub const MAX_CAUSAL_PARENTS: usize = 64;

/// Explicit wire format discriminator for `symbiote-babl` signal payloads (`1..=1`).
///
/// Backed by [`NonZeroU8`] so zero is unrepresentable in layout and
/// `Option<FormatVersion>` carries zero size overhead.
#[verin::domain(1..=1)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FormatVersion(NonZeroU8);

const _: () =
    assert!(core::mem::size_of::<Option<FormatVersion>>() == core::mem::size_of::<FormatVersion>());
const _: () = assert!(core::mem::size_of::<FormatVersion>() == core::mem::size_of::<u8>());

impl FormatVersion {
    /// Initial explicitly discriminated `symbiote-babl` wire format (`1`).
    pub const V1: Self = Self::const_new::<1>();

    /// Current wire format emitted on newly serialized signals (`1`).
    pub const CURRENT: Self = Self::V1;

    /// Decode a raw numeric format discriminator fail-closed.
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedFormatVersion`] when `raw` is not equal to `1`.
    pub fn decode_wire(raw: u8) -> Result<Self, UnsupportedFormatVersion> {
        if crate::proofs::check_format_version_wire(raw) {
            Ok(Self::V1)
        } else {
            Err(UnsupportedFormatVersion { found: raw })
        }
    }
}

/// Fail-closed error returned when a wire format discriminator is unsupported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("unsupported babl format_version `{found}`; expected `1`")]
pub struct UnsupportedFormatVersion {
    /// Unsupported numeric discriminator supplied by caller or wire input.
    pub found: u8,
}

/// Closed four-level engineering Work Stratum taxonomy (`L4` through `L1`).
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorkStratum {
    /// Governance: planning, prioritization, merge topology, authority order, and SDLC ratchets.
    #[verin(wire = "L4")]
    L4,
    /// Architecture and Boundaries: crate layering, injectable ports, supply-chain pins, and tooling.
    #[verin(wire = "L3")]
    L3,
    /// Contracts and Data Models: domain types, Verus laws, Gherkin specs, glossary, and oracles.
    #[verin(wire = "L2")]
    L2,
    /// Concrete Execution and Triage: local hygiene, tests, coverage/RTI gates, and tactical fixes.
    #[verin(wire = "L1")]
    L1,
}

/// Closed seven-state lifecycle classification of a `symbiote-babl` claim.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ClaimStatus {
    /// Raw machine-observed signal emitted by telemetry, verification, or exploration.
    #[verin(wire = "observed")]
    Observed,
    /// Synthesized failure class or cluster inferred from one or more observations.
    #[verin(wire = "inferred")]
    Inferred,
    /// Concrete guardrail, compaction, or preference change awaiting human ruling.
    #[verin(wire = "proposed")]
    Proposed,
    /// Claim ratified by explicit human ruling.
    #[verin(wire = "accepted")]
    Accepted,
    /// Active tension between competing preferences, packs, or disconfirming evidence.
    #[verin(wire = "contested")]
    Contested,
    /// Absorbing terminal state for a claim replaced by a stronger or newer ruling.
    #[verin(wire = "superseded")]
    Superseded,
    /// Absorbing terminal state for a claim declined by explicit human ruling.
    #[verin(wire = "rejected")]
    Rejected,
}

/// Closed five-layer Prevention and Maintenance-Cost Ladder (strongest to weakest).
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PreventionLayer {
    /// Strongest: make invalid states unrepresentable via Rust types and visibility.
    #[verin(wire = "type_shape")]
    TypeShape,
    /// Formal boundary proofs (`verin` + Verus / Lean invariants).
    #[verin(wire = "boundary_proof")]
    BoundaryProof,
    /// Deterministic static tools (Clippy, `cargo xtask verify`, `cargo deny`).
    #[verin(wire = "deterministic_tool")]
    DeterministicTool,
    /// Dynamic verification suites (unit, property, DST, coverage, mutation, backtests).
    #[verin(wire = "evaluation")]
    Evaluation,
    /// Weakest: residual prose preferences, skills, and human review checklists.
    #[verin(wire = "guidance")]
    Guidance,
}

/// Closed nine-variant taxonomy of signal producers feeding the causal signal log.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SignalSource {
    /// Deterministic Simulation Testing seed sweep (`cargo xtask dst`).
    #[verin(wire = "dst_sweep")]
    DstSweep,
    /// Deterministic Simulation Testing coverage measurement (`cargo xtask dst-cov`).
    #[verin(wire = "dst_cov")]
    DstCov,
    /// Diff-scoped Deterministic Simulation Testing mutation audit (`cargo xtask dst-mutants`).
    #[verin(wire = "dst_mutants")]
    DstMutants,
    /// Live `1x` soft-limit threshold crossing emitted by `SoftLimitObserver`.
    #[verin(wire = "soft_limit")]
    SoftLimit,
    /// Operational telemetry emitted during `sym` plan execution.
    #[verin(wire = "run_plan_telemetry")]
    RunPlanTelemetry,
    /// Deterministic static check failure (`cargo xtask verify`, Clippy, or docs lint).
    #[verin(wire = "static_verify")]
    StaticVerify,
    /// Read-only foreign pack or peer cross-review finding.
    #[verin(wire = "cross_review")]
    CrossReview,
    /// Spec-only clean-room rebuild drill finding.
    #[verin(wire = "clean_room_rebuild_drill")]
    CleanRoomRebuildDrill,
    /// Explicit human decision recorded by the repository owner.
    #[verin(wire = "human_ruling")]
    HumanRuling,
}

/// Closed six-state human decision verdict on a proposed, contested, or accepted claim.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HumanVerdict {
    /// Accept the claim as proposed.
    #[verin(wire = "accepted")]
    Accepted,
    /// Accept the claim with explicit modifications recorded in the rationale.
    #[verin(wire = "modified")]
    Modified,
    /// Mark the claim superseded by a newer or stronger claim or ruling.
    #[verin(wire = "superseded")]
    Superseded,
    /// Reject the claim permanently.
    #[verin(wire = "rejected")]
    Rejected,
    /// Mark the claim contested pending trade-off resolution or further evidence.
    #[verin(wire = "contested")]
    Contested,
    /// Defer decision while leaving the claim proposed.
    #[verin(wire = "deferred")]
    Deferred,
}

/// Validated 40-character lowercase hexadecimal Git SHA-1 commit OID.
#[verin::domain(normalize(trim_ascii), bytes(40), each_char(ascii_hexdigit_lower))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitSha1(String);

/// Validated 64-character lowercase hexadecimal Git SHA-256 commit OID.
#[verin::domain(normalize(trim_ascii), bytes(64), each_char(ascii_hexdigit_lower))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitSha256(String);

verin::verus! {
    /// Maximum number of distinct [`RuleId`] transitions recorded on one human ruling.
    pub const MAX_RULE_TRANSITIONS: usize = 64;

    /// Validated immutable Git object identifier (exact 40-hex SHA-1 or 64-hex SHA-256).
    ///
    /// Intermediate lengths (`41..=63`) and non-hex characters are unrepresentable by
    /// construction. Leading/trailing ASCII whitespace is trimmed and uppercase ASCII
    /// hex digits are normalized to lowercase during [`Self::try_new`].
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum GitOid {
        /// 40-character lowercase hexadecimal SHA-1 Git OID.
        Sha1(GitSha1),
        /// 64-character lowercase hexadecimal SHA-256 Git OID.
        Sha256(GitSha256),
    }

    impl GitOid {
        /// Borrow the canonical lowercase hexadecimal OID string.
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                match self {
                    GitOid::Sha1(s) => vstd::utf8::encode_utf8(out@) == s@
                        && vstd::utf8::encode_utf8(out@).len() == 40,
                    GitOid::Sha256(s) => vstd::utf8::encode_utf8(out@) == s@
                        && vstd::utf8::encode_utf8(out@).len() == 64,
                },
                vstd::utf8::encode_utf8(out@).len() == 40
                    || vstd::utf8::encode_utf8(out@).len() == 64,
        {
            match self {
                Self::Sha1(s) => s.as_str(),
                Self::Sha256(s) => s.as_str(),
            }
        }

        /// Return `true` when this OID is a 40-hex SHA-1 commit hash.
        #[must_use]
        pub const fn is_sha1(&self) -> (out: bool)
            ensures
                out <==> (*self is Sha1),
        {
            matches!(self, Self::Sha1(_))
        }

        /// Return `true` when this OID is a 64-hex SHA-256 commit hash.
        #[must_use]
        pub const fn is_sha256(&self) -> (out: bool)
            ensures
                out <==> (*self is Sha256),
        {
            matches!(self, Self::Sha256(_))
        }
    }
}

impl Clone for GitOid {
    #[inline]
    fn clone(&self) -> Self {
        match self {
            Self::Sha1(s) => Self::Sha1(s.clone()),
            Self::Sha256(s) => Self::Sha256(s.clone()),
        }
    }
}

/// Validation error returned when parsing a [`GitOid`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GitOidError {
    /// Length after ASCII trimming was neither 40 (SHA-1) nor 64 (SHA-256).
    #[error("Git OID must be 40 (SHA-1) or 64 (SHA-256) hex characters, got {len}")]
    InvalidLength {
        /// Trimmed byte length encountered.
        len: usize,
    },
    /// Input contained a non-hexadecimal character.
    #[error("Git OID must contain only ASCII hexadecimal characters")]
    InvalidHex,
}

impl GitOid {
    /// Construct a validated [`GitOid`] from a raw string, trimming outer ASCII
    /// whitespace and normalizing hexadecimal digits to lowercase.
    ///
    /// # Errors
    ///
    /// Returns [`GitOidError::InvalidLength`] if the trimmed length is neither 40
    /// nor 64, or [`GitOidError::InvalidHex`] if any byte is not ASCII hexadecimal.
    pub fn try_new(raw: impl AsRef<str>) -> Result<Self, GitOidError> {
        let trimmed = raw.as_ref().trim_ascii();
        let len = trimmed.len();
        if len != 40 && len != 64 {
            return Err(GitOidError::InvalidLength { len });
        }
        let lower = trimmed.to_ascii_lowercase();
        if len == 40 {
            GitSha1::try_new(lower).map(Self::Sha1).map_err(|_| GitOidError::InvalidHex)
        } else {
            GitSha256::try_new(lower).map(Self::Sha256).map_err(|_| GitOidError::InvalidHex)
        }
    }
}

impl core::str::FromStr for GitOid {
    type Err = GitOidError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s)
    }
}

impl fmt::Display for GitOid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl TryFrom<String> for GitOid {
    type Error = GitOidError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for GitOid {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for GitOid {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

/// Uppercase ASCII prefix of a Gherkin [`RequirementTag`] (`1..=32` bytes).
#[verin::domain(bytes(1..=32), each_char(ascii_uppercase))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequirementTagPrefix(String);

/// ASCII numeric suffix of a Gherkin [`RequirementTag`] (`1..=16` bytes).
#[verin::domain(bytes(1..=16), each_char(ascii_digit))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequirementTagDigits(String);

/// Validated Gherkin requirement tag in canonical `@PREFIX-NN` form.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequirementTag {
    /// Non-empty uppercase ASCII feature prefix (`A..=Z`, `1..=32` bytes).
    prefix: RequirementTagPrefix,
    /// Non-empty ASCII numeric scenario suffix (`0..=9`, `1..=16` bytes).
    digits: RequirementTagDigits,
}

/// Validation error returned when parsing a [`RequirementTag`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RequirementTagError {
    /// Tag lacked the leading `@` sigil.
    #[error("requirement tag must start with `@`")]
    MissingAtPrefix,
    /// Tag lacked the `-` separator between prefix and digits.
    #[error("requirement tag must contain `-` separating prefix and digits")]
    MissingSeparator,
    /// Prefix violated uppercase ASCII `1..=32` bounds.
    #[error("invalid requirement tag prefix: expected 1..=32 uppercase ASCII letters")]
    InvalidPrefix,
    /// Numeric suffix violated ASCII digit `1..=16` bounds.
    #[error("invalid requirement tag digits: expected 1..=16 ASCII digits")]
    InvalidDigits,
}

impl RequirementTag {
    /// Construct a [`RequirementTag`] from validated prefix and digit components.
    #[must_use]
    pub const fn from_parts(prefix: RequirementTagPrefix, digits: RequirementTagDigits) -> Self {
        Self { prefix, digits }
    }

    /// Borrow the validated uppercase ASCII prefix component.
    #[must_use]
    pub const fn prefix(&self) -> &RequirementTagPrefix {
        &self.prefix
    }

    /// Borrow the validated ASCII digit suffix component.
    #[must_use]
    pub const fn digits(&self) -> &RequirementTagDigits {
        &self.digits
    }

    /// Parse a canonical `@PREFIX-NN` requirement tag string (trimming outer ASCII whitespace).
    ///
    /// # Errors
    ///
    /// Returns a [`RequirementTagError`] if syntax or component bounds are violated.
    pub fn parse(raw: &str) -> Result<Self, RequirementTagError> {
        let trimmed = raw.trim_ascii();
        let body = trimmed.strip_prefix('@').ok_or(RequirementTagError::MissingAtPrefix)?;
        let (prefix_raw, digits_raw) =
            body.split_once('-').ok_or(RequirementTagError::MissingSeparator)?;
        let prefix = RequirementTagPrefix::try_new(String::from(prefix_raw))
            .map_err(|_| RequirementTagError::InvalidPrefix)?;
        let digits = RequirementTagDigits::try_new(String::from(digits_raw))
            .map_err(|_| RequirementTagError::InvalidDigits)?;
        Ok(Self::from_parts(prefix, digits))
    }
}

impl fmt::Display for RequirementTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "@{}-{}", self.prefix.as_str(), self.digits.as_str())
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for RequirementTag {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for RequirementTag {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Typed error returned when a [`CrateName`] does not begin with an ASCII lowercase letter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Error)]
#[error("crate name must begin with an ASCII lowercase letter")]
pub struct LeadingLowercaseError;

/// Pure `verin` predicate requiring values to begin with an ASCII lowercase letter (`a..=z`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LeadingLowercaseAscii;

impl verin::Predicate<str> for LeadingLowercaseAscii {
    type Error = LeadingLowercaseError;

    fn check(value: &str) -> Result<(), Self::Error> {
        if value.as_bytes().first().is_some_and(u8::is_ascii_lowercase) {
            Ok(())
        } else {
            Err(LeadingLowercaseError)
        }
    }
}

/// Normalized, bounded workspace crate package name (`1..=64` ASCII bytes).
///
/// Must start with an ASCII lowercase letter (`a..=z`) and contain only ASCII
/// lowercase letters, ASCII digits, `-`, or `_`.
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=64),
    each_char(ascii_lowercase | ascii_digit | '-' | '_'),
    predicate(LeadingLowercaseAscii),
    error_copy
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CrateName(String);

/// Bounded identifier for a preference, detector, or policy rule (`1..=128` ASCII bytes).
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=128),
    each_char(ascii_alphanumeric | '-' | '_' | '.' | ':' | '/')
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RuleId(String);

/// Bounded single-line human-readable summary of a signal or proposal (`1..=512` bytes).
///
/// Enforces `1..=512` printable ASCII bytes (`0x20..=0x7E`) with no leading or
/// trailing ASCII whitespace. Use [`Self::try_new`] for strict validation,
/// [`Self::try_from_lossy`] for fallible escaping, and
/// [`Self::from_lossy_with_fallback`] for total construction from untrusted output.
#[verin::domain(normalize(trim_ascii), bytes(1..=512), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SignalSummary(String);

verin::verus! {
    /// Maximum byte length of a validated [`SignalSummary`] (`512`).
    pub const MAX_SIGNAL_SUMMARY_BYTES: usize = 512;

    /// Spec predicate: `true` iff `ch` is a printable single-line ASCII character (`' '..='~'`).
    pub open spec fn spec_is_printable_ascii_char(ch: char) -> bool {
        0x20 <= ch as u32 && ch as u32 <= 0x7E
    }

    /// Spec predicate: `true` iff `ch` is a Unicode control character (`U+0000..=U+001F` or `U+007F..=U+009F`).
    pub open spec fn spec_is_unicode_control(ch: char) -> bool {
        let c = ch as u32;
        c <= 0x1F || (0x7F <= c && c <= 0x9F)
    }

    /// Spec predicate: `true` iff `ch` sanitizes to a single ASCII space (`' '` or Unicode control).
    pub open spec fn spec_is_blank_summary_char(ch: char) -> bool {
        ch == ' ' || spec_is_unicode_control(ch)
    }

    /// Spec predicate: `true` iff `chars` contains at least one non-blank character.
    pub open spec fn spec_has_non_blank_summary_char(chars: Seq<char>) -> bool {
        exists|i: int| 0 <= i < chars.len() && !spec_is_blank_summary_char(#[trigger] chars[i])
    }

    /// Spec predicate: `true` iff `chars` is a valid trimmed printable-ASCII [`SignalSummary`].
    pub open spec fn spec_valid_signal_summary_chars(chars: Seq<char>) -> bool {
        1 <= chars.len()
            && chars.len() <= MAX_SIGNAL_SUMMARY_BYTES
            && (forall|i: int|
                0 <= i < chars.len() ==> spec_is_printable_ascii_char(#[trigger] chars[i]))
            && chars[0] != ' '
            && chars[chars.len() - 1] != ' '
    }

    /// Lowercase ASCII hexadecimal digit (`'0'..='9'` or `'a'..='f'`) for a 4-bit nibble.
    pub open spec fn spec_lower_hex_digit(nibble: u32) -> char {
        if nibble < 10 {
            ('0' as u32 + nibble) as char
        } else {
            ('a' as u32 + (nibble - 10)) as char
        }
    }

    /// Exact hex-digit width (`2..=6`) of Rust's `\u{...}` escape for `code >= 0xA0`.
    pub open spec fn spec_unicode_escape_hex_digits(code: u32) -> nat {
        if code <= 0xFF {
            2
        } else if code <= 0xFFF {
            3
        } else if code <= 0xFFFF {
            4
        } else if code <= 0xF_FFFF {
            5
        } else {
            6
        }
    }

    /// Exact `count`-character MSB-first lowercase hexadecimal representation of `code`.
    pub open spec fn spec_hex_digits_seq(code: u32, count: nat) -> Seq<char>
        decreases count,
    {
        if count == 0 {
            Seq::empty()
        } else {
            spec_hex_digits_seq(code / 16, (count - 1) as nat)
                .push(spec_lower_hex_digit(code % 16))
        }
    }

    /// Exact printable-ASCII token sequence emitted for one Unicode scalar `ch`:
    /// - Unicode control characters -> `[' ']`
    /// - printable ASCII (`0x20..=0x7E`) -> `[ch]`
    /// - non-ASCII non-control (`>= 0xA0`) -> `['\\', 'u', '{'] + hex + ['}']` (`6..=10` chars)
    pub open spec fn spec_sanitize_summary_char(ch: char) -> Seq<char> {
        if spec_is_unicode_control(ch) {
            seq![' ']
        } else if spec_is_printable_ascii_char(ch) {
            seq![ch]
        } else {
            let code = ch as u32;
            let digits = spec_unicode_escape_hex_digits(code);
            seq!['\\', 'u', '{'] + spec_hex_digits_seq(code, digits) + seq!['}']
        }
    }

    /// Complete sanitized character stream for `input` with leading spaces skipped.
    pub open spec fn spec_sanitize_summary_stream(input: Seq<char>) -> Seq<char>
        decreases input.len(),
    {
        if input.len() == 0 {
            Seq::empty()
        } else {
            let prev = spec_sanitize_summary_stream(input.drop_last());
            let tok = spec_sanitize_summary_char(input.last());
            if prev.len() == 0 && tok == seq![' '] {
                prev
            } else {
                prev + tok
            }
        }
    }

    /// Strip trailing `' '` characters from `chars`.
    pub open spec fn spec_trim_trailing_spaces(chars: Seq<char>) -> Seq<char>
        decreases chars.len(),
    {
        if chars.len() == 0 {
            Seq::empty()
        } else if chars.last() == ' ' {
            spec_trim_trailing_spaces(chars.drop_last())
        } else {
            chars
        }
    }

    /// Spec predicate: `out` is the maximal `<= 512`-byte escaped prefix of `raw`
    /// with leading spaces skipped and trailing spaces trimmed, stopping only at
    /// end-of-input or before the first character whose sanitized token would
    /// exceed [`MAX_SIGNAL_SUMMARY_BYTES`].
    pub open spec fn spec_is_maximal_bounded_summary(raw: Seq<char>, out: Seq<char>) -> bool {
        out.len() <= MAX_SIGNAL_SUMMARY_BYTES
            && exists|k: int|
                0 <= k <= raw.len()
                    && (#[trigger] raw.take(k)).len() == k
                    && spec_sanitize_summary_stream(raw.take(k)).len()
                        <= MAX_SIGNAL_SUMMARY_BYTES
                    && out == spec_trim_trailing_spaces(
                        spec_sanitize_summary_stream(raw.take(k)),
                    )
                    && (k < raw.len() ==> (
                        spec_sanitize_summary_stream(raw.take(k)).len()
                            + spec_sanitize_summary_char(raw[k]).len()
                            > MAX_SIGNAL_SUMMARY_BYTES
                    ))
    }

    #[cfg(verus_keep_ghost)]
    proof fn lemma_hex_digits_printable_non_space(code: u32, count: nat)
        ensures
            spec_hex_digits_seq(code, count).len() == count,
            forall|i: int|
                0 <= i < spec_hex_digits_seq(code, count).len() ==> (
                    spec_is_printable_ascii_char(#[trigger] spec_hex_digits_seq(code, count)[i])
                        && spec_hex_digits_seq(code, count)[i] != ' '
                ),
        decreases count,
    {
        if count > 0 {
            lemma_hex_digits_printable_non_space(code / 16, (count - 1) as nat);
        }
    }

    #[cfg(verus_keep_ghost)]
    proof fn lemma_sanitize_summary_char_props(ch: char)
        ensures
            1 <= spec_sanitize_summary_char(ch).len()
                && spec_sanitize_summary_char(ch).len() <= 10,
            forall|i: int|
                0 <= i < spec_sanitize_summary_char(ch).len() ==> spec_is_printable_ascii_char(
                    #[trigger] spec_sanitize_summary_char(ch)[i],
                ),
            spec_is_blank_summary_char(ch) <==> (spec_sanitize_summary_char(ch) == seq![' ']),
            !spec_is_blank_summary_char(ch) ==> (
                spec_sanitize_summary_char(ch)[0] != ' '
                    && spec_sanitize_summary_char(ch).last() != ' '
            ),
    {
        if spec_is_unicode_control(ch) {
            assert(spec_sanitize_summary_char(ch) == seq![' ']);
        } else if spec_is_printable_ascii_char(ch) {
            if ch == ' ' {
                assert(spec_sanitize_summary_char(ch) =~= seq![' ']);
            } else {
                assert(spec_sanitize_summary_char(ch)[0] == ch);
                assert(seq![' '][0] == ' ');
                assert(spec_sanitize_summary_char(ch) != seq![' ']);
            }
        } else {
            let code = ch as u32;
            let digits = spec_unicode_escape_hex_digits(code);
            lemma_hex_digits_printable_non_space(code, digits);
            assert(spec_sanitize_summary_char(ch).len() == 4 + digits);
            assert(seq![' '].len() == 1);
            assert(spec_sanitize_summary_char(ch) != seq![' ']);
        }
    }

    #[cfg(verus_keep_ghost)]
    proof fn lemma_trim_trailing_spaces_props(chars: Seq<char>)
        requires
            forall|i: int|
                0 <= i < chars.len() ==> spec_is_printable_ascii_char(#[trigger] chars[i]),
            chars.len() > 0 ==> chars[0] != ' ',
        ensures
            spec_trim_trailing_spaces(chars).len() <= chars.len(),
            forall|i: int|
                0 <= i < spec_trim_trailing_spaces(chars).len() ==> spec_is_printable_ascii_char(
                    #[trigger] spec_trim_trailing_spaces(chars)[i],
                ),
            (spec_trim_trailing_spaces(chars).len() > 0) <==> (chars.len() > 0),
            spec_trim_trailing_spaces(chars).len() > 0 ==> (
                spec_trim_trailing_spaces(chars)[0] != ' '
                    && spec_trim_trailing_spaces(chars).last() != ' '
            ),
        decreases chars.len(),
    {
        if chars.len() > 0 && chars.last() == ' ' {
            assert(chars.drop_last().len() > 0);
            assert(chars.drop_last()[0] == chars[0]);
            lemma_trim_trailing_spaces_props(chars.drop_last());
        }
    }

    #[expect(
        clippy::manual_range_contains,
        reason = "Verus exec functions use explicit scalar comparisons instead of RangeInclusive::contains"
    )]
    fn is_unicode_control(ch: char) -> (out: bool)
        ensures
            out == spec_is_unicode_control(ch),
    {
        let c = ch as u32;
        c <= 0x1F || (0x7F <= c && c <= 0x9F)
    }

    fn unicode_escape_hex_digits(code: u32) -> (out: usize)
        ensures
            out == spec_unicode_escape_hex_digits(code),
            2 <= out && out <= 6,
    {
        if code <= 0xFF {
            2
        } else if code <= 0xFFF {
            3
        } else if code <= 0xFFFF {
            4
        } else if code <= 0xF_FFFF {
            5
        } else {
            6
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "nibble < 16 guarantees ('0' + nibble) and ('a' + nibble - 10) fit in u8 ASCII"
    )]
    fn lower_hex_digit(nibble: u32) -> (out: char)
        requires
            nibble < 16,
        ensures
            out == spec_lower_hex_digit(nibble),
            spec_is_printable_ascii_char(out),
            out != ' ',
    {
        if nibble < 10 {
            (b'0' + (nibble as u8)) as char
        } else {
            (b'a' + ((nibble - 10) as u8)) as char
        }
    }

    fn push_escaped_non_ascii(out: &mut String, ch: char)
        requires
            !spec_is_unicode_control(ch),
            !spec_is_printable_ascii_char(ch),
        ensures
            final(out)@ == old(out)@ + spec_sanitize_summary_char(ch),
    {
        let code = ch as u32;
        let d0 = lower_hex_digit(code % 16);
        let q1 = code / 16;
        let d1 = lower_hex_digit(q1 % 16);
        let q2 = q1 / 16;
        out.push('\\');
        out.push('u');
        out.push('{');
        if code <= 0xFF {
            out.push(d1);
            out.push(d0);
            proof {
                assert(spec_hex_digits_seq(q2, 0) =~= Seq::<char>::empty());
                assert(spec_hex_digits_seq(q1, 1) =~= seq![d1]);
                assert(spec_hex_digits_seq(code, 2) =~= seq![d1, d0]);
            }
        } else if code <= 0xFFF {
            let d2 = lower_hex_digit(q2 % 16);
            out.push(d2);
            out.push(d1);
            out.push(d0);
            proof {
                assert(spec_hex_digits_seq(q2 / 16, 0) =~= Seq::<char>::empty());
                assert(spec_hex_digits_seq(q2, 1) =~= seq![d2]);
                assert(spec_hex_digits_seq(q1, 2) =~= seq![d2, d1]);
                assert(spec_hex_digits_seq(code, 3) =~= seq![d2, d1, d0]);
            }
        } else if code <= 0xFFFF {
            let d2 = lower_hex_digit(q2 % 16);
            let q3 = q2 / 16;
            let d3 = lower_hex_digit(q3 % 16);
            out.push(d3);
            out.push(d2);
            out.push(d1);
            out.push(d0);
            proof {
                assert(spec_hex_digits_seq(q3 / 16, 0) =~= Seq::<char>::empty());
                assert(spec_hex_digits_seq(q3, 1) =~= seq![d3]);
                assert(spec_hex_digits_seq(q2, 2) =~= seq![d3, d2]);
                assert(spec_hex_digits_seq(q1, 3) =~= seq![d3, d2, d1]);
                assert(spec_hex_digits_seq(code, 4) =~= seq![d3, d2, d1, d0]);
            }
        } else if code <= 0xF_FFFF {
            let d2 = lower_hex_digit(q2 % 16);
            let q3 = q2 / 16;
            let d3 = lower_hex_digit(q3 % 16);
            let q4 = q3 / 16;
            let d4 = lower_hex_digit(q4 % 16);
            out.push(d4);
            out.push(d3);
            out.push(d2);
            out.push(d1);
            out.push(d0);
            proof {
                assert(spec_hex_digits_seq(q4 / 16, 0) =~= Seq::<char>::empty());
                assert(spec_hex_digits_seq(q4, 1) =~= seq![d4]);
                assert(spec_hex_digits_seq(q3, 2) =~= seq![d4, d3]);
                assert(spec_hex_digits_seq(q2, 3) =~= seq![d4, d3, d2]);
                assert(spec_hex_digits_seq(q1, 4) =~= seq![d4, d3, d2, d1]);
                assert(spec_hex_digits_seq(code, 5) =~= seq![d4, d3, d2, d1, d0]);
            }
        } else {
            let d2 = lower_hex_digit(q2 % 16);
            let q3 = q2 / 16;
            let d3 = lower_hex_digit(q3 % 16);
            let q4 = q3 / 16;
            let d4 = lower_hex_digit(q4 % 16);
            let q5 = q4 / 16;
            let d5 = lower_hex_digit(q5 % 16);
            out.push(d5);
            out.push(d4);
            out.push(d3);
            out.push(d2);
            out.push(d1);
            out.push(d0);
            proof {
                assert(spec_hex_digits_seq(q5 / 16, 0) =~= Seq::<char>::empty());
                assert(spec_hex_digits_seq(q5, 1) =~= seq![d5]);
                assert(spec_hex_digits_seq(q4, 2) =~= seq![d5, d4]);
                assert(spec_hex_digits_seq(q3, 3) =~= seq![d5, d4, d3]);
                assert(spec_hex_digits_seq(q2, 4) =~= seq![d5, d4, d3, d2]);
                assert(spec_hex_digits_seq(q1, 5) =~= seq![d5, d4, d3, d2, d1]);
                assert(spec_hex_digits_seq(code, 6) =~= seq![d5, d4, d3, d2, d1, d0]);
            }
        }
        out.push('}');
        proof {
            let digits = spec_unicode_escape_hex_digits(code);
            let expected = seq!['\\', 'u', '{'] + spec_hex_digits_seq(code, digits) + seq!['}'];
            assert(final(out)@ =~= old(out)@ + expected);
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Verus loop invariants and proof steps expand the sanitizer source line span"
    )]
    fn sanitize_to_bounded_string(raw: &str) -> (out: String)
        ensures
            out@.len() <= MAX_SIGNAL_SUMMARY_BYTES,
            forall|i: int|
                0 <= i < out@.len() ==> spec_is_printable_ascii_char(#[trigger] out@[i]),
            (out@.len() > 0) <==> spec_has_non_blank_summary_char(raw@),
            out@.len() > 0 ==> (out@[0] != ' ' && out@[out@.len() - 1] != ' '),
            spec_is_maximal_bounded_summary(raw@, out@),
    {
        let mut out = String::new();
        let mut len: usize = 0;
        let mut chars = raw.chars();
        #[cfg(verus_keep_ghost)]
        let ghost mut consumed: int = 0;

        loop
            invariant_except_break
                chars.remaining() == raw@.skip(consumed),
                chars.obeys_prophetic_iter_laws(),
            invariant
                0 <= consumed <= raw@.len(),
                len == out@.len(),
                len <= MAX_SIGNAL_SUMMARY_BYTES,
                out@ == spec_sanitize_summary_stream(raw@.take(consumed)),
                forall|i: int|
                    0 <= i < out@.len() ==> spec_is_printable_ascii_char(#[trigger] out@[i]),
                out@.len() > 0 ==> out@[0] != ' ',
                (out@.len() > 0) <==> spec_has_non_blank_summary_char(raw@.take(consumed)),
            ensures
                0 <= consumed <= raw@.len(),
                out@ == spec_sanitize_summary_stream(raw@.take(consumed)),
                (out@.len() > 0) <==> spec_has_non_blank_summary_char(raw@),
                consumed < raw@.len() ==> (
                    out@.len() + spec_sanitize_summary_char(raw@[consumed]).len()
                        > MAX_SIGNAL_SUMMARY_BYTES
                ),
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
                    proof {
                        assert(raw@[consumed] == ch);
                        assert(raw@.take(consumed + 1).drop_last() =~= raw@.take(consumed));
                        assert(raw@.take(consumed + 1).last() == ch);
                        lemma_sanitize_summary_char_props(ch);
                    }
                    if is_unicode_control(ch) || ch == ' ' {
                        if len == 0 {
                            proof {
                                consumed = consumed + 1;
                                assert(out@ =~= spec_sanitize_summary_stream(raw@.take(consumed)));
                                assert(!spec_has_non_blank_summary_char(raw@.take(consumed))) by {
                                    assert forall|j: int| 0 <= j < consumed implies
                                        spec_is_blank_summary_char(#[trigger] raw@.take(consumed)[j]) by {
                                        if j < consumed - 1 {
                                            assert(raw@.take(consumed)[j] == raw@.take(consumed - 1)[j]);
                                        }
                                    };
                                };
                            }
                        } else if len < MAX_SIGNAL_SUMMARY_BYTES {
                            out.push(' ');
                            len += 1;
                            proof {
                                consumed = consumed + 1;
                                assert(out@ =~= spec_sanitize_summary_stream(raw@.take(consumed)));
                                assert(spec_has_non_blank_summary_char(raw@.take(consumed))) by {
                                    let idx = choose|j: int|
                                        0 <= j < raw@.take(consumed - 1).len()
                                            && !spec_is_blank_summary_char(
                                                #[trigger] raw@.take(consumed - 1)[j],
                                            );
                                    assert(raw@.take(consumed)[idx] == raw@.take(consumed - 1)[idx]);
                                };
                            }
                        } else {
                            proof {
                                assert(spec_has_non_blank_summary_char(raw@)) by {
                                    let idx = choose|j: int|
                                        0 <= j < raw@.take(consumed).len()
                                            && !spec_is_blank_summary_char(
                                                #[trigger] raw@.take(consumed)[j],
                                            );
                                    assert(raw@[idx] == raw@.take(consumed)[idx]);
                                };
                            }
                            break;
                        }
                    } else if (ch as u32) <= 0x7E {
                        if len < MAX_SIGNAL_SUMMARY_BYTES {
                            out.push(ch);
                            len += 1;
                            proof {
                                consumed = consumed + 1;
                                assert(out@ =~= spec_sanitize_summary_stream(raw@.take(consumed)));
                                assert(spec_has_non_blank_summary_char(raw@.take(consumed))) by {
                                    assert(!spec_is_blank_summary_char(
                                        raw@.take(consumed)[consumed - 1],
                                    ));
                                };
                            }
                        } else {
                            proof {
                                assert(spec_has_non_blank_summary_char(raw@)) by {
                                    assert(!spec_is_blank_summary_char(raw@[consumed]));
                                };
                            }
                            break;
                        }
                    } else {
                        let esc_len = unicode_escape_hex_digits(ch as u32) + 4;
                        proof {
                            lemma_hex_digits_printable_non_space(
                                ch as u32,
                                spec_unicode_escape_hex_digits(ch as u32),
                            );
                            assert(spec_sanitize_summary_char(ch).len() == esc_len);
                        }
                        if len + esc_len <= MAX_SIGNAL_SUMMARY_BYTES {
                            push_escaped_non_ascii(&mut out, ch);
                            len += esc_len;
                            proof {
                                consumed = consumed + 1;
                                assert(out@ =~= spec_sanitize_summary_stream(raw@.take(consumed)));
                                assert(spec_has_non_blank_summary_char(raw@.take(consumed))) by {
                                    assert(!spec_is_blank_summary_char(
                                        raw@.take(consumed)[consumed - 1],
                                    ));
                                };
                            }
                        } else {
                            proof {
                                assert(spec_has_non_blank_summary_char(raw@)) by {
                                    assert(!spec_is_blank_summary_char(raw@[consumed]));
                                };
                            }
                            break;
                        }
                    }
                }
            }
        }

        #[cfg(verus_keep_ghost)]
        let ghost pre_trim = out@;

        proof {
            lemma_trim_trailing_spaces_props(pre_trim);
        }

        #[expect(
            clippy::while_let_loop,
            reason = "Verus loop invariants and ensures require explicit loop with match break"
        )]
        loop
            invariant
                out@.len() <= pre_trim.len(),
                pre_trim.len() <= MAX_SIGNAL_SUMMARY_BYTES,
                spec_trim_trailing_spaces(out@) == spec_trim_trailing_spaces(pre_trim),
                forall|i: int|
                    0 <= i < out@.len() ==> spec_is_printable_ascii_char(#[trigger] out@[i]),
                out@.len() > 0 ==> out@[0] != ' ',
                (out@.len() > 0) <==> (pre_trim.len() > 0),
            ensures
                out@ == spec_trim_trailing_spaces(pre_trim),
            decreases out@.len(),
        {
            match out.pop() {
                Some(ch) => {
                    if ch != ' ' {
                        out.push(ch);
                        proof {
                            assert(out@ =~= spec_trim_trailing_spaces(pre_trim));
                        }
                        break;
                    }
                    proof {
                        lemma_trim_trailing_spaces_props(out@);
                    }
                }
                None => {
                    proof {
                        assert(out@ =~= spec_trim_trailing_spaces(pre_trim));
                    }
                    break;
                }
            }
        }

        proof {
            assert(raw@.take(consumed).len() == consumed);
        }

        out
    }

    impl SignalSummary {
        /// Sanitize arbitrary text into a bounded single-line printable-ASCII
        /// [`SignalSummary`], returning `None` iff `raw` has no non-blank characters.
        ///
        /// Control characters become spaces and non-ASCII Unicode scalars escape
        /// to `\u{...}` before bounding to `512` bytes without splitting any
        /// escape sequence.
        #[must_use]
        pub fn try_from_lossy(raw: &str) -> (out: Option<Self>)
            ensures
                out is Some <==> spec_has_non_blank_summary_char(raw@),
                out matches Some(summary) ==> (
                    spec_valid_signal_summary_chars(summary.spec_chars())
                        && spec_is_maximal_bounded_summary(raw@, summary.spec_chars())
                ),
        {
            let cleaned = sanitize_to_bounded_string(raw);
            proof {
                vstd::utf8::is_ascii_chars_encode_utf8(cleaned@);
            }
            Self::try_new(cleaned).ok()
        }

        #[expect(
            clippy::unwrap_used,
            reason = "Verus statically proves \"empty summary\" satisfies SignalSummary invariants so try_new is Ok"
        )]
        fn empty_fallback() -> (out: Self)
            ensures
                spec_valid_signal_summary_chars(out.spec_chars()),
                out.spec_chars()
                    == seq!['e', 'm', 'p', 't', 'y', ' ', 's', 'u', 'm', 'm', 'a', 'r', 'y'],
        {
            let mut raw = String::new();
            raw.push('e');
            raw.push('m');
            raw.push('p');
            raw.push('t');
            raw.push('y');
            raw.push(' ');
            raw.push('s');
            raw.push('u');
            raw.push('m');
            raw.push('m');
            raw.push('a');
            raw.push('r');
            raw.push('y');
            proof {
                vstd::utf8::is_ascii_chars_encode_utf8(raw@);
            }
            Self::try_new(raw).unwrap()
        }

        /// Total constructor turning arbitrary untrusted output into a valid
        /// [`SignalSummary`] (`1..=512` printable ASCII bytes).
        ///
        /// Escapes control characters to spaces and non-ASCII scalars to `\u{...}`
        /// before bounding to `512` bytes without splitting escape sequences.
        /// Uses `fallback` when `raw` is blank, and `"empty summary"` when both
        /// are blank, so construction never fails.
        #[must_use]
        pub fn from_lossy_with_fallback(raw: &str, fallback: &str) -> (out: Self)
            ensures
                spec_valid_signal_summary_chars(out.spec_chars()),
                spec_has_non_blank_summary_char(raw@) ==> spec_is_maximal_bounded_summary(
                    raw@,
                    out.spec_chars(),
                ),
                (!spec_has_non_blank_summary_char(raw@)
                    && spec_has_non_blank_summary_char(fallback@))
                    ==> spec_is_maximal_bounded_summary(fallback@, out.spec_chars()),
                (!spec_has_non_blank_summary_char(raw@)
                    && !spec_has_non_blank_summary_char(fallback@))
                    ==> out.spec_chars()
                        == seq!['e', 'm', 'p', 't', 'y', ' ', 's', 'u', 'm', 'm', 'a', 'r', 'y'],
        {
            match Self::try_from_lossy(raw) {
                Some(summary) => summary,
                None => match Self::try_from_lossy(fallback) {
                    Some(summary) => summary,
                    None => Self::empty_fallback(),
                },
            }
        }
    }
}

/// Bounded non-empty UTF-8 rationale or trade-off context (`1..=4096` bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=4096))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RationaleText(String);

/// Bounded single-line mutation witness descriptor (`1..=256` printable bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=256), printable_line)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MutantSpec(String);

verin::verus! {
    impl WorkStratum {
        /// Spec rank of this Work Stratum (`L4 = 4` down to `L1 = 1`).
        pub open spec fn spec_rank(self) -> u8 {
            match self {
                Self::L4 => 4,
                Self::L3 => 3,
                Self::L2 => 2,
                Self::L1 => 1,
            }
        }

        /// Spec strict authority order (`self` higher than `other`).
        pub open spec fn spec_is_higher_than(self, other: Self) -> bool {
            self.spec_rank() > other.spec_rank()
        }

        /// Return the strictly ordered rank of this Work Stratum (`L4 = 4` down to `L1 = 1`).
        #[must_use]
        pub const fn rank(self) -> (res: u8)
            ensures
                res == self.spec_rank(),
                1 <= res && res <= 4,
                (res == 4) <==> (self == WorkStratum::L4),
                (res == 3) <==> (self == WorkStratum::L3),
                (res == 2) <==> (self == WorkStratum::L2),
                (res == 1) <==> (self == WorkStratum::L1),
        {
            match self {
                Self::L4 => 4,
                Self::L3 => 3,
                Self::L2 => 2,
                Self::L1 => 1,
            }
        }

        /// Return `true` iff `self` sits strictly higher in authority than `other`.
        #[must_use]
        pub const fn is_higher_than(self, other: Self) -> (res: bool)
            ensures
                res == self.spec_is_higher_than(other),
        {
            self.rank() > other.rank()
        }
    }

    impl ClaimStatus {
        /// Spec predicate identifying absorbing terminal lifecycle states.
        pub open spec fn spec_is_terminal(self) -> bool {
            matches!(self, Self::Superseded | Self::Rejected)
        }

        /// Spec predicate identifying raw machine observations.
        pub open spec fn spec_is_raw_observation(self) -> bool {
            matches!(self, Self::Observed)
        }

        /// Spec predicate identifying states requiring explicit human ruling.
        pub open spec fn spec_requires_human_ruling(self) -> bool {
            matches!(self, Self::Accepted | Self::Superseded | Self::Rejected)
        }

        /// Return `true` iff this lifecycle state is absorbing (`Superseded` or `Rejected`).
        #[must_use]
        pub const fn is_terminal(self) -> (res: bool)
            ensures
                res == self.spec_is_terminal(),
        {
            matches!(self, Self::Superseded | Self::Rejected)
        }

        /// Return `true` iff this state represents a raw machine observation (`Observed`).
        #[must_use]
        pub const fn is_raw_observation(self) -> (res: bool)
            ensures
                res == self.spec_is_raw_observation(),
        {
            matches!(self, Self::Observed)
        }

        /// Return `true` iff entering this state requires an explicit human ruling.
        #[must_use]
        pub const fn requires_human_ruling(self) -> (res: bool)
            ensures
                res == self.spec_requires_human_ruling(),
        {
            matches!(self, Self::Accepted | Self::Superseded | Self::Rejected)
        }

        /// Return `true` iff transitioning directly from `self` to `next` is permitted.
        #[must_use]
        pub const fn can_transition_to(self, next: Self) -> (res: bool)
            ensures
                res == crate::proofs::spec_claim_transition(self, next),
                self.spec_is_terminal() ==> !res,
                (self == ClaimStatus::Observed && next == ClaimStatus::Accepted) ==> !res,
                (self == next) ==> !res,
        {
            crate::proofs::verified_claim_transition(self, next)
        }
    }

    impl PreventionLayer {
        /// Spec strength rank of this prevention layer (`TypeShape = 5` down to `Guidance = 1`).
        pub open spec fn spec_strength_rank(self) -> u8 {
            match self {
                Self::TypeShape => 5,
                Self::BoundaryProof => 4,
                Self::DeterministicTool => 3,
                Self::Evaluation => 2,
                Self::Guidance => 1,
            }
        }

        /// Spec strict prevention order (`self` stronger than `other`).
        pub open spec fn spec_is_stronger_than(self, other: Self) -> bool {
            self.spec_strength_rank() > other.spec_strength_rank()
        }

        /// Spec non-regressing supersession preorder (`self` at least as strong as `older`).
        pub open spec fn spec_can_supersede(self, older: Self) -> bool {
            self.spec_strength_rank() >= older.spec_strength_rank()
        }

        /// Return the strictly ordered prevention strength (`TypeShape = 5` down to `Guidance = 1`).
        #[must_use]
        pub const fn strength_rank(self) -> (res: u8)
            ensures
                res == self.spec_strength_rank(),
                1 <= res && res <= 5,
                (res == 5) <==> (self == PreventionLayer::TypeShape),
                (res == 4) <==> (self == PreventionLayer::BoundaryProof),
                (res == 3) <==> (self == PreventionLayer::DeterministicTool),
                (res == 2) <==> (self == PreventionLayer::Evaluation),
                (res == 1) <==> (self == PreventionLayer::Guidance),
        {
            match self {
                Self::TypeShape => 5,
                Self::BoundaryProof => 4,
                Self::DeterministicTool => 3,
                Self::Evaluation => 2,
                Self::Guidance => 1,
            }
        }

        /// Return `true` iff `self` prevents defects strictly earlier than `other`.
        #[must_use]
        pub const fn is_stronger_than(self, other: Self) -> (res: bool)
            ensures
                res == self.spec_is_stronger_than(other),
        {
            self.strength_rank() > other.strength_rank()
        }

        /// Return `true` iff a proposal at `self` may supersede a guardrail at `older`
        /// without regressing downward along the prevention ladder.
        #[must_use]
        pub const fn can_supersede(self, older: Self) -> (res: bool)
            ensures
                res == self.spec_can_supersede(older),
        {
            crate::proofs::verified_layer_supersedes(self, older)
        }
    }

    impl SignalSource {
        /// Spec predicate identifying explicit human ruling producers.
        pub open spec fn spec_is_human(self) -> bool {
            matches!(self, Self::HumanRuling)
        }

        /// Spec predicate identifying automated producers.
        pub open spec fn spec_is_automated(self) -> bool {
            !self.spec_is_human()
        }

        /// Return `true` iff this producer represents an explicit human decision.
        #[must_use]
        pub const fn is_human(self) -> (res: bool)
            ensures
                res == self.spec_is_human(),
        {
            matches!(self, Self::HumanRuling)
        }

        /// Return `true` iff this producer is automated rather than human.
        #[must_use]
        pub const fn is_automated(self) -> (res: bool)
            ensures
                res == self.spec_is_automated(),
        {
            !self.is_human()
        }

        /// Return `true` iff `self` is permitted to emit a signal carrying `target`.
        #[must_use]
        pub const fn allows_status(self, target: ClaimStatus) -> (res: bool)
            ensures
                res == crate::proofs::spec_source_allows_status(self, target),
                (self.spec_is_automated() && target.spec_requires_human_ruling()) ==> !res,
        {
            crate::proofs::verified_source_allows_status(self, target)
        }
    }

    impl HumanVerdict {
        /// Spec mapping from `HumanVerdict` to its resulting `ClaimStatus`.
        pub open spec fn spec_resulting_claim_status(self) -> ClaimStatus {
            crate::proofs::spec_human_verdict_status(self)
        }

        /// Return the canonical [`ClaimStatus`] produced by this human ruling verdict.
        #[must_use]
        pub const fn resulting_claim_status(self) -> (res: ClaimStatus)
            ensures
                res == self.spec_resulting_claim_status(),
                (self == HumanVerdict::Accepted) ==> (res == ClaimStatus::Accepted),
                (self == HumanVerdict::Modified) ==> (res == ClaimStatus::Accepted),
                (self == HumanVerdict::Superseded) ==> (res == ClaimStatus::Superseded),
                (self == HumanVerdict::Rejected) ==> (res == ClaimStatus::Rejected),
                (self == HumanVerdict::Contested) ==> (res == ClaimStatus::Contested),
                (self == HumanVerdict::Deferred) ==> (res == ClaimStatus::Proposed),
        {
            crate::proofs::verified_human_verdict_status(self)
        }

        /// Return `true` iff this verdict decisively resolves the claim (`Accepted`, `Modified`, `Superseded`, or `Rejected`).
        #[must_use]
        pub const fn is_decisive(self) -> (res: bool)
            ensures
                res <==> (self == HumanVerdict::Accepted
                    || self == HumanVerdict::Modified
                    || self == HumanVerdict::Superseded
                    || self == HumanVerdict::Rejected),
        {
            matches!(self, Self::Accepted | Self::Modified | Self::Superseded | Self::Rejected)
        }
    }
}

#[cfg(feature = "proptest")]
impl proptest::arbitrary::Arbitrary for GitOid {
    type Parameters = ();
    type Strategy = proptest::strategy::BoxedStrategy<Self>;

    fn arbitrary_with((): Self::Parameters) -> Self::Strategy {
        use proptest::prelude::*;
        prop_oneof![
            any::<GitSha1>().prop_map(Self::Sha1),
            any::<GitSha256>().prop_map(Self::Sha256),
        ]
        .boxed()
    }
}

#[cfg(feature = "proptest")]
impl proptest::arbitrary::Arbitrary for RequirementTag {
    type Parameters = ();
    type Strategy = proptest::strategy::BoxedStrategy<Self>;

    fn arbitrary_with((): Self::Parameters) -> Self::Strategy {
        use proptest::prelude::*;
        (any::<RequirementTagPrefix>(), any::<RequirementTagDigits>())
            .prop_map(|(prefix, digits)| Self::from_parts(prefix, digits))
            .boxed()
    }
}
