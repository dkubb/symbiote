//! Bounded `verin` domain types, closed sets, and `PlanTask` records for `symbiote-plan`.

use alloc::borrow::ToOwned;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::{self, Display};
use core::num::NonZeroU8;
use core::str::FromStr;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use symbiote_kernel::{CapabilityId, is_safe_unicode_line_bytes};
#[cfg(verus_keep_ghost)]
use symbiote_kernel::{spec_bytes_safe_unicode_line, spec_chars_safe_unicode_line};
use symbiote_petri::GuardTag;

/// Maximum UTF-8 byte length permitted in a raw [`PlanYaml`] document (`1 MiB`).
pub const MAX_PLAN_YAML_BYTES: usize = 1_048_576;

/// Maximum number of `PlanTask` entries permitted in one [`PlanYaml`] document.
pub const MAX_PLAN_TASKS: usize = 1024;

/// Maximum number of `depends_on` entries permitted on one `PlanTask`.
pub const MAX_DEPENDS_PER_TASK: usize = 64;

/// Reserved `CapabilityId` assigned to synthetic `PlanStepKind::PlanFork` transitions.
pub const CAP_PLAN_FORK: CapabilityId = CapabilityId::const_new::<1>();

/// Reserved `CapabilityId` assigned to synthetic `PlanStepKind::PlanJoin` transitions.
pub const CAP_PLAN_JOIN: CapabilityId = CapabilityId::const_new::<2>();

/// First `CapabilityId` value assigned to compiled `PlanTask` transitions (`1001`).
pub const FIRST_TASK_CAPABILITY_ID: u16 = 1001;

/// Last `CapabilityId` value assignable to compiled `PlanTask` transitions (`2024`).
pub const LAST_TASK_CAPABILITY_ID: u16 = 2024;

/// First `CapabilityId` value assigned to compiled `PlanStepKind::Gate` transitions (`2025`).
pub const FIRST_GATE_CAPABILITY_ID: u16 = 2025;

/// Last `CapabilityId` value assignable to compiled `PlanStepKind::Gate` transitions (`3048`).
pub const LAST_GATE_CAPABILITY_ID: u16 = 3048;

/// First `CapabilityId` value assigned to synthetic `PlanStepKind::GatePass` transitions (`3049`).
pub const FIRST_GATE_PASS_CAPABILITY_ID: u16 = 3049;

/// Last `CapabilityId` value assignable to synthetic `PlanStepKind::GatePass` transitions (`4072`).
pub const LAST_GATE_PASS_CAPABILITY_ID: u16 = 4072;

/// `GuardTag` emitted by a work `Transition` when the provider claims completion (`1`).
pub const WORK_DONE_GUARD: GuardTag = GuardTag::const_new::<1>();

/// `GuardTag` emitted by a gate `Transition` when every external verification gate passes (`1`).
pub const GATE_PASS_GUARD: GuardTag = GuardTag::const_new::<1>();

/// `GuardTag` emitted by a gate `Transition` when any external verification gate fails (`2`).
pub const GATE_FAIL_GUARD: GuardTag = GuardTag::const_new::<2>();

/// Bounded positive number of statically unrolled work-gate tries per `PlanTask` (`1..=8`).
///
/// Backed by [`NonZeroU8`] so `0` is unrepresentable in layout and
/// `Option<MaxTaskTries>` carries zero size overhead.
#[verin::domain(1..=8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MaxTaskTries(NonZeroU8);

const _: () =
    assert!(core::mem::size_of::<Option<MaxTaskTries>>() == core::mem::size_of::<MaxTaskTries>());
const _: () = assert!(core::mem::size_of::<MaxTaskTries>() == core::mem::size_of::<u8>());

impl MaxTaskTries {
    /// Single-try gate loop with zero retries (`1`).
    pub const ONE: Self = Self::const_new::<1>();
    /// Default bounded retry limit when external gates are enabled (`3`).
    pub const DEFAULT: Self = Self::const_new::<3>();
}

/// Bounded 1-based attempt number within an unrolled `PlanTask` gate loop (`1..=8`).
///
/// Backed by [`NonZeroU8`] so `0` is unrepresentable in layout and
/// `Option<TaskTryNumber>` carries zero size overhead.
#[verin::domain(1..=8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskTryNumber(NonZeroU8);

const _: () =
    assert!(core::mem::size_of::<Option<TaskTryNumber>>() == core::mem::size_of::<TaskTryNumber>());
const _: () = assert!(core::mem::size_of::<TaskTryNumber>() == core::mem::size_of::<u8>());

impl TaskTryNumber {
    /// First attempt index (`1`).
    pub const FIRST: Self = Self::const_new::<1>();
}

