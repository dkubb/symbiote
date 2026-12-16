//! Bounded `verin` domain types, closed sets, and retry-authorization attestations for `symbiote-kernel`.

use core::fmt;
use core::num::NonZeroU64;
use core::str::FromStr;

use symbiote_context::ContextId;
use symbiote_event_log::EventId;
use symbiote_petri::{ColoredToken, GuardTag, SpliceError};
#[cfg(verus_keep_ghost)]
use vstd::prelude::{View, int};

/// Bounded identifier for a top-level `Session` in `1..=9223372036854775807`.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(u64);

/// Content-addressed 128-bit lowercase hexadecimal digest for an artifact payload.
///
/// Valid values contain exactly 32 lowercase ASCII hexadecimal bytes (`0-9`, `a-f`).
#[verin::domain(bytes(32), each_char(ascii_hexdigit_lower))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArtifactDigest(String);

/// Compute the 128-bit FNV-1a hash value for `bytes`.
#[inline]
#[must_use]
pub fn fnv1a_128(bytes: &[u8]) -> u128 {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

    let mut hash = OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// Compute the 32-character lowercase hexadecimal FNV-1a 128-bit digest for `bytes`.
#[must_use]
pub fn fnv1a_128_hex(bytes: &[u8]) -> String {
    const HEX_DIGITS: [u8; 16] = *b"0123456789abcdef";

    let hash = fnv1a_128(bytes);
    let mut hex = String::with_capacity(32);
    for byte in hash.to_be_bytes() {
        hex.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
    hex
}

impl ArtifactDigest {
    /// Compute the deterministic 128-bit content-addressed [`ArtifactDigest`] of `bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactDigestError`] if the computed hexadecimal string
    /// violates digest domain invariants.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ArtifactDigestError> {
        Self::try_new(fnv1a_128_hex(bytes))
    }
}

/// Bounded positive run salt in `1..=9223372036854775807` disambiguating
/// independent runs that share identical `SessionId`, `WorkflowNet`, and
/// initial `Context`.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionRunSalt(NonZeroU64);

/// Bounded identifier for a `Revision` of a `WorkflowNet` in `1..=9223372036854775807`.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RevisionId(u64);

/// Bounded identifier for a materialized `Job` in `1..=9223372036854775807`.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobId(u64);

/// Bounded identifier for an isolated `ScopeInstance` in `1..=9223372036854775807`.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScopeInstanceId(u64);

/// Bounded identifier for an atomic capability in `1..=65535`.
#[verin::domain(1..=65535)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CapabilityId(u16);

/// Canonical `ScopeInstanceId` assigned to the root `WorkflowNet` when a `Session` starts.
pub const ROOT_SCOPE_ID: ScopeInstanceId = ScopeInstanceId::const_new::<1>();

/// Initial `RevisionId` assigned when a `Session` starts.
pub const INITIAL_REVISION_ID: RevisionId = RevisionId::const_new::<1>();

/// Maximum accepted `Fact::LateNotificationRecorded` facts retained per terminal `Job`.
pub const MAX_LATE_NOTIFICATIONS_PER_JOB: usize = 64;

/// Bounded count of accepted late notifications recorded for one terminal `Job` in `0..=64`.
#[verin::domain(0..=64)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LateNotificationCount(u8);

impl LateNotificationCount {
    /// Zero recorded late notifications.
    pub const ZERO: Self = Self::const_new::<0>();

    /// Maximum permitted late notifications per terminal `Job` (`64`).
    pub const MAX: Self = Self::const_new::<64>();
}

/// Maximum accepted `Fact::LateNotificationRecorded` facts retained across an entire `Session`.
pub const MAX_LATE_NOTIFICATIONS_PER_SESSION: usize = 512;

/// Bounded count of accepted late notifications recorded across one `Session` in `0..=512`.
#[verin::domain(0..=512)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionLateNotificationCount(u16);

impl SessionLateNotificationCount {
    /// Zero recorded session-wide late notifications.
    pub const ZERO: Self = Self::const_new::<0>();

    /// Maximum permitted late notifications across one `Session` (`512`).
    pub const MAX: Self = Self::const_new::<512>();
}

/// Maximum accepted `Fact::RetryEvidenceRecorded` facts retained per `InDoubt` `Job`.
pub const MAX_RETRY_EVIDENCE_PER_JOB: usize = 16;

/// Bounded count of accepted retry-safety evidence records for one `Job` in `0..=16`.
#[verin::domain(0..=16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RetryEvidenceCount(u8);

impl RetryEvidenceCount {
    /// Zero recorded retry-safety evidence attestations.
    pub const ZERO: Self = Self::const_new::<0>();

    /// Maximum permitted retry-safety evidence attestations per `Job` (`16`).
    pub const MAX: Self = Self::const_new::<16>();
}

impl RevisionId {
    /// Maximum representable `RevisionId` (`9223372036854775807`, `i64::MAX`).
    pub const MAX: Self = Self::const_new::<9_223_372_036_854_775_807>();
}

/// Colored `Token` threaded through `WorkflowNet` places by the kernel.
///
/// Each `Token` carries provenance `(EventId, ContextId, GuardTag)` and zero raw payload bytes.
pub type KernelToken = ColoredToken<EventId, ContextId, GuardTag>;

/// Closed lifecycle phase of a materialized `Job`.
///
/// Admitted phases that hold one admission capacity unit are `Submitted`,
/// `Running`, `InDoubt`, and `CancelObserved`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JobPhase {
    /// Materialized `Job` waiting for submission.
    #[verin(wire = "created")]
    Created,
    /// Submitted `Job` awaiting running confirmation.
    #[verin(wire = "submitted")]
    Submitted,
    /// Actively executing `Job`.
    #[verin(wire = "running")]
    Running,
    /// Submitted `Job` whose execution acknowledgment is missing.
    #[verin(wire = "in_doubt")]
    InDoubt,
    /// Running `Job` that observed a cooperative cancellation signal.
    #[verin(wire = "cancel_observed")]
    CancelObserved,
    /// Terminal phase for a `Job` that completed with an output `Token`.
    #[verin(wire = "succeeded")]
    Succeeded,
    /// Terminal phase for a `Job` that ended without emitting data tokens.
    #[verin(wire = "failed")]
    Failed,
    /// Terminal phase for a `Job` that ended due to cancellation.
    #[verin(wire = "cancelled")]
    Cancelled,
    /// Terminal phase for an `InDoubt` `Job` replaced by a fresh retry `Job`.
    #[verin(wire = "retried")]
    Retried,
}