/// Validated `(try_number, max_tries)` pair enforcing `1 <= try_number <= max_tries <= 8`.
#[verin::model]
#[verin::check(
    TryExceedsMax,
    "task attempt try_number must not exceed max_tries",
    exec = Self::check_within_max,
    spec = Self::spec_within_max
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskAttempt {
    /// 1-based attempt number (`1..=max_tries`).
    try_number: TaskTryNumber,
    /// Total statically unrolled attempts configured for this `PlanTask` (`1..=8`).
    max_tries: MaxTaskTries,
}

/// Closed compilation mode choosing between direct single-transition tasks and
/// bounded acyclic work-gates-feedback loops.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CompileMode {
    /// Compile each `PlanTask` as one direct atomic `Transition` (no external gate loop).
    #[default]
    Direct,
    /// Compile each `PlanTask` as an acyclic statically unrolled work-gates-feedback
    /// chain bounded to `max_tries` attempts.
    GateLoop(MaxTaskTries),
}

/// Bounded UTF-8 YAML document representing a `dag-chart` task plan (`1..=1_048_576` bytes).
///
/// Leading whitespace is preserved so YAML indentation remains intact before parsing.
#[verin::domain(bytes(1..=1_048_576))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PlanYaml(String);

/// Normalized, bounded identifier for a `PlanTask` (`1..=128` ASCII bytes).
///
/// Leading and trailing ASCII whitespace is trimmed on construction. Valid
/// values contain only ASCII letters, digits, `-`, `_`, `.`, and `/`.
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=128),
    each_char(ascii_alphanumeric | '-' | '_' | '.' | '/')
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskId(String);

verin::verus! {
    /// Error returned when a bounded single-line plan text value violates byte
    /// length or safe single-line Unicode invariants.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum SafeUnicodeLineError {
        /// Trimmed UTF-8 byte length fell outside `1..=max`.
        ByteLen {
            /// Actual trimmed UTF-8 byte length.
            actual: usize,
            /// Maximum permitted UTF-8 byte length.
            max: usize,
        },
        /// Trimmed text contained a Unicode control character, line or paragraph
        /// separator, or `Bidi_Control` formatting character.
        UnsafeCharacter,
    }

    /// Private Verus-verified carrier enforcing `1 <= self@.len() <= MAX_BYTES`
    /// and `symbiote_kernel::spec_bytes_safe_unicode_line`.
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    struct SafeUnicodeLineText<const MAX_BYTES: usize> {
        raw: String,
    }

    impl<const MAX_BYTES: usize> Clone for SafeUnicodeLineText<MAX_BYTES> {
        #[inline]
        fn clone(&self) -> (out: Self)
            ensures
                out@ == self@,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            Self { raw: self.raw.as_str().to_owned() }
        }
    }

    #[cfg(verus_keep_ghost)]
    impl<const MAX_BYTES: usize> vstd::prelude::View for SafeUnicodeLineText<MAX_BYTES> {
        type V = vstd::prelude::Seq<u8>;

        closed spec fn view(&self) -> vstd::prelude::Seq<u8> {
            vstd::utf8::encode_utf8(self.raw@)
        }
    }

    impl<const MAX_BYTES: usize> SafeUnicodeLineText<MAX_BYTES> {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            1 <= vstd::utf8::encode_utf8(self.raw@).len()
                && vstd::utf8::encode_utf8(self.raw@).len() <= MAX_BYTES
                && spec_bytes_safe_unicode_line(vstd::utf8::encode_utf8(self.raw@))
        }

        pub(crate) closed spec fn spec_chars(&self) -> vstd::prelude::Seq<char> {
            self.raw@
        }

        fn try_from_trimmed(raw: String) -> (out: Result<Self, SafeUnicodeLineError>)
            ensures
                match out {
                    Ok(valid) => {
                        1 <= vstd::utf8::encode_utf8(raw@).len()
                            && vstd::utf8::encode_utf8(raw@).len() <= MAX_BYTES
                            && spec_chars_safe_unicode_line(raw@)
                            && valid@ == vstd::utf8::encode_utf8(raw@)
                            && valid.spec_chars() == raw@
                    }
                    Err(SafeUnicodeLineError::ByteLen { actual, max }) => {
                        actual == vstd::utf8::encode_utf8(raw@).len()
                            && max == MAX_BYTES
                            && (actual == 0 || actual > MAX_BYTES)
                    }
                    Err(SafeUnicodeLineError::UnsafeCharacter) => {
                        1 <= vstd::utf8::encode_utf8(raw@).len()
                            && vstd::utf8::encode_utf8(raw@).len() <= MAX_BYTES
                            && !spec_chars_safe_unicode_line(raw@)
                    }
                },
        {
            #[expect(
                clippy::redundant_as_str,
                reason = "Verus vstd specifies str::as_bytes rather than String::as_bytes"
            )]
            let bytes = raw.as_str().as_bytes();
            let len = bytes.len();
            if len == 0 || len > MAX_BYTES {
                return Err(SafeUnicodeLineError::ByteLen { actual: len, max: MAX_BYTES });
            }
            proof {
                vstd::utf8::encode_utf8_valid_utf8(raw@);
                vstd::utf8::encode_utf8_decode_utf8(raw@);
            }
            if !is_safe_unicode_line_bytes(bytes) {
                return Err(SafeUnicodeLineError::UnsafeCharacter);
            }
            Ok(Self { raw })
        }

        #[inline]
        fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                out@ == self.spec_chars(),
                1 <= vstd::utf8::encode_utf8(out@).len()
                    && vstd::utf8::encode_utf8(out@).len() <= MAX_BYTES,
                spec_chars_safe_unicode_line(out@),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
                vstd::utf8::encode_utf8_valid_utf8(self.raw@);
                vstd::utf8::encode_utf8_decode_utf8(self.raw@);
            }
            self.raw.as_str()
        }
    }

    /// Normalized, bounded single-line title for a `PlanTask` (`1..=256` safe single-line UTF-8 bytes).
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct TaskTitle(SafeUnicodeLineText<256>);

    /// Normalized, bounded Git branch name attached to a `PlanTask` (`1..=256` safe single-line UTF-8 bytes).
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct TaskBranch(SafeUnicodeLineText<256>);

    /// Normalized, bounded Git worktree path attached to a `PlanTask` (`1..=1024` safe single-line UTF-8 bytes).
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct TaskWorktreePath(SafeUnicodeLineText<1024>);

    /// Normalized, bounded assignee label attached to a `PlanTask` (`1..=256` safe single-line UTF-8 bytes).
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct TaskAssignee(SafeUnicodeLineText<256>);
}