/// Closed output-return state of a `ScopeInstance`.
///
/// Tracks whether a child `ScopeInstance` has returned at least one `exit`
/// `Token` to its parent via `ExitComposite`, or whether the root `ScopeInstance`
/// holds at least one `Token` on its `exit` `Place`. Returning composite output
/// is monotone (`Pending -> Returned -> Returned`), so multi-token child `exit`
/// places forward every `Token` to the parent scope and never retire remaining
/// enabled `Transition`s, open `Job`s, pending `Splice`s, or `Terminal`
/// side-branches.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ScopeOutputState {
    /// The `ScopeInstance` has not yet returned any `exit` output.
    #[verin(wire = "pending")]
    Pending,
    /// The `ScopeInstance` has returned at least one `exit` output.
    #[verin(wire = "returned")]
    Returned,
}

/// Closed work-drain state of a `ScopeInstance`.
///
/// Tracks whether a `ScopeInstance` (or any descendant child `ScopeInstance`)
/// still has remaining work: open `Job`s, enabled `Transition`s, ready composite
/// exits, pending `Splice`s, or unmatched guarded `Token`s.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ScopeDrainState {
    /// At least one open `Job`, ready `Transition`, ready exit, pending `Splice`, or unmatched `Token` remains.
    #[verin(wire = "active")]
    Active,
    /// Zero open `Job`s, ready `Transition`s, ready exits, pending `Splice`s, or unmatched `Token`s remain.
    #[verin(wire = "drained")]
    Drained,
}