impl Display for SafeUnicodeLineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::ByteLen { actual, max } => {
                write!(f, "value byte length {actual} is outside 1..={max}")
            }
            Self::UnsafeCharacter => f.write_str(
                "value must be a single line without Unicode control characters (U+0000..=U+001F, U+007F..=U+009F), line separators (U+0085, U+2028, U+2029), or bidirectional controls (U+061C, U+200E, U+200F, U+202A..=U+202E, U+2066..=U+2069)",
            ),
        }
    }
}

impl core::error::Error for SafeUnicodeLineError {}

verin::verus! {
    #[cfg(verus_keep_ghost)]
    impl vstd::prelude::View for TaskTitle {
        type V = vstd::prelude::Seq<u8>;

        closed spec fn view(&self) -> vstd::prelude::Seq<u8> {
            self.0@
        }
    }

    impl TaskTitle {
        /// Ghost character sequence underlying this validated [`TaskTitle`].
        pub closed spec fn spec_chars(&self) -> vstd::prelude::Seq<char> {
            self.0.spec_chars()
        }

        /// Borrow the validated single-line UTF-8 string slice.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                out@ == self.spec_chars(),
                1 <= vstd::utf8::encode_utf8(out@).len()
                    && vstd::utf8::encode_utf8(out@).len() <= 256,
                spec_chars_safe_unicode_line(out@),
        {
            self.0.as_str()
        }
    }

    #[cfg(verus_keep_ghost)]
    impl vstd::prelude::View for TaskBranch {
        type V = vstd::prelude::Seq<u8>;

        closed spec fn view(&self) -> vstd::prelude::Seq<u8> {
            self.0@
        }
    }

    impl TaskBranch {
        /// Ghost character sequence underlying this validated [`TaskBranch`].
        pub closed spec fn spec_chars(&self) -> vstd::prelude::Seq<char> {
            self.0.spec_chars()
        }

        /// Borrow the validated single-line UTF-8 string slice.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                out@ == self.spec_chars(),
                1 <= vstd::utf8::encode_utf8(out@).len()
                    && vstd::utf8::encode_utf8(out@).len() <= 256,
                spec_chars_safe_unicode_line(out@),
        {
            self.0.as_str()
        }
    }

    #[cfg(verus_keep_ghost)]
    impl vstd::prelude::View for TaskWorktreePath {
        type V = vstd::prelude::Seq<u8>;

        closed spec fn view(&self) -> vstd::prelude::Seq<u8> {
            self.0@
        }
    }

    impl TaskWorktreePath {
        /// Ghost character sequence underlying this validated [`TaskWorktreePath`].
        pub closed spec fn spec_chars(&self) -> vstd::prelude::Seq<char> {
            self.0.spec_chars()
        }

        /// Borrow the validated single-line UTF-8 string slice.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                out@ == self.spec_chars(),
                1 <= vstd::utf8::encode_utf8(out@).len()
                    && vstd::utf8::encode_utf8(out@).len() <= 1024,
                spec_chars_safe_unicode_line(out@),
        {
            self.0.as_str()
        }
    }

    #[cfg(verus_keep_ghost)]
    impl vstd::prelude::View for TaskAssignee {
        type V = vstd::prelude::Seq<u8>;

        closed spec fn view(&self) -> vstd::prelude::Seq<u8> {
            self.0@
        }
    }

    impl TaskAssignee {
        /// Ghost character sequence underlying this validated [`TaskAssignee`].
        pub closed spec fn spec_chars(&self) -> vstd::prelude::Seq<char> {
            self.0.spec_chars()
        }

        /// Borrow the validated single-line UTF-8 string slice.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                out@ == self.spec_chars(),
                1 <= vstd::utf8::encode_utf8(out@).len()
                    && vstd::utf8::encode_utf8(out@).len() <= 256,
                spec_chars_safe_unicode_line(out@),
        {
            self.0.as_str()
        }
    }
}

impl TaskTitle {
    /// Trim leading and trailing ASCII whitespace and validate byte bounds
    /// (`1..=256`) and safe single-line Unicode invariants.
    ///
    /// # Errors
    ///
    /// Returns [`SafeUnicodeLineError`] when the trimmed value is empty,
    /// exceeds 256 UTF-8 bytes, or contains a disallowed control, line
    /// separator, or bidirectional formatting character.
    #[inline]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "matches verin::domain try_new(String) constructor API"
    )]
    pub fn try_new(raw: String) -> Result<Self, SafeUnicodeLineError> {
        SafeUnicodeLineText::<256>::try_from_trimmed(raw.trim_ascii().to_owned()).map(Self)
    }
}

impl AsRef<str> for TaskTitle {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Display for TaskTitle {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TaskTitle {
    type Err = SafeUnicodeLineError;

    #[inline]
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s.to_owned())
    }
}

#[cfg(feature = "serde")]
impl Serialize for TaskTitle {
    #[inline]
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[cfg(feature = "serde")]
impl<'de> Deserialize<'de> for TaskTitle {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = verin::serde_caps::deserialize_capped_string(
            deserializer,
            verin::serde_caps::StrCap::Bytes(256).with_normalization_slack(),
        )?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

impl TaskBranch {
    /// Trim leading and trailing ASCII whitespace and validate byte bounds
    /// (`1..=256`) and safe single-line Unicode invariants.
    ///
    /// # Errors
    ///
    /// Returns [`SafeUnicodeLineError`] when the trimmed value is empty,
    /// exceeds 256 UTF-8 bytes, or contains a disallowed control, line
    /// separator, or bidirectional formatting character.
    #[inline]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "matches verin::domain try_new(String) constructor API"
    )]
    pub fn try_new(raw: String) -> Result<Self, SafeUnicodeLineError> {
        SafeUnicodeLineText::<256>::try_from_trimmed(raw.trim_ascii().to_owned()).map(Self)
    }
}

impl AsRef<str> for TaskBranch {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Display for TaskBranch {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TaskBranch {
    type Err = SafeUnicodeLineError;

    #[inline]
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s.to_owned())
    }
}

#[cfg(feature = "serde")]
impl Serialize for TaskBranch {
    #[inline]
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[cfg(feature = "serde")]
impl<'de> Deserialize<'de> for TaskBranch {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = verin::serde_caps::deserialize_capped_string(
            deserializer,
            verin::serde_caps::StrCap::Bytes(256).with_normalization_slack(),
        )?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

impl TaskWorktreePath {
    /// Trim leading and trailing ASCII whitespace and validate byte bounds
    /// (`1..=1024`) and safe single-line Unicode invariants.
    ///
    /// # Errors
    ///
    /// Returns [`SafeUnicodeLineError`] when the trimmed value is empty,
    /// exceeds 1024 UTF-8 bytes, or contains a disallowed control, line
    /// separator, or bidirectional formatting character.
    #[inline]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "matches verin::domain try_new(String) constructor API"
    )]
    pub fn try_new(raw: String) -> Result<Self, SafeUnicodeLineError> {
        SafeUnicodeLineText::<1024>::try_from_trimmed(raw.trim_ascii().to_owned()).map(Self)
    }
}

impl AsRef<str> for TaskWorktreePath {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Display for TaskWorktreePath {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TaskWorktreePath {
    type Err = SafeUnicodeLineError;

    #[inline]
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s.to_owned())
    }
}