/// Closed lifecycle state of a proposed dynamic `Splice` expansion.
///
/// Every pending expansion resolves at most once into either `Admitted` or
/// `Rejected`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ExpansionState {
    /// Proposed expansion waiting for structural admission or rejection.
    #[verin(wire = "pending")]
    Pending,
    /// Terminal state after `Fact::SpliceAdmitted` installed the child `WorkflowNet`.
    #[verin(wire = "admitted")]
    Admitted,
    /// Terminal state after `Fact::SpliceRejected` declined an inadmissible expansion.
    #[verin(wire = "rejected")]
    Rejected,
}

/// Closed structural admissibility outcome of validating a pending `Splice`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SpliceAdmissibility {
    /// The proposed child `WorkflowNet` satisfies all structural `Splice` bounds.
    #[verin(wire = "admissible")]
    Admissible,
    /// The proposed child `WorkflowNet` violates a structural `Splice` bound.
    #[verin(wire = "inadmissible")]
    Inadmissible,
}

/// Closed classification of why a pending `Splice` failed structural or revision-space validation.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SpliceRejectionReason {
    /// Target `TransitionId` does not exist in the active `WorkflowNet`.
    #[verin(wire = "unknown_target_transition")]
    UnknownTargetTransition,
    /// Splicing would exceed `MAX_PLACES`.
    #[verin(wire = "place_limit_exceeded")]
    PlaceLimitExceeded,
    /// Splicing would exceed `MAX_TRANSITIONS`.
    #[verin(wire = "transition_limit_exceeded")]
    TransitionLimitExceeded,
    /// Rewriting child outputs onto target outputs would exceed `MAX_OUTPUT_PLACES`.
    #[verin(wire = "output_port_limit_exceeded")]
    OutputPortLimitExceeded,
    /// Wiring child `exit` onto a parent `Terminal` would violate exact in-degree 1.
    #[verin(wire = "terminal_in_degree_exceeded")]
    TerminalInDegreeExceeded,
    /// No strictly greater `RevisionId` remains available below `RevisionId::MAX`.
    #[verin(wire = "revision_space_exhausted")]
    RevisionSpaceExhausted,
    /// Explicit isolated-splice target outputs violated parent place or routing invariants.
    #[verin(wire = "invalid_target_outputs")]
    InvalidTargetOutputs,
}

impl SpliceRejectionReason {
    /// Classify a [`SpliceError`] into its closed [`SpliceRejectionReason`].
    #[inline]
    #[must_use]
    pub const fn from_splice_error(err: SpliceError) -> Self {
        match err {
            SpliceError::UnknownTargetTransition(_) => Self::UnknownTargetTransition,
            SpliceError::PlaceLimitExceeded { .. } => Self::PlaceLimitExceeded,
            SpliceError::TransitionLimitExceeded { .. } => Self::TransitionLimitExceeded,
            SpliceError::OutputPortLimitExceeded { .. } => Self::OutputPortLimitExceeded,
            SpliceError::TerminalInDegreeExceeded { .. } => Self::TerminalInDegreeExceeded,
            SpliceError::EmptyTargetOutputs
            | SpliceError::UnknownTargetOutputPlace(_)
            | SpliceError::TargetOutputTargetsEntry(_) => Self::InvalidTargetOutputs,
        }
    }
}

impl From<SpliceError> for SpliceRejectionReason {
    #[inline]
    fn from(err: SpliceError) -> Self {
        Self::from_splice_error(err)
    }
}

/// Closed classification of why entering a composite `Transition` was rejected.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CompositeEntryRejectionReason {
    /// Joining `Dependency` input `Context`s exceeded `MAX_CONTEXT_ITEMS`.
    #[verin(wire = "context_limit_exceeded")]
    ContextLimitExceeded,
    /// Persisting the joined entry `Context` or `CompositeEntered` record exceeded store byte limits.
    #[verin(wire = "record_too_large")]
    RecordTooLarge,
    /// Persisting the joined entry `Context` failed permanent store encoding or round-trip checks.
    #[verin(wire = "invalid_record")]
    InvalidRecord,
}