#[cfg(feature = "serde")]
impl Serialize for TaskWorktreePath {
    #[inline]
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[cfg(feature = "serde")]
impl<'de> Deserialize<'de> for TaskWorktreePath {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = verin::serde_caps::deserialize_capped_string(
            deserializer,
            verin::serde_caps::StrCap::Bytes(1024).with_normalization_slack(),
        )?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

impl TaskAssignee {
    /// Trim leading and trailing ASCII whitespace and validate byte bounds
    /// (`1..=256`) and safe single-line Unicode invariants.
    ///
    /// # Errors
    ///
    /// Returns [`SafeUnicodeLineError`] when the trimmed value is empty,
    /// exceeds 256 UTF-8 bytes, or contains a disallowed control, line
    /// separator, or bidirectional formatting character.
    #[inline]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "matches verin::domain try_new(String) constructor API"
    )]
    pub fn try_new(raw: String) -> Result<Self, SafeUnicodeLineError> {
        SafeUnicodeLineText::<256>::try_from_trimmed(raw.trim_ascii().to_owned()).map(Self)
    }
}

impl AsRef<str> for TaskAssignee {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Display for TaskAssignee {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TaskAssignee {
    type Err = SafeUnicodeLineError;

    #[inline]
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s.to_owned())
    }
}

#[cfg(feature = "serde")]
impl Serialize for TaskAssignee {
    #[inline]
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[cfg(feature = "serde")]
impl<'de> Deserialize<'de> for TaskAssignee {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = verin::serde_caps::deserialize_capped_string(
            deserializer,
            verin::serde_caps::StrCap::Bytes(256).with_normalization_slack(),
        )?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

/// Normalized, bounded description text for a `PlanTask` (`1..=16_384` UTF-8 bytes).
#[verin::domain(normalize(trim_ascii), bytes(1..=16_384))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskDescription(String);

/// Closed lifecycle classification of a `PlanTask` in a `dag-chart` plan.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TaskStatus {
    /// Task has not been claimed or executed yet.
    #[verin(wire = "pending")]
    Pending,
    /// Task is currently claimed and in progress.
    #[verin(wire = "active")]
    Active,
    /// Task has completed and satisfies downstream prerequisites.
    #[verin(wire = "completed")]
    Completed,
    /// Task terminated in error and blocks downstream dependents.
    #[verin(wire = "error")]
    Error,
}

/// Closed subgraph selection filter applied when compiling a `TaskGraph`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PlanFilter {
    /// Include every `PlanTask` regardless of `TaskStatus`.
    #[verin(wire = "all")]
    All,
    /// Include `Active` and `Pending` tasks whose external prerequisites are `Completed`.
    #[verin(wire = "runnable")]
    Runnable,
    /// Include `Pending` tasks whose external prerequisites are `Completed`.
    #[verin(wire = "pending_only")]
    PendingOnly,
}

/// Closed classification of an atomic `Transition` inside a `CompiledPlan`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PlanStepKind {
    /// Synthetic structural fan-out `Transition` splitting `entry` to multiple root tasks.
    #[verin(wire = "plan_fork")]
    PlanFork,
    /// Real `PlanTask` work `Transition` dispatched to an external provider worker.
    #[verin(wire = "task")]
    Task,
    /// Product-executed external verification gate `Transition` following a work `done` claim.
    #[verin(wire = "gate")]
    Gate,
    /// Synthetic zero-subprocess pass-through `Transition` advancing a passed gate `Token` to task exit.
    #[verin(wire = "gate_pass")]
    GatePass,
    /// Synthetic structural fan-in `Transition` joining multiple leaf tasks into `exit`.
    #[verin(wire = "plan_join")]
    PlanJoin,
    /// One external command that must fail before the first work attempt.
    #[verin(wire = "gate_trial")]
    GateTrial,
}

/// Validated `dag-chart` task definition with bounded execution-planning fields.
///
/// Retains `id`, `title`, `description`, `status`, `depends_on`, `git_branch`,
/// `git_worktree_path`, and `assignee`. Auxiliary `dag-chart` audit metadata
/// (`decision`, `error`, `evidence`, `evidence_waived`,
/// `qualification_evidence`, `gh_pull_request`, `git_base_revision`,
/// `git_head_revision`, and `git_prerequisites`) is validated during YAML
/// parsing and omitted from compiled execution plans.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct PlanTask {
    id: TaskId,
    title: TaskTitle,
    description: Option<TaskDescription>,
    status: TaskStatus,
    depends_on: Vec<TaskId>,
    git_branch: Option<TaskBranch>,
    git_worktree_path: Option<TaskWorktreePath>,
    assignee: Option<TaskAssignee>,
}

impl PlanTask {
    /// Construct a `PlanTask` with required identity, title, and `TaskStatus`.
    #[inline]
    #[must_use]
    pub const fn new(id: TaskId, title: TaskTitle, status: TaskStatus) -> Self {
        Self {
            id,
            title,
            description: None,
            status,
            depends_on: Vec::new(),
            git_branch: None,
            git_worktree_path: None,
            assignee: None,
        }
    }

    /// Attach a validated [`TaskDescription`] to this `PlanTask`.
    #[inline]
    #[must_use]
    pub fn with_description(mut self, description: TaskDescription) -> Self {
        self.description = Some(description);
        self
    }