/// Closed classification of a non-success `Job` termination reason.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FailureKind {
    /// Target capability returned a runtime error.
    #[verin(wire = "capability_error")]
    CapabilityError,
    /// Output failed validation rules.
    #[verin(wire = "validation_rejected")]
    ValidationRejected,
    /// Execution exceeded its timeout bound.
    #[verin(wire = "timed_out")]
    TimedOut,
    /// Execution terminated due to cancellation.
    #[verin(wire = "cancelled")]
    Cancelled,
}

/// Closed error classification when constructing a [`RetryWitnessId`] outside `1..=9223372036854775807`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RetryWitnessIdError {
    /// Raw value was zero, violating non-zero layout bounds.
    #[verin(wire = "zero")]
    Zero,
    /// Raw value exceeded `9_223_372_036_854_775_807` (`i64::MAX`).
    #[verin(wire = "exceeds_max")]
    ExceedsMax,
    /// Text input could not be parsed as an unsigned 64-bit integer.
    #[verin(wire = "invalid_syntax")]
    InvalidSyntax,
}

impl core::error::Error for RetryWitnessIdError {}

/// Bounded positive identifier for a retry-authorization witness in `1..=9223372036854775807`.
///
/// Backed by [`NonZeroU64`] so zero is unrepresentable in layout representation and
/// `Option<RetryWitnessId>` occupies the exact same 8 bytes as `u64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RetryWitnessId(NonZeroU64);

const _: () = assert!(core::mem::size_of::<RetryWitnessId>() == core::mem::size_of::<u64>());
const _: () =
    assert!(core::mem::size_of::<Option<RetryWitnessId>>() == core::mem::size_of::<u64>());

impl RetryWitnessId {
    /// Maximum representable [`RetryWitnessId`] (`9223372036854775807`, `i64::MAX`).
    pub const MAX: Self = Self::const_new::<9_223_372_036_854_775_807>();

    /// Construct a validated [`RetryWitnessId`] at compile time in `1..=9223372036854775807`.
    #[inline]
    #[must_use]
    pub const fn const_new<const N: u64>() -> Self {
        const {
            match Self::try_new(N) {
                Ok(id) => id,
                Err(_) => {
                    core::panic!("RetryWitnessId constant must be in 1..=9223372036854775807")
                }
            }
        }
    }

    /// Construct a [`RetryWitnessId`] when `raw` lies in `1..=9223372036854775807`.
    ///
    /// # Errors
    ///
    /// Returns [`RetryWitnessIdError::Zero`] when `raw == 0` or
    /// [`RetryWitnessIdError::ExceedsMax`] when `raw > 9_223_372_036_854_775_807`.
    #[inline]
    pub const fn try_new(raw: u64) -> Result<Self, RetryWitnessIdError> {
        if raw > 9_223_372_036_854_775_807 {
            return Err(RetryWitnessIdError::ExceedsMax);
        }
        match NonZeroU64::new(raw) {
            Some(nz) => Ok(Self(nz)),
            None => Err(RetryWitnessIdError::Zero),
        }
    }

    /// Return the underlying raw `u64` value in `1..=9223372036854775807`.
    #[inline]
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0.get()
    }

    /// Return the underlying [`NonZeroU64`] value.
    #[inline]
    #[must_use]
    pub const fn as_non_zero(self) -> NonZeroU64 {
        self.0
    }
}

impl fmt::Display for RetryWitnessId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for RetryWitnessId {
    type Err = RetryWitnessIdError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        raw.parse::<u64>().map_err(|_| RetryWitnessIdError::InvalidSyntax).and_then(Self::try_new)
    }
}

impl TryFrom<u64> for RetryWitnessId {
    type Error = RetryWitnessIdError;