    /// Attach ordered `depends_on` prerequisite `TaskId`s to this `PlanTask`.
    #[inline]
    #[must_use]
    pub fn with_depends_on(mut self, depends_on: Vec<TaskId>) -> Self {
        self.depends_on = depends_on;
        self
    }

    /// Attach a validated [`TaskBranch`] to this `PlanTask`.
    #[inline]
    #[must_use]
    pub fn with_git_branch(mut self, git_branch: TaskBranch) -> Self {
        self.git_branch = Some(git_branch);
        self
    }

    /// Attach a validated [`TaskWorktreePath`] to this `PlanTask`.
    #[inline]
    #[must_use]
    pub fn with_git_worktree_path(mut self, git_worktree_path: TaskWorktreePath) -> Self {
        self.git_worktree_path = Some(git_worktree_path);
        self
    }

    /// Attach a validated [`TaskAssignee`] to this `PlanTask`.
    #[inline]
    #[must_use]
    pub fn with_assignee(mut self, assignee: TaskAssignee) -> Self {
        self.assignee = Some(assignee);
        self
    }

    /// Return the unique `TaskId` of this `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn id(&self) -> &TaskId {
        &self.id
    }

    /// Return the validated [`TaskTitle`] of this `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn title(&self) -> &TaskTitle {
        &self.title
    }

    /// Return the optional [`TaskDescription`] of this `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn description(&self) -> Option<&TaskDescription> {
        self.description.as_ref()
    }

    /// Return the [`TaskStatus`] of this `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn status(&self) -> TaskStatus {
        self.status
    }

    /// Return the declared prerequisite `TaskId` slice in original order.
    #[inline]
    #[must_use]
    pub fn depends_on(&self) -> &[TaskId] {
        &self.depends_on
    }

    /// Return the optional [`TaskBranch`] of this `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn git_branch(&self) -> Option<&TaskBranch> {
        self.git_branch.as_ref()
    }

    /// Return the optional [`TaskWorktreePath`] of this `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn git_worktree_path(&self) -> Option<&TaskWorktreePath> {
        self.git_worktree_path.as_ref()
    }

    /// Return the optional [`TaskAssignee`] of this `PlanTask`.
    #[inline]
    #[must_use]
    pub const fn assignee(&self) -> Option<&TaskAssignee> {
        self.assignee.as_ref()
    }
}