    #[inline]
    fn try_from(raw: u64) -> Result<Self, Self::Error> {
        Self::try_new(raw)
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for RetryWitnessId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_u64().serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for RetryWitnessId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = u64::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

/// Closed classification of accepted [`RetrySafetyEvidence`] sources.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RetrySafetyKind {
    /// Attestation grounded in typed idempotency or pure operation semantics.
    #[verin(wire = "typed_semantics")]
    TypedSemantics,
    /// Attestation grounded in an explicit authorization policy rule.
    #[verin(wire = "explicit_policy")]
    ExplicitPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case", deny_unknown_fields))]
enum RetrySafetyWitness {
    TypedSemantics(RetryWitnessId),
    ExplicitPolicy(RetryWitnessId),
}

/// Typed retry-authorization attestation recorded in the causal `EventLog`
/// before retrying an `InDoubt` `Job`.
///
/// Callers must supply a bounded typed-semantics or policy [`RetryWitnessId`];
/// a raw boolean or zero identifier cannot construct this type. The kernel
/// records and audits this attestation in the causal log rather than verifying
/// external worker idempotency itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct RetrySafetyEvidence {
    witness: RetrySafetyWitness,
}

const _: () = assert!(
    core::mem::size_of::<Option<RetrySafetyEvidence>>()
        == core::mem::size_of::<RetrySafetyEvidence>()
);

impl RetrySafetyEvidence {
    /// Construct an attestation grounded in typed operation semantics.
    #[inline]
    #[must_use]
    pub const fn typed_semantics(witness_id: RetryWitnessId) -> Self {
        Self { witness: RetrySafetyWitness::TypedSemantics(witness_id) }
    }

    /// Construct an attestation grounded in an explicit retry policy.
    #[inline]
    #[must_use]
    pub const fn explicit_policy(witness_id: RetryWitnessId) -> Self {
        Self { witness: RetrySafetyWitness::ExplicitPolicy(witness_id) }
    }

    /// Return the [`RetrySafetyKind`] of this attestation.
    #[inline]
    #[must_use]
    pub const fn kind(self) -> RetrySafetyKind {
        match self.witness {
            RetrySafetyWitness::TypedSemantics(_) => RetrySafetyKind::TypedSemantics,
            RetrySafetyWitness::ExplicitPolicy(_) => RetrySafetyKind::ExplicitPolicy,
        }
    }

    /// Return the bounded [`RetryWitnessId`] recorded in this attestation.
    #[inline]
    #[must_use]
    pub const fn witness_id(self) -> RetryWitnessId {
        match self.witness {
            RetrySafetyWitness::TypedSemantics(id) | RetrySafetyWitness::ExplicitPolicy(id) => id,
        }
    }
}

impl fmt::Display for RetrySafetyEvidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.kind().as_str(), self.witness_id())
    }
}

verin::verus! {
    impl ArtifactDigest {
        /// Return the leading ASCII hexadecimal byte of this validated [`ArtifactDigest`].
        ///
        /// Verus proves panic-free indexing and lowercase hexadecimal membership
        /// with zero preconditions.
        #[inline]
        #[must_use]
        pub fn first_hex_byte(&self) -> (out: u8)
            ensures
                out == self@[0],
                self@.len() == 32,
                self@ == vstd::utf8::encode_utf8(self.spec_chars()),
                forall|i: vstd::prelude::int| 0 <= i < self@.len() ==> (
                    (b'0' <= #[trigger] self@[i] && self@[i] <= b'9')
                        || (b'a' <= self@[i] && self@[i] <= b'f')
                ),
                (b'0' <= out && out <= b'9') || (b'a' <= out && out <= b'f'),
        {
            self.as_str().as_bytes()[0]
        }
    }

    impl SessionId {
        /// Return the underlying raw `u64` value in `1..=9223372036854775807`.
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 9_223_372_036_854_775_807,
        {
            *self.as_inner()
        }
    }

    impl RevisionId {
        /// Return the underlying raw `u64` value in `1..=9223372036854775807`.
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 9_223_372_036_854_775_807,
        {
            *self.as_inner()
        }

        /// Specification predicate: `true` when a strictly greater `RevisionId` exists.
        pub open spec fn spec_has_next(self) -> bool {
            self@ < 9_223_372_036_854_775_807
        }

        /// Return `true` when at least one strictly greater `RevisionId` exists.
        #[inline]
        #[must_use]
        pub const fn has_next(self) -> (out: bool)
            ensures
                out == self.spec_has_next(),
        {
            self.as_u64() < 9_223_372_036_854_775_807
        }

        /// Return the next strictly greater `RevisionId`, or `None` at [`Self::MAX`].
        #[inline]
        #[must_use]
        pub fn next(self) -> (out: Option<Self>)
            ensures
                self.spec_has_next() <==> out is Some,
                out matches Some(next) ==> (next@ == self@ + 1 && next@ <= 9_223_372_036_854_775_807),
                out is None ==> self@ == 9_223_372_036_854_775_807,
        {
            let raw = self.as_u64();
            if raw < 9_223_372_036_854_775_807 {
                Self::try_new(raw + 1).ok()
            } else {
                None
            }
        }
    }

    impl JobId {
        /// Return the underlying raw `u64` value in `1..=9223372036854775807`.
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 9_223_372_036_854_775_807,
        {
            *self.as_inner()
        }
    }

    impl ScopeInstanceId {
        /// Return the underlying raw `u64` value in `1..=9223372036854775807`.
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 9_223_372_036_854_775_807,
        {
            *self.as_inner()
        }
    }

    impl CapabilityId {
        /// Return the underlying raw `u16` value in `1..=65535`.
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                1 <= out && out <= 65_535,
        {
            *self.as_inner()
        }

        /// Clamp `raw` into the valid positive capability domain `1..=65535`.
        #[inline]
        #[must_use]
        pub const fn saturating_from_u16(raw: u16) -> (out: Self)
            ensures
                raw == 0 ==> out@ == 1,
                raw >= 1 ==> out@ == raw,
        {
            match Self::try_new(raw) {
                Ok(id) => id,
                Err(_) => Self::const_new::<1>(),
            }
        }
    }

    impl LateNotificationCount {
        /// Return the underlying raw `u8` count in `0..=64`.
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self@,
                out <= 64,
        {
            *self.as_inner()
        }

        /// Return the count as a `usize` in `0..=64`.
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out as int == self@,
                out <= 64,
        {
            *self.as_inner() as usize
        }

        /// Specification predicate: `true` when another late notification fits below the cap (`64`).
        pub open spec fn spec_can_record(self) -> bool {
            self@ < 64
        }

        /// Return `true` when another late notification fits below the per-job cap (`64`).
        #[inline]
        #[must_use]
        pub const fn can_record(self) -> (out: bool)
            ensures
                out == self.spec_can_record(),
        {
            self.as_u8() < 64
        }

        /// Increment the recorded late notification count by `1`, or return `None` at [`Self::MAX`].
        #[inline]
        #[must_use]
        pub fn increment(self) -> (out: Option<Self>)
            ensures
                self.spec_can_record() <==> out is Some,
                out matches Some(next) ==> (next@ == self@ + 1 && next@ <= 64),
                out is None ==> self@ == 64,
        {
            let raw = self.as_u8();
            if raw < 64 {
                Self::try_new(raw + 1).ok()
            } else {
                None
            }
        }
    }

    impl SessionLateNotificationCount {
        /// Return the underlying raw `u16` count in `0..=512`.
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                out <= 512,
        {
            *self.as_inner()
        }

        /// Return the count as a `usize` in `0..=512`.
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out as int == self@,
                out <= 512,
        {
            *self.as_inner() as usize
        }

        /// Specification predicate: `true` when another late notification fits below the session cap (`512`).
        pub open spec fn spec_can_record(self) -> bool {
            self@ < 512
        }

        /// Return `true` when another late notification fits below the session cap (`512`).
        #[inline]
        #[must_use]
        pub const fn can_record(self) -> (out: bool)
            ensures
                out == self.spec_can_record(),
        {
            self.as_u16() < 512
        }

        /// Increment the session-wide late notification count by `1`, or return `None` at [`Self::MAX`].
        #[inline]
        #[must_use]
        pub fn increment(self) -> (out: Option<Self>)
            ensures
                self.spec_can_record() <==> out is Some,
                out matches Some(next) ==> (next@ == self@ + 1 && next@ <= 512),
                out is None ==> self@ == 512,
        {
            let raw = self.as_u16();
            if raw < 512 {
                Self::try_new(raw + 1).ok()
            } else {
                None
            }
        }
    }

    impl RetryEvidenceCount {
        /// Return the underlying raw `u8` count in `0..=16`.
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self@,
                out <= 16,
        {
            *self.as_inner()
        }

        /// Return the count as a `usize` in `0..=16`.
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out as int == self@,
                out <= 16,
        {
            *self.as_inner() as usize
        }

        /// Specification predicate: `true` when another retry-evidence record fits below the cap (`16`).
        pub open spec fn spec_can_record(self) -> bool {
            self@ < 16
        }

        /// Return `true` when another retry-evidence record fits below the per-job cap (`16`).
        #[inline]
        #[must_use]
        pub const fn can_record(self) -> (out: bool)
            ensures
                out == self.spec_can_record(),
        {
            self.as_u8() < 16
        }

        /// Increment the recorded retry-evidence count by `1`, or return `None` at [`Self::MAX`].
        #[inline]
        #[must_use]
        pub fn increment(self) -> (out: Option<Self>)
            ensures
                self.spec_can_record() <==> out is Some,
                out matches Some(next) ==> (next@ == self@ + 1 && next@ <= 16),
                out is None ==> self@ == 16,
        {
            let raw = self.as_u8();
            if raw < 16 {
                Self::try_new(raw + 1).ok()
            } else {
                None
            }
        }
    }

    impl ScopeOutputState {
        /// Specification predicate: `true` when this `ScopeInstance` has returned its `exit` output.
        pub open spec fn spec_is_returned(self) -> bool {
            matches!(self, ScopeOutputState::Returned)
        }

        /// Return `true` when this `ScopeInstance` has returned its `exit` output.
        #[inline]
        #[must_use]
        pub const fn is_returned(self) -> (out: bool)
            ensures
                out == self.spec_is_returned(),
        {
            matches!(self, Self::Returned)
        }
    }

    impl ScopeDrainState {
        /// Specification predicate: `true` when zero remaining work exists in this `ScopeInstance`.
        pub open spec fn spec_is_drained(self) -> bool {
            matches!(self, ScopeDrainState::Drained)
        }

        /// Return `true` when zero remaining work exists in this `ScopeInstance`.
        #[inline]
        #[must_use]
        pub const fn is_drained(self) -> (out: bool)
            ensures
                out == self.spec_is_drained(),
        {
            matches!(self, Self::Drained)
        }
    }

    impl ExpansionState {
        /// Specification predicate: `true` when this expansion has reached a terminal resolution.
        pub open spec fn spec_is_resolved(self) -> bool {
            matches!(self, ExpansionState::Admitted | ExpansionState::Rejected)
        }

        /// Return `true` when this expansion has reached `Admitted` or `Rejected`.
        #[inline]
        #[must_use]
        pub const fn is_resolved(self) -> (out: bool)
            ensures
                out == self.spec_is_resolved(),
        {
            matches!(self, Self::Admitted | Self::Rejected)
        }

        /// Return `true` when this expansion is still awaiting admission or rejection.
        #[inline]
        #[must_use]
        pub const fn is_pending(self) -> (out: bool)
            ensures
                out == !self.spec_is_resolved(),
        {
            !self.is_resolved()
        }
    }

    impl SpliceAdmissibility {
        /// Specification predicate: `true` when the pending `Splice` is structurally admissible.
        pub open spec fn spec_is_admissible(self) -> bool {
            matches!(self, SpliceAdmissibility::Admissible)
        }

        /// Return `true` when the pending `Splice` satisfies all structural bounds.
        #[inline]
        #[must_use]
        pub const fn is_admissible(self) -> (out: bool)
            ensures
                out == self.spec_is_admissible(),
        {
            matches!(self, Self::Admissible)
        }
    }

    impl JobPhase {
        /// Specification predicate: `true` when this phase holds one admission capacity unit.
        pub open spec fn spec_is_admitted(self) -> bool {
            matches!(
                self,
                JobPhase::Submitted
                    | JobPhase::Running
                    | JobPhase::InDoubt
                    | JobPhase::CancelObserved
            )
        }

        /// Specification predicate: `true` when this phase is non-terminal.
        pub open spec fn spec_is_open(self) -> bool {
            matches!(
                self,
                JobPhase::Created
                    | JobPhase::Submitted
                    | JobPhase::Running
                    | JobPhase::InDoubt
                    | JobPhase::CancelObserved
            )
        }

        /// Return `true` when this phase holds one admission capacity unit.
        ///
        /// Admitted phases are `Submitted`, `Running`, `InDoubt`, and `CancelObserved`.
        #[inline]
        #[must_use]
        pub const fn is_admitted(self) -> (out: bool)
            ensures
                out == self.spec_is_admitted(),
        {
            matches!(
                self,
                Self::Submitted | Self::Running | Self::InDoubt | Self::CancelObserved
            )
        }

        /// Return `true` when this phase is non-terminal (`Created` through `CancelObserved`).
        #[inline]
        #[must_use]
        pub const fn is_open(self) -> (out: bool)
            ensures
                out == self.spec_is_open(),
        {
            matches!(
                self,
                Self::Created
                    | Self::Submitted
                    | Self::Running
                    | Self::InDoubt
                    | Self::CancelObserved
            )
        }

        /// Return `true` when this phase is terminal (`Succeeded`, `Failed`, `Cancelled`, or `Retried`).
        #[inline]
        #[must_use]
        pub const fn is_terminal(self) -> (out: bool)
            ensures
                out == !self.spec_is_open(),
        {
            !self.is_open()
        }
    }

    /// Wall-clock timestamp expressed in milliseconds since
    /// `1970-01-01T00:00:00Z` for durable cross-restart `Job` deadlines.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct EpochMillis {
        millis: u64,
    }

    impl EpochMillis {
        /// Spec accessor for the underlying millisecond timestamp value.
        pub closed spec fn spec_millis(self) -> u64 {
            self.millis
        }

        /// Construct an [`EpochMillis`] from raw milliseconds since `1970-01-01T00:00:00Z`.
        #[inline]
        #[must_use]
        pub const fn from_millis(millis: u64) -> (out: Self)
            ensures
                out.spec_millis() == millis,
        {
            Self { millis }
        }

        /// Return the underlying milliseconds since `1970-01-01T00:00:00Z`.
        #[inline]
        #[must_use]
        pub const fn as_millis(self) -> (out: u64)
            ensures
                out == self.spec_millis(),
        {
            self.millis
        }

        /// Advance this timestamp by `delta_ms` milliseconds, saturating at `u64::MAX`.
        #[inline]
        #[must_use]
        pub const fn saturating_add_millis(self, delta_ms: u64) -> (out: Self)
            ensures
                out.spec_millis() >= self.spec_millis(),
                if (self.spec_millis() as int) + (delta_ms as int) <= u64::MAX as int {
                    out.spec_millis() as int == (self.spec_millis() as int) + (delta_ms as int)
                } else {
                    out.spec_millis() == u64::MAX
                },
        {
            if self.millis > u64::MAX - delta_ms {
                Self { millis: u64::MAX }
            } else {
                Self { millis: self.millis + delta_ms }
            }
        }

        /// Return `true` if and only if this timestamp has reached or passed `deadline`.
        #[inline]
        #[must_use]
        pub const fn has_reached(self, deadline: Self) -> (out: bool)
            ensures
                out == (self.spec_millis() >= deadline.spec_millis()),
        {
            self.millis >= deadline.millis
        }
    }
}

impl EpochMillis {
    /// Zero wall-clock timestamp origin (`1970-01-01T00:00:00Z`, `0 ms`).
    pub const ZERO: Self = Self::from_millis(0);
}

#[cfg(feature = "serde")]
impl serde::Serialize for EpochMillis {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_u64(self.as_millis())
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for EpochMillis {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        u64::deserialize(deserializer).map(Self::from_millis)
    }
}

#[cfg(test)]
#[path = "../tests/unit/domain.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/domain.rs"]
mod proptests;