verin::verus! {
    /// Maximum bounded tries permitted per `PlanTask` in an unrolled gate loop (`8`).
    pub const MAX_TASK_TRIES: u8 = 8;

    /// Default bounded tries per `PlanTask` when external verification gates are enabled (`3`).
    pub const DEFAULT_MAX_TASK_TRIES: u8 = 3;

    impl TaskId {
        /// Return the first ASCII byte of this validated [`TaskId`].
        ///
        /// Verus proves panic-free indexing and allowed-alphabet membership
        /// with zero preconditions.
        #[inline]
        #[must_use]
        pub fn first_byte(&self) -> (out: u8)
            ensures
                out == self@[0],
                1 <= self@.len() && self@.len() <= 128,
                self@ == vstd::utf8::encode_utf8(self.spec_chars()),
                forall|i: vstd::prelude::int| 0 <= i < self@.len() ==> (
                    (b'a' <= #[trigger] self@[i] && self@[i] <= b'z')
                        || (b'A' <= self@[i] && self@[i] <= b'Z')
                        || (b'0' <= self@[i] && self@[i] <= b'9')
                        || self@[i] == b'-'
                        || self@[i] == b'_'
                        || self@[i] == b'.'
                        || self@[i] == b'/'
                ),
                (b'a' <= out && out <= b'z')
                    || (b'A' <= out && out <= b'Z')
                    || (b'0' <= out && out <= b'9')
                    || out == b'-'
                    || out == b'_'
                    || out == b'.'
                    || out == b'/',
        {
            self.as_str().as_bytes()[0]
        }
    }

    impl TaskStatus {
        /// Specification predicate: `true` when this task is `Completed`.
        pub open spec fn spec_is_completed(self) -> bool {
            matches!(self, TaskStatus::Completed)
        }

        /// Specification predicate: `true` when this task is `Pending`.
        pub open spec fn spec_is_pending(self) -> bool {
            matches!(self, TaskStatus::Pending)
        }

        /// Specification predicate: `true` when this task is `Active`.
        pub open spec fn spec_is_active(self) -> bool {
            matches!(self, TaskStatus::Active)
        }

        /// Specification predicate: `true` when this task is `Error`.
        pub open spec fn spec_is_error(self) -> bool {
            matches!(self, TaskStatus::Error)
        }

        /// Return `true` when this task is `Completed`.
        #[inline]
        #[must_use]
        pub const fn is_completed(self) -> (out: bool)
            ensures
                out == self.spec_is_completed(),
        {
            matches!(self, Self::Completed)
        }

        /// Return `true` when this task is `Pending`.
        #[inline]
        #[must_use]
        pub const fn is_pending(self) -> (out: bool)
            ensures
                out == self.spec_is_pending(),
        {
            matches!(self, Self::Pending)
        }

        /// Return `true` when this task is `Active`.
        #[inline]
        #[must_use]
        pub const fn is_active(self) -> (out: bool)
            ensures
                out == self.spec_is_active(),
        {
            matches!(self, Self::Active)
        }

        /// Return `true` when this task is `Error`.
        #[inline]
        #[must_use]
        pub const fn is_error(self) -> (out: bool)
            ensures
                out == self.spec_is_error(),
        {
            matches!(self, Self::Error)
        }
    }

    impl PlanFilter {
        /// Specification predicate: `true` when `filter` permits tasks with `status`.
        pub open spec fn spec_allows_status(self, status: TaskStatus) -> bool {
            match self {
                PlanFilter::All => true,
                PlanFilter::Runnable => status.spec_is_pending() || status.spec_is_active(),
                PlanFilter::PendingOnly => status.spec_is_pending(),
            }
        }

        /// Specification predicate: `true` when an unselected external dependency
        /// with `dep_status` is already satisfied under `self`.
        pub open spec fn spec_external_prerequisite_satisfied(self, dep_status: TaskStatus) -> bool {
            match self {
                PlanFilter::All => true,
                PlanFilter::Runnable | PlanFilter::PendingOnly => dep_status.spec_is_completed(),
            }
        }

        /// Return `true` when `self` allows compiling tasks in `status`.
        #[inline]
        #[must_use]
        pub const fn allows_status(self, status: TaskStatus) -> (out: bool)
            ensures
                out == self.spec_allows_status(status),
        {
            match self {
                Self::All => true,
                Self::Runnable => status.is_pending() || status.is_active(),
                Self::PendingOnly => status.is_pending(),
            }
        }

        /// Return `true` when an external dependency with `dep_status` is satisfied under `self`.
        #[inline]
        #[must_use]
        pub const fn external_prerequisite_satisfied(self, dep_status: TaskStatus) -> (out: bool)
            ensures
                out == self.spec_external_prerequisite_satisfied(dep_status),
        {
            match self {
                Self::All => true,
                Self::Runnable | Self::PendingOnly => dep_status.is_completed(),
            }
        }
    }

    impl MaxTaskTries {
        /// Return the underlying bounded maximum try count as `u8` (`1..=8`).
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self@,
                1 <= out && out <= MAX_TASK_TRIES,
        {
            self.as_inner().get()
        }

        /// Return the underlying bounded maximum try count widened to `usize` (`1..=8`).
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                1 <= out && out <= MAX_TASK_TRIES,
        {
            self.as_u8() as usize
        }

        /// Validate `raw` in `1..=8` and construct a [`MaxTaskTries`].
        #[inline]
        #[must_use]
        pub fn try_from_u8(raw: u8) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= MAX_TASK_TRIES) <==> out is Some,
                out matches Some(tries) ==> tries@ == raw,
        {
            let nz = NonZeroU8::new(raw)?;
            Self::try_new(nz).ok()
        }
    }

    impl TaskTryNumber {
        /// Return the underlying 1-based attempt number as `u8` (`1..=8`).
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self@,
                1 <= out && out <= MAX_TASK_TRIES,
        {
            self.as_inner().get()
        }

        /// Return the underlying 1-based attempt number widened to `usize` (`1..=8`).
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                1 <= out && out <= MAX_TASK_TRIES,
        {
            self.as_u8() as usize
        }

        /// Validate `raw` in `1..=8` and construct a [`TaskTryNumber`].
        #[inline]
        #[must_use]
        pub fn try_from_u8(raw: u8) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= MAX_TASK_TRIES) <==> out is Some,
                out matches Some(try_num) ==> try_num@ == raw,
        {
            let nz = NonZeroU8::new(raw)?;
            Self::try_new(nz).ok()
        }
    }

    impl TaskAttempt {
        /// Specification predicate: `try_number <= max_tries`.
        pub open spec fn spec_within_max(
            try_number: TaskTryNumber,
            max_tries: MaxTaskTries,
        ) -> bool {
            try_number@ <= max_tries@
        }

        /// Executable predicate matching [`Self::spec_within_max`].
        #[inline]
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::check passes model fields by shared reference"
        )]
        const fn check_within_max(
            try_number: &TaskTryNumber,
            max_tries: &MaxTaskTries,
        ) -> (ok: bool)
            ensures
                ok == Self::spec_within_max(*try_number, *max_tries),
        {
            try_number.as_u8() <= max_tries.as_u8()
        }

        /// Return `true` when this attempt is the first try (`try_number == 1`).
        #[inline]
        #[must_use]
        pub const fn is_first_try(self) -> (out: bool)
            ensures
                out <==> self.spec_try_number()@ == 1,
        {
            self.try_number().as_u8() == 1
        }

        /// Return `true` when this attempt is the final bounded try (`try_number == max_tries`).
        #[inline]
        #[must_use]
        pub const fn is_final_try(self) -> (out: bool)
            ensures
                out <==> self.spec_try_number()@ == self.spec_max_tries()@,
        {
            self.try_number().as_u8() == self.max_tries().as_u8()
        }

        /// Advance to the next attempt when `try_number < max_tries`, or return `None` on the final try.
        #[inline]
        #[must_use]
        #[expect(
            clippy::missing_panics_doc,
            reason = "Verus statically proves cur + 1 <= max <= 8 so neither unwrap can panic"
        )]
        #[expect(
            clippy::unwrap_used,
            reason = "Verus statically proves cur + 1 <= max <= 8 so try_from_u8 and try_new always succeed"
        )]
        pub fn next_try(self) -> (out: Option<Self>)
            ensures
                self.spec_try_number()@ <= self.spec_max_tries()@,
                (self.spec_try_number()@ < self.spec_max_tries()@) <==> out is Some,
                out matches Some(next) ==> (
                    next.spec_try_number()@ == self.spec_try_number()@ + 1
                    && next.spec_max_tries()@ == self.spec_max_tries()@
                ),
        {
            let cur = self.try_number().as_u8();
            let max = self.max_tries().as_u8();
            if cur >= max {
                return None;
            }
            let next_num = TaskTryNumber::try_from_u8(cur + 1).unwrap();
            Some(Self::try_new(next_num, *self.max_tries()).unwrap())
        }
    }

    impl PlanStepKind {
        /// Specification predicate: `true` when this transition is synthetic (`PlanFork`, `GatePass`, or `PlanJoin`).
        pub open spec fn spec_is_synthetic(self) -> bool {
            matches!(self, PlanStepKind::PlanFork | PlanStepKind::GatePass | PlanStepKind::PlanJoin)
        }

        /// Specification predicate: `true` when this transition represents a real `PlanTask` work invocation.
        pub open spec fn spec_is_task(self) -> bool {
            matches!(self, PlanStepKind::Task)
        }

        /// Specification predicate: `true` when this transition represents a product-executed verification gate.
        pub open spec fn spec_is_gate(self) -> bool {
            matches!(self, PlanStepKind::Gate | PlanStepKind::GateTrial)
        }

        /// Return `true` when this transition is synthetic (`PlanFork`, `GatePass`, or `PlanJoin`).
        #[inline]
        #[must_use]
        pub const fn is_synthetic(self) -> (out: bool)
            ensures
                out == self.spec_is_synthetic(),
        {
            matches!(self, Self::PlanFork | Self::GatePass | Self::PlanJoin)
        }

        /// Return `true` when this transition represents a real `PlanTask` work invocation.
        #[inline]
        #[must_use]
        pub const fn is_task(self) -> (out: bool)
            ensures
                out == self.spec_is_task(),
        {
            matches!(self, Self::Task)
        }

        /// Return `true` when this transition represents a product-executed external verification gate.
        #[inline]
        #[must_use]
        pub const fn is_gate(self) -> (out: bool)
            ensures
                out == self.spec_is_gate(),
        {
            matches!(self, Self::Gate | Self::GateTrial)
        }
    }

    /// Proof that `PlanStepKind` partitions cleanly into synthetic, work task, and external gate classes.
    pub proof fn lemma_plan_step_kind_partition(kind: PlanStepKind)
        ensures
            kind == PlanStepKind::GateTrial ==> kind.spec_is_gate(),
            kind.spec_is_synthetic() || kind.spec_is_task() || kind.spec_is_gate(),
            !(kind.spec_is_synthetic() && kind.spec_is_task()),
            !(kind.spec_is_synthetic() && kind.spec_is_gate()),
            !(kind.spec_is_task() && kind.spec_is_gate()),
    {
    }

    /// Proof that `PlanFilter` admission is monotonic: `PendingOnly` subseteq `Runnable` subseteq `All`,
    /// and neither `Runnable` nor `PendingOnly` ever admits `Completed` or `Error` tasks.
    pub proof fn lemma_plan_filter_monotonicity(status: TaskStatus)
        ensures
            PlanFilter::PendingOnly.spec_allows_status(status)
                ==> PlanFilter::Runnable.spec_allows_status(status),
            PlanFilter::Runnable.spec_allows_status(status)
                ==> PlanFilter::All.spec_allows_status(status),
            status.spec_is_completed() ==> !PlanFilter::Runnable.spec_allows_status(status),
            status.spec_is_error() ==> !PlanFilter::Runnable.spec_allows_status(status),
    {
    }
}
