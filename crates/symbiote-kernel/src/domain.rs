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
mod tests {
    use core::str::FromStr;

    use symbiote_petri::{PlaceId, SpliceError, TransitionId};
    use verin::ClosedSet;

    use super::{
        CapabilityId, CompositeEntryRejectionReason, EpochMillis, ExpansionState, FailureKind,
        INITIAL_REVISION_ID, JobId, JobPhase, ROOT_SCOPE_ID, RetrySafetyEvidence, RetrySafetyKind,
        RetryWitnessId, RetryWitnessIdError, RevisionId, ScopeDrainState, ScopeInstanceId,
        ScopeOutputState, SessionId, SpliceAdmissibility, SpliceRejectionReason,
    };

    mod epoch_millis {
        use super::EpochMillis;

        mod from_millis {
            use super::EpochMillis;

            #[test]
            fn constructs_zero_and_arbitrary_timestamps() {
                assert_eq!(EpochMillis::ZERO, EpochMillis::from_millis(0));
                assert_eq!(
                    EpochMillis::from_millis(1_700_000_000_000).as_millis(),
                    1_700_000_000_000
                );
                assert_eq!(EpochMillis::from_millis(u64::MAX).as_millis(), u64::MAX);
            }
        }

        mod as_millis {
            use super::EpochMillis;

            #[test]
            fn returns_underlying_millisecond_count() {
                assert_eq!(EpochMillis::ZERO.as_millis(), 0);
                assert_eq!(EpochMillis::from_millis(42).as_millis(), 42);
            }
        }

        mod saturating_add_millis {
            use super::EpochMillis;

            #[test]
            fn advances_timestamp_within_bounds() {
                let start = EpochMillis::from_millis(1_700_000_000_000);
                assert_eq!(
                    start.saturating_add_millis(5_000),
                    EpochMillis::from_millis(1_700_000_005_000)
                );
            }

            #[test]
            fn saturates_at_u64_max_on_overflow() {
                assert_eq!(
                    EpochMillis::from_millis(u64::MAX - 5).saturating_add_millis(10),
                    EpochMillis::from_millis(u64::MAX)
                );
            }
        }

        mod has_reached {
            use super::EpochMillis;

            #[test]
            fn returns_false_strictly_before_deadline() {
                let deadline = EpochMillis::from_millis(1_700_000_005_000);
                assert!(!EpochMillis::from_millis(1_700_000_004_999).has_reached(deadline));
            }

            #[test]
            fn returns_true_at_and_after_deadline() {
                let deadline = EpochMillis::from_millis(1_700_000_005_000);
                assert!(deadline.has_reached(deadline));
                assert!(EpochMillis::from_millis(1_700_000_005_001).has_reached(deadline));
            }
        }

        #[cfg(feature = "serde")]
        mod serde {
            use super::EpochMillis;

            #[test]
            fn roundtrips_as_json_u64() {
                let ts = EpochMillis::from_millis(1_700_000_005_000);
                let json = serde_json::to_string(&ts).ok();
                assert_eq!(json.as_deref(), Some("1700000005000"));
                let decoded: Result<EpochMillis, _> = serde_json::from_str("1700000005000");
                assert_eq!(decoded.ok(), Some(ts));
            }
        }
    }

    const MAX_I64_U64: u64 = 9_223_372_036_854_775_807;

    #[test]
    fn domain_identifiers_enforce_bounds_and_parse() {
        assert_eq!(SessionId::try_new(1).map(SessionId::as_u64), Ok(1));
        assert_eq!(SessionId::try_new(MAX_I64_U64).map(SessionId::as_u64), Ok(MAX_I64_U64));
        assert!(SessionId::try_new(0).is_err());
        assert!(SessionId::try_new(MAX_I64_U64 + 1).is_err());
        assert_eq!(SessionId::from_str("7").map(SessionId::as_u64), Ok(7));
        assert!(SessionId::from_str("0").is_err());
        assert!(SessionId::from_str("bad").is_err());

        assert_eq!(INITIAL_REVISION_ID.as_u64(), 1);
        assert_eq!(RevisionId::try_new(MAX_I64_U64).map(RevisionId::as_u64), Ok(MAX_I64_U64));
        assert!(RevisionId::try_new(0).is_err());
        assert!(RevisionId::try_new(MAX_I64_U64 + 1).is_err());
        assert_eq!(RevisionId::from_str("2").map(RevisionId::as_u64), Ok(2));
        assert!(RevisionId::from_str("0").is_err());
        assert!(RevisionId::from_str("bad").is_err());

        assert_eq!(JobId::try_new(1).map(JobId::as_u64), Ok(1));
        assert_eq!(JobId::try_new(MAX_I64_U64).map(JobId::as_u64), Ok(MAX_I64_U64));
        assert!(JobId::try_new(0).is_err());
        assert!(JobId::try_new(MAX_I64_U64 + 1).is_err());
        assert_eq!(JobId::from_str("3").map(JobId::as_u64), Ok(3));
        assert!(JobId::from_str("0").is_err());
        assert!(JobId::from_str("bad").is_err());

        assert_eq!(ROOT_SCOPE_ID.as_u64(), 1);
        assert_eq!(
            ScopeInstanceId::try_new(MAX_I64_U64).map(ScopeInstanceId::as_u64),
            Ok(MAX_I64_U64)
        );
        assert!(ScopeInstanceId::try_new(0).is_err());
        assert!(ScopeInstanceId::try_new(MAX_I64_U64 + 1).is_err());
        assert_eq!(ScopeInstanceId::from_str("4").map(ScopeInstanceId::as_u64), Ok(4));
        assert!(ScopeInstanceId::from_str("0").is_err());
        assert!(ScopeInstanceId::from_str("bad").is_err());

        assert_eq!(CapabilityId::try_new(1).map(CapabilityId::as_u16), Ok(1));
        assert_eq!(CapabilityId::try_new(u16::MAX).map(CapabilityId::as_u16), Ok(u16::MAX));
        assert!(CapabilityId::try_new(0).is_err());
        assert_eq!(CapabilityId::from_str("5").map(CapabilityId::as_u16), Ok(5));
        assert!(CapabilityId::from_str("0").is_err());
        assert!(CapabilityId::from_str("bad").is_err());

        assert_eq!(super::LateNotificationCount::ZERO.as_u8(), 0);
        assert_eq!(super::LateNotificationCount::ZERO.as_usize(), 0);
        assert!(super::LateNotificationCount::ZERO.can_record());
        assert_eq!(
            super::LateNotificationCount::MAX.as_usize(),
            super::MAX_LATE_NOTIFICATIONS_PER_JOB
        );
        assert!(!super::LateNotificationCount::MAX.can_record());
        assert_eq!(super::LateNotificationCount::MAX.increment(), None);
        assert!(super::LateNotificationCount::try_new(65).is_err());
        assert_eq!(
            super::LateNotificationCount::ZERO.increment().map(super::LateNotificationCount::as_u8),
            Some(1)
        );
    }

    #[test]
    fn job_phase_closed_set_and_predicates() {
        assert_eq!(JobPhase::members().len(), 9);
        for (idx, &phase) in JobPhase::members().iter().enumerate() {
            assert_eq!(phase.index(), idx);
            assert_eq!(*phase.refined_index().as_inner(), idx);
            assert_eq!(JobPhase::verus_from_index(idx), Some(phase));
            assert_eq!(JobPhase::parse(phase.as_str()), Ok(phase));
            assert_eq!(JobPhase::from_str(phase.as_str()), Ok(phase));
            assert_eq!(JobPhase::verus_parse_bytes(phase.as_str().as_bytes()), Some(phase));
            assert_eq!(phase.to_string(), phase.as_str());
            assert_eq!(phase.is_open(), !phase.is_terminal());
        }
        assert_eq!(JobPhase::verus_from_index(9), None);
        assert_eq!(JobPhase::verus_parse_bytes(b"unknown"), None);
        assert!(JobPhase::parse("unknown").is_err());
        assert!(JobPhase::from_str("unknown").is_err());

        assert!(!JobPhase::Created.is_admitted());
        assert!(JobPhase::Created.is_open());
        assert!(JobPhase::Submitted.is_admitted());
        assert!(JobPhase::Running.is_admitted());
        assert!(JobPhase::InDoubt.is_admitted());
        assert!(JobPhase::CancelObserved.is_admitted());
        assert!(!JobPhase::Succeeded.is_admitted());
        assert!(JobPhase::Succeeded.is_terminal());
        assert!(!JobPhase::Failed.is_admitted());
        assert!(JobPhase::Failed.is_terminal());
        assert!(!JobPhase::Cancelled.is_admitted());
        assert!(JobPhase::Cancelled.is_terminal());
        assert!(!JobPhase::Retried.is_admitted());
        assert!(JobPhase::Retried.is_terminal());
    }

    #[test]
    fn scope_output_state_closed_set_and_predicate() {
        assert_eq!(ScopeOutputState::members().len(), 2);
        for (idx, &state) in ScopeOutputState::members().iter().enumerate() {
            assert_eq!(state.index(), idx);
            assert_eq!(*state.refined_index().as_inner(), idx);
            assert_eq!(ScopeOutputState::verus_from_index(idx), Some(state));
            assert_eq!(ScopeOutputState::parse(state.as_str()), Ok(state));
            assert_eq!(ScopeOutputState::from_str(state.as_str()), Ok(state));
            assert_eq!(ScopeOutputState::verus_parse_bytes(state.as_str().as_bytes()), Some(state));
            assert_eq!(state.to_string(), state.as_str());
        }
        assert_eq!(ScopeOutputState::verus_from_index(2), None);
        assert_eq!(ScopeOutputState::verus_parse_bytes(b"unknown"), None);
        assert!(ScopeOutputState::parse("unknown").is_err());
        assert!(ScopeOutputState::from_str("unknown").is_err());
        assert!(!ScopeOutputState::Pending.is_returned());
        assert!(ScopeOutputState::Returned.is_returned());
    }

    #[test]
    fn scope_drain_state_closed_set_and_predicate() {
        assert_eq!(ScopeDrainState::members().len(), 2);
        for (idx, &state) in ScopeDrainState::members().iter().enumerate() {
            assert_eq!(state.index(), idx);
            assert_eq!(*state.refined_index().as_inner(), idx);
            assert_eq!(ScopeDrainState::verus_from_index(idx), Some(state));
            assert_eq!(ScopeDrainState::parse(state.as_str()), Ok(state));
            assert_eq!(ScopeDrainState::from_str(state.as_str()), Ok(state));
            assert_eq!(ScopeDrainState::verus_parse_bytes(state.as_str().as_bytes()), Some(state));
            assert_eq!(state.to_string(), state.as_str());
        }
        assert_eq!(ScopeDrainState::verus_from_index(2), None);
        assert_eq!(ScopeDrainState::verus_parse_bytes(b"unknown"), None);
        assert!(ScopeDrainState::parse("unknown").is_err());
        assert!(ScopeDrainState::from_str("unknown").is_err());
        assert!(!ScopeDrainState::Active.is_drained());
        assert!(ScopeDrainState::Drained.is_drained());
    }

    #[test]
    fn expansion_state_closed_set_and_predicates() {
        assert_eq!(ExpansionState::members().len(), 3);
        for (idx, &state) in ExpansionState::members().iter().enumerate() {
            assert_eq!(state.index(), idx);
            assert_eq!(*state.refined_index().as_inner(), idx);
            assert_eq!(ExpansionState::verus_from_index(idx), Some(state));
            assert_eq!(ExpansionState::parse(state.as_str()), Ok(state));
            assert_eq!(ExpansionState::from_str(state.as_str()), Ok(state));
            assert_eq!(ExpansionState::verus_parse_bytes(state.as_str().as_bytes()), Some(state));
            assert_eq!(state.to_string(), state.as_str());
            assert_eq!(state.is_pending(), !state.is_resolved());
        }
        assert_eq!(ExpansionState::verus_from_index(3), None);
        assert_eq!(ExpansionState::verus_parse_bytes(b"unknown"), None);
        assert!(ExpansionState::parse("unknown").is_err());
        assert!(ExpansionState::from_str("unknown").is_err());
        assert!(ExpansionState::Pending.is_pending());
        assert!(!ExpansionState::Pending.is_resolved());
        assert!(ExpansionState::Admitted.is_resolved());
        assert!(ExpansionState::Rejected.is_resolved());
    }

    #[test]
    fn splice_admissibility_closed_set_and_predicate() {
        assert_eq!(SpliceAdmissibility::members().len(), 2);
        for (idx, &admissibility) in SpliceAdmissibility::members().iter().enumerate() {
            assert_eq!(admissibility.index(), idx);
            assert_eq!(*admissibility.refined_index().as_inner(), idx);
            assert_eq!(SpliceAdmissibility::verus_from_index(idx), Some(admissibility));
            assert_eq!(SpliceAdmissibility::parse(admissibility.as_str()), Ok(admissibility));
            assert_eq!(SpliceAdmissibility::from_str(admissibility.as_str()), Ok(admissibility));
            assert_eq!(
                SpliceAdmissibility::verus_parse_bytes(admissibility.as_str().as_bytes()),
                Some(admissibility)
            );
            assert_eq!(admissibility.to_string(), admissibility.as_str());
        }
        assert_eq!(SpliceAdmissibility::verus_from_index(2), None);
        assert_eq!(SpliceAdmissibility::verus_parse_bytes(b"unknown"), None);
        assert!(SpliceAdmissibility::parse("unknown").is_err());
        assert!(SpliceAdmissibility::from_str("unknown").is_err());
        assert!(SpliceAdmissibility::Admissible.is_admissible());
        assert!(!SpliceAdmissibility::Inadmissible.is_admissible());
    }

    #[test]
    fn splice_rejection_reason_closed_set_and_splice_error_mapping() {
        assert_eq!(
            SpliceRejectionReason::members(),
            &[
                SpliceRejectionReason::UnknownTargetTransition,
                SpliceRejectionReason::PlaceLimitExceeded,
                SpliceRejectionReason::TransitionLimitExceeded,
                SpliceRejectionReason::OutputPortLimitExceeded,
                SpliceRejectionReason::TerminalInDegreeExceeded,
                SpliceRejectionReason::RevisionSpaceExhausted,
                SpliceRejectionReason::InvalidTargetOutputs,
            ]
        );
        assert_eq!(SpliceRejectionReason::RevisionSpaceExhausted.index(), 5);
        assert_eq!(SpliceRejectionReason::InvalidTargetOutputs.index(), 6);
        assert!(RevisionId::const_new::<1>().has_next());
        assert_eq!(RevisionId::const_new::<1>().next(), Some(RevisionId::const_new::<2>()));
        assert!(!RevisionId::MAX.has_next());
        assert_eq!(RevisionId::MAX.next(), None);
        assert_eq!(
            SpliceRejectionReason::RevisionSpaceExhausted.as_str(),
            "revision_space_exhausted"
        );
        assert_eq!(SpliceRejectionReason::InvalidTargetOutputs.as_str(), "invalid_target_outputs");
        for (idx, &reason) in SpliceRejectionReason::members().iter().enumerate() {
            assert_eq!(reason.index(), idx);
            assert_eq!(*reason.refined_index().as_inner(), idx);
            assert_eq!(SpliceRejectionReason::verus_from_index(idx), Some(reason));
            assert_eq!(SpliceRejectionReason::parse(reason.as_str()), Ok(reason));
            assert_eq!(SpliceRejectionReason::from_str(reason.as_str()), Ok(reason));
            assert_eq!(
                SpliceRejectionReason::verus_parse_bytes(reason.as_str().as_bytes()),
                Some(reason)
            );
            assert_eq!(reason.to_string(), reason.as_str());
        }
        assert_eq!(SpliceRejectionReason::verus_from_index(7), None);
        assert_eq!(SpliceRejectionReason::verus_parse_bytes(b"unknown"), None);
        assert!(SpliceRejectionReason::parse("unknown").is_err());
        assert!(SpliceRejectionReason::from_str("unknown").is_err());

        let t1 = TransitionId::const_new::<1>();
        let p1 = PlaceId::const_new::<1>();
        assert_eq!(
            SpliceRejectionReason::from(SpliceError::UnknownTargetTransition(t1)),
            SpliceRejectionReason::UnknownTargetTransition
        );
        assert_eq!(
            SpliceRejectionReason::from(SpliceError::PlaceLimitExceeded {
                total: symbiote_petri::MAX_PLACES + 1,
                max: symbiote_petri::MAX_PLACES,
            }),
            SpliceRejectionReason::PlaceLimitExceeded
        );
        assert_eq!(
            SpliceRejectionReason::from(SpliceError::TransitionLimitExceeded {
                total: symbiote_petri::MAX_TRANSITIONS + 1,
                max: symbiote_petri::MAX_TRANSITIONS,
            }),
            SpliceRejectionReason::TransitionLimitExceeded
        );
        assert_eq!(
            SpliceRejectionReason::from(SpliceError::OutputPortLimitExceeded {
                transition: t1,
                count: 65,
                max: 64,
            }),
            SpliceRejectionReason::OutputPortLimitExceeded
        );
        assert_eq!(
            SpliceRejectionReason::from(SpliceError::TerminalInDegreeExceeded {
                place: p1,
                in_degree: 2,
            }),
            SpliceRejectionReason::TerminalInDegreeExceeded
        );
        assert_eq!(
            SpliceRejectionReason::from(SpliceError::EmptyTargetOutputs),
            SpliceRejectionReason::InvalidTargetOutputs
        );
        assert_eq!(
            SpliceRejectionReason::from(SpliceError::UnknownTargetOutputPlace(p1)),
            SpliceRejectionReason::InvalidTargetOutputs
        );
        assert_eq!(
            SpliceRejectionReason::from(SpliceError::TargetOutputTargetsEntry(p1)),
            SpliceRejectionReason::InvalidTargetOutputs
        );
    }

    #[test]
    fn composite_entry_rejection_reason_closed_set_round_trips() {
        assert_eq!(
            CompositeEntryRejectionReason::members(),
            &[
                CompositeEntryRejectionReason::ContextLimitExceeded,
                CompositeEntryRejectionReason::RecordTooLarge,
                CompositeEntryRejectionReason::InvalidRecord,
            ]
        );
        for (idx, &reason) in CompositeEntryRejectionReason::members().iter().enumerate() {
            assert_eq!(reason.index(), idx);
            assert_eq!(*reason.refined_index().as_inner(), idx);
            assert_eq!(CompositeEntryRejectionReason::verus_from_index(idx), Some(reason));
            assert_eq!(CompositeEntryRejectionReason::parse(reason.as_str()), Ok(reason));
            assert_eq!(CompositeEntryRejectionReason::from_str(reason.as_str()), Ok(reason));
            assert_eq!(
                CompositeEntryRejectionReason::verus_parse_bytes(reason.as_str().as_bytes()),
                Some(reason)
            );
            assert_eq!(reason.to_string(), reason.as_str());
        }
        assert_eq!(CompositeEntryRejectionReason::verus_from_index(3), None);
        assert_eq!(CompositeEntryRejectionReason::verus_parse_bytes(b"unknown"), None);
        assert!(CompositeEntryRejectionReason::parse("unknown").is_err());
        assert!(CompositeEntryRejectionReason::from_str("unknown").is_err());
    }

    #[test]
    fn failure_kind_and_retry_safety_evidence_round_trip() {
        assert_eq!(FailureKind::members().len(), 4);
        for (idx, &kind) in FailureKind::members().iter().enumerate() {
            assert_eq!(kind.index(), idx);
            assert_eq!(*kind.refined_index().as_inner(), idx);
            assert_eq!(FailureKind::verus_from_index(idx), Some(kind));
            assert_eq!(FailureKind::parse(kind.as_str()), Ok(kind));
            assert_eq!(FailureKind::from_str(kind.as_str()), Ok(kind));
            assert_eq!(FailureKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert_eq!(FailureKind::verus_from_index(4), None);
        assert_eq!(FailureKind::verus_parse_bytes(b"other"), None);
        assert!(FailureKind::parse("other").is_err());
        assert!(FailureKind::from_str("other").is_err());

        assert_eq!(RetrySafetyKind::members().len(), 2);
        for (idx, &kind) in RetrySafetyKind::members().iter().enumerate() {
            assert_eq!(kind.index(), idx);
            assert_eq!(*kind.refined_index().as_inner(), idx);
            assert_eq!(RetrySafetyKind::verus_from_index(idx), Some(kind));
            assert_eq!(RetrySafetyKind::parse(kind.as_str()), Ok(kind));
            assert_eq!(RetrySafetyKind::from_str(kind.as_str()), Ok(kind));
            assert_eq!(RetrySafetyKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert_eq!(RetrySafetyKind::verus_from_index(2), None);
        assert_eq!(RetrySafetyKind::verus_parse_bytes(b"other"), None);
        assert!(RetrySafetyKind::parse("other").is_err());
        assert!(RetrySafetyKind::from_str("other").is_err());

        assert_eq!(RetryWitnessIdError::members().len(), 3);
        for (idx, &err) in RetryWitnessIdError::members().iter().enumerate() {
            assert_eq!(err.index(), idx);
            assert_eq!(*err.refined_index().as_inner(), idx);
            assert_eq!(RetryWitnessIdError::verus_from_index(idx), Some(err));
            assert_eq!(RetryWitnessIdError::parse(err.as_str()), Ok(err));
            assert_eq!(RetryWitnessIdError::from_str(err.as_str()), Ok(err));
            assert_eq!(RetryWitnessIdError::verus_parse_bytes(err.as_str().as_bytes()), Some(err));
            assert_eq!(err.to_string(), err.as_str());
        }
        assert_eq!(RetryWitnessIdError::verus_from_index(3), None);
        assert_eq!(RetryWitnessIdError::verus_parse_bytes(b"other"), None);
        assert!(RetryWitnessIdError::parse("other").is_err());
        assert!(RetryWitnessIdError::from_str("other").is_err());

        assert_eq!(RetryWitnessId::try_new(0), Err(RetryWitnessIdError::Zero));
        assert_eq!(RetryWitnessId::try_new(MAX_I64_U64 + 1), Err(RetryWitnessIdError::ExceedsMax));
        assert_eq!(RetryWitnessId::from_str("0"), Err(RetryWitnessIdError::Zero));
        assert_eq!(
            RetryWitnessId::from_str("9223372036854775808"),
            Err(RetryWitnessIdError::ExceedsMax)
        );
        assert_eq!(RetryWitnessId::from_str("bad"), Err(RetryWitnessIdError::InvalidSyntax));
        assert_eq!(RetryWitnessId::try_from(42u64).map(RetryWitnessId::as_u64), Ok(42));
        assert_eq!(RetryWitnessId::from_str("42").map(RetryWitnessId::as_u64), Ok(42));
        assert_eq!(RetryWitnessId::MAX.as_u64(), MAX_I64_U64);
        assert_eq!(RetryWitnessId::const_new::<42>().as_non_zero().get(), 42);
        assert_eq!(RetryWitnessId::const_new::<42>().to_string(), "42");

        let w42 = RetryWitnessId::const_new::<42>();
        let w99 = RetryWitnessId::const_new::<99>();
        let typed = RetrySafetyEvidence::typed_semantics(w42);
        let policy = RetrySafetyEvidence::explicit_policy(w99);
        assert_eq!(typed.kind(), RetrySafetyKind::TypedSemantics);
        assert_eq!(typed.witness_id(), w42);
        assert_eq!(typed.to_string(), "typed_semantics:42");
        assert_eq!(policy.kind(), RetrySafetyKind::ExplicitPolicy);
        assert_eq!(policy.witness_id(), w99);
        assert_eq!(policy.to_string(), "explicit_policy:99");
        assert_ne!(typed, policy);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn domain_types_serde_round_trip() -> Result<(), Box<dyn std::error::Error>> {
        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<11>());
        let json = serde_json::to_string(&evidence)?;
        assert_eq!(json, r#"{"typed_semantics":11}"#);
        let decoded: RetrySafetyEvidence = serde_json::from_str(&json)?;
        assert_eq!(decoded, evidence);

        let policy = RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<7>());
        let policy_json = serde_json::to_string(&policy)?;
        assert_eq!(policy_json, r#"{"explicit_policy":7}"#);
        assert_eq!(serde_json::from_str::<RetrySafetyEvidence>(&policy_json)?, policy);

        assert!(serde_json::from_str::<RetrySafetyEvidence>("true").is_err());
        assert!(serde_json::from_str::<RetrySafetyEvidence>(r#"{"typed_semantics":0}"#).is_err());
        assert!(
            serde_json::from_str::<RetrySafetyEvidence>(
                r#"{"explicit_policy":9223372036854775808}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<RetrySafetyEvidence>(r#"{"TypedSemantics":11}"#).is_err());

        let phase = JobPhase::CancelObserved;
        let phase_json = serde_json::to_string(&phase)?;
        assert_eq!(serde_json::from_str::<JobPhase>(&phase_json)?, phase);

        let output_state = ScopeOutputState::Returned;
        let output_json = serde_json::to_string(&output_state)?;
        assert_eq!(serde_json::from_str::<ScopeOutputState>(&output_json)?, output_state);

        let drain_state = ScopeDrainState::Drained;
        let drain_json = serde_json::to_string(&drain_state)?;
        assert_eq!(serde_json::from_str::<ScopeDrainState>(&drain_json)?, drain_state);

        let expansion_state = ExpansionState::Rejected;
        let expansion_json = serde_json::to_string(&expansion_state)?;
        assert_eq!(serde_json::from_str::<ExpansionState>(&expansion_json)?, expansion_state);

        let admissibility = SpliceAdmissibility::Inadmissible;
        let admissibility_json = serde_json::to_string(&admissibility)?;
        assert_eq!(
            serde_json::from_str::<SpliceAdmissibility>(&admissibility_json)?,
            admissibility
        );

        let rejection_reason = SpliceRejectionReason::PlaceLimitExceeded;
        let rejection_json = serde_json::to_string(&rejection_reason)?;
        assert_eq!(
            serde_json::from_str::<SpliceRejectionReason>(&rejection_json)?,
            rejection_reason
        );

        let composite_reason = CompositeEntryRejectionReason::ContextLimitExceeded;
        let composite_json = serde_json::to_string(&composite_reason)?;
        assert_eq!(
            serde_json::from_str::<CompositeEntryRejectionReason>(&composite_json)?,
            composite_reason
        );
        Ok(())
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn domain_types_expose_json_schema() {
        let cap_schema = schemars::schema_for!(CapabilityId);
        assert!(cap_schema.as_object().is_some());
        let wf_schema = schemars::schema_for!(symbiote_petri::WorkflowNet<CapabilityId, symbiote_petri::GuardTag>);
        assert!(wf_schema.as_object().is_some());
    }

    mod session_run_salt {
        use core::num::NonZeroU64;
        use core::str::FromStr as _;

        use super::super::SessionRunSalt;

        #[test]
        fn accepts_positive_i64_max_range_and_rejects_zero_or_overflow() {
            let one = SessionRunSalt::const_new::<1>();
            assert_eq!(one.as_inner().get(), 1);
            assert_eq!(
                NonZeroU64::new(1).and_then(|nz| SessionRunSalt::try_new(nz).ok()),
                Some(one)
            );
            assert_eq!(SessionRunSalt::from_str("1").ok(), Some(one));
            assert_eq!(one.to_string(), "1");
            assert!(
                NonZeroU64::new(9_223_372_036_854_775_807)
                    .is_some_and(|nz| SessionRunSalt::try_new(nz).is_ok())
            );
            assert!(
                NonZeroU64::new(9_223_372_036_854_775_808)
                    .is_some_and(|nz| SessionRunSalt::try_new(nz).is_err())
            );
            assert!(SessionRunSalt::from_str("0").is_err());

            #[cfg(feature = "serde")]
            {
                let encoded = serde_json::to_string(&one);
                assert!(encoded.is_ok());
                if let Ok(json) = encoded {
                    assert_eq!(serde_json::from_str::<SessionRunSalt>(&json).ok(), Some(one));
                }
                assert!(serde_json::from_str::<SessionRunSalt>("0").is_err());
            }
        }
    }

    mod retry_evidence_count {
        use super::super::{MAX_RETRY_EVIDENCE_PER_JOB, RetryEvidenceCount};

        #[test]
        fn enforces_zero_to_max_bound_and_increment() {
            assert_eq!(RetryEvidenceCount::ZERO.as_u8(), 0);
            assert_eq!(RetryEvidenceCount::ZERO.as_usize(), 0);
            assert!(RetryEvidenceCount::ZERO.can_record());
            assert_eq!(RetryEvidenceCount::MAX.as_usize(), MAX_RETRY_EVIDENCE_PER_JOB);
            assert!(!RetryEvidenceCount::MAX.can_record());
            assert_eq!(RetryEvidenceCount::MAX.increment(), None);
            assert!(RetryEvidenceCount::try_new(17).is_err());

            let mut cur = RetryEvidenceCount::ZERO;
            for expected in 1..=16u8 {
                let next = cur.increment();
                assert_eq!(next.map(RetryEvidenceCount::as_u8), Some(expected));
                if let Some(updated) = next {
                    cur = updated;
                }
            }
            assert_eq!(cur, RetryEvidenceCount::MAX);
            assert_eq!(cur.increment(), None);
        }
    }

    mod session_late_notification_count {
        use super::super::{MAX_LATE_NOTIFICATIONS_PER_SESSION, SessionLateNotificationCount};

        #[test]
        fn enforces_zero_to_max_bound_and_increment() {
            assert_eq!(SessionLateNotificationCount::ZERO.as_u16(), 0);
            assert_eq!(SessionLateNotificationCount::ZERO.as_usize(), 0);
            assert!(SessionLateNotificationCount::ZERO.can_record());
            assert_eq!(
                SessionLateNotificationCount::MAX.as_usize(),
                MAX_LATE_NOTIFICATIONS_PER_SESSION
            );
            assert!(!SessionLateNotificationCount::MAX.can_record());
            assert_eq!(SessionLateNotificationCount::MAX.increment(), None);
            assert!(SessionLateNotificationCount::try_new(513).is_err());

            let mut cur = SessionLateNotificationCount::ZERO;
            for expected in 1..=512u16 {
                let next = cur.increment();
                assert_eq!(next.map(SessionLateNotificationCount::as_u16), Some(expected));
                if let Some(updated) = next {
                    cur = updated;
                }
            }
            assert_eq!(cur, SessionLateNotificationCount::MAX);
            assert_eq!(cur.increment(), None);
        }
    }

    mod splice_rejection_reason {
        use symbiote_petri::{PlaceId, SpliceError, TransitionId};

        use super::super::SpliceRejectionReason;

        mod from_splice_error {
            use super::*;

            #[test]
            fn classifies_every_splice_error_variant_into_its_rejection_reason() {
                let t1 = TransitionId::const_new::<1>();
                let p1 = PlaceId::const_new::<1>();
                assert_eq!(
                    SpliceRejectionReason::from_splice_error(SpliceError::UnknownTargetTransition(
                        t1
                    )),
                    SpliceRejectionReason::UnknownTargetTransition
                );
                assert_eq!(
                    SpliceRejectionReason::from_splice_error(SpliceError::PlaceLimitExceeded {
                        total: symbiote_petri::MAX_PLACES + 1,
                        max: symbiote_petri::MAX_PLACES,
                    }),
                    SpliceRejectionReason::PlaceLimitExceeded
                );
                assert_eq!(
                    SpliceRejectionReason::from_splice_error(
                        SpliceError::TransitionLimitExceeded {
                            total: symbiote_petri::MAX_TRANSITIONS + 1,
                            max: symbiote_petri::MAX_TRANSITIONS,
                        }
                    ),
                    SpliceRejectionReason::TransitionLimitExceeded
                );
                assert_eq!(
                    SpliceRejectionReason::from_splice_error(
                        SpliceError::OutputPortLimitExceeded { transition: t1, count: 65, max: 64 }
                    ),
                    SpliceRejectionReason::OutputPortLimitExceeded
                );
                assert_eq!(
                    SpliceRejectionReason::from_splice_error(
                        SpliceError::TerminalInDegreeExceeded { place: p1, in_degree: 2 }
                    ),
                    SpliceRejectionReason::TerminalInDegreeExceeded
                );
                assert_eq!(
                    SpliceRejectionReason::from_splice_error(SpliceError::EmptyTargetOutputs),
                    SpliceRejectionReason::InvalidTargetOutputs
                );
                assert_eq!(
                    SpliceRejectionReason::from_splice_error(
                        SpliceError::UnknownTargetOutputPlace(p1)
                    ),
                    SpliceRejectionReason::InvalidTargetOutputs
                );
                assert_eq!(
                    SpliceRejectionReason::from_splice_error(
                        SpliceError::TargetOutputTargetsEntry(p1)
                    ),
                    SpliceRejectionReason::InvalidTargetOutputs
                );
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{
        CapabilityId, CompositeEntryRejectionReason, ExpansionState, JobId, RetrySafetyEvidence,
        RetrySafetyKind, RetryWitnessId, RevisionId, ScopeDrainState, ScopeInstanceId,
        ScopeOutputState, SessionId, SpliceAdmissibility, SpliceRejectionReason,
    };

    const MAX_I64_U64: u64 = 9_223_372_036_854_775_807;

    proptest! {
        #[test]
        fn u64_domain_ids_match_positive_i64_range(raw in any::<u64>()) {
            let expected = (1..=MAX_I64_U64).contains(&raw);
            prop_assert_eq!(SessionId::try_new(raw).is_ok(), expected);
            let rev = RevisionId::try_new(raw);
            prop_assert_eq!(rev.is_ok(), expected);
            if let Ok(r) = rev {
                prop_assert_eq!(r.next().map(RevisionId::as_u64), (raw < MAX_I64_U64).then_some(raw + 1));
            }
            prop_assert_eq!(JobId::try_new(raw).is_ok(), expected);
            prop_assert_eq!(ScopeInstanceId::try_new(raw).is_ok(), expected);
        }

        #[test]
        fn capability_id_matches_nonzero_u16(raw in any::<u16>()) {
            prop_assert_eq!(CapabilityId::try_new(raw).is_ok(), raw >= 1);
        }

        #[test]
        fn retry_safety_evidence_preserves_kind_and_id(raw in any::<u64>()) {
            let expected = (1..=MAX_I64_U64).contains(&raw);
            let parsed = RetryWitnessId::try_new(raw);
            prop_assert_eq!(parsed.is_ok(), expected);
            if let Ok(id) = parsed {
                prop_assert_eq!(id.as_u64(), raw);
                let typed = RetrySafetyEvidence::typed_semantics(id);
                prop_assert_eq!(typed.kind(), RetrySafetyKind::TypedSemantics);
                prop_assert_eq!(typed.witness_id(), id);

                let policy = RetrySafetyEvidence::explicit_policy(id);
                prop_assert_eq!(policy.kind(), RetrySafetyKind::ExplicitPolicy);
                prop_assert_eq!(policy.witness_id(), id);
            }
        }

        #[test]
        fn scope_output_state_index_and_predicate_match(idx in 0usize..=4) {
            let parsed = ScopeOutputState::verus_from_index(idx);
            prop_assert_eq!(parsed.is_some(), idx < 2);
            if let Some(state) = parsed {
                prop_assert_eq!(state.is_returned(), state == ScopeOutputState::Returned);
            }
        }

        #[test]
        fn scope_drain_state_index_and_predicate_match(idx in 0usize..=4) {
            let parsed = ScopeDrainState::verus_from_index(idx);
            prop_assert_eq!(parsed.is_some(), idx < 2);
            if let Some(state) = parsed {
                prop_assert_eq!(state.is_drained(), state == ScopeDrainState::Drained);
            }
        }

        #[test]
        fn expansion_state_index_and_predicates_match(idx in 0usize..=5) {
            let parsed = ExpansionState::verus_from_index(idx);
            prop_assert_eq!(parsed.is_some(), idx < 3);
            if let Some(state) = parsed {
                let resolved = matches!(state, ExpansionState::Admitted | ExpansionState::Rejected);
                prop_assert_eq!(state.is_resolved(), resolved);
                prop_assert_eq!(state.is_pending(), !resolved);
            }
        }

        #[test]
        fn splice_admissibility_index_and_predicate_match(idx in 0usize..=4) {
            let parsed = SpliceAdmissibility::verus_from_index(idx);
            prop_assert_eq!(parsed.is_some(), idx < 2);
            if let Some(admissibility) = parsed {
                prop_assert_eq!(
                    admissibility.is_admissible(),
                    admissibility == SpliceAdmissibility::Admissible
                );
            }
        }

        #[test]
        fn splice_rejection_reason_index_round_trips(idx in 0usize..=9) {
            let parsed = SpliceRejectionReason::verus_from_index(idx);
            prop_assert_eq!(parsed.is_some(), idx < 7);
            if let Some(reason) = parsed {
                prop_assert_eq!(
                    SpliceRejectionReason::verus_parse_bytes(reason.as_str().as_bytes()),
                    Some(reason)
                );
            }
        }

        #[test]
        fn composite_entry_rejection_reason_index_round_trips(idx in 0usize..=5) {
            let parsed = CompositeEntryRejectionReason::verus_from_index(idx);
            prop_assert_eq!(parsed.is_some(), idx < 3);
            if let Some(reason) = parsed {
                prop_assert_eq!(
                    CompositeEntryRejectionReason::verus_parse_bytes(reason.as_str().as_bytes()),
                    Some(reason)
                );
            }
        }

        #[test]
        fn late_notification_count_respects_bound_and_increment(raw in any::<u8>()) {
            let parsed = super::LateNotificationCount::try_new(raw);
            prop_assert_eq!(parsed.is_ok(), raw <= 64);
            if let Ok(count) = parsed {
                prop_assert_eq!(count.as_u8(), raw);
                prop_assert_eq!(count.as_usize(), usize::from(raw));
                prop_assert_eq!(count.can_record(), raw < 64);
                prop_assert_eq!(count.increment().map(super::LateNotificationCount::as_u8), (raw < 64).then_some(raw + 1));
            }
        }
    }

    mod session_run_salt {
        use core::num::NonZeroU64;

        use proptest::prelude::*;

        use super::super::SessionRunSalt;

        proptest! {
            #[test]
            fn try_new_matches_bounded_positive_range(raw in 1u64..=u64::MAX) {
                if let Some(nz) = NonZeroU64::new(raw) {
                    let expected_ok = raw <= 9_223_372_036_854_775_807;
                    let parsed = SessionRunSalt::try_new(nz);
                    prop_assert_eq!(parsed.is_ok(), expected_ok);
                    if let Ok(salt) = parsed {
                        prop_assert_eq!(salt.as_inner().get(), raw);
                        #[cfg(feature = "serde")]
                        {
                            let encoded = serde_json::to_string(&salt);
                            prop_assert!(encoded.is_ok());
                            if let Ok(json) = encoded {
                                prop_assert_eq!(
                                    serde_json::from_str::<SessionRunSalt>(&json).ok(),
                                    Some(salt)
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    mod retry_evidence_count {
        use proptest::prelude::*;

        use super::super::RetryEvidenceCount;

        proptest! {
            #[test]
            fn try_new_and_increment_match_bound(raw in any::<u8>()) {
                let parsed = RetryEvidenceCount::try_new(raw);
                prop_assert_eq!(parsed.is_ok(), raw <= 16);
                if let Ok(count) = parsed {
                    prop_assert_eq!(count.as_u8(), raw);
                    prop_assert_eq!(count.as_usize(), usize::from(raw));
                    prop_assert_eq!(count.can_record(), raw < 16);
                    prop_assert_eq!(
                        count.increment().map(RetryEvidenceCount::as_u8),
                        (raw < 16).then_some(raw + 1)
                    );
                }
            }
        }
    }

    mod session_late_notification_count {
        use proptest::prelude::*;

        use super::super::SessionLateNotificationCount;

        proptest! {
            #[test]
            fn try_new_and_increment_match_bound(raw in 0u16..=600) {
                let parsed = SessionLateNotificationCount::try_new(raw);
                prop_assert_eq!(parsed.is_ok(), raw <= 512);
                if let Ok(count) = parsed {
                    prop_assert_eq!(count.as_u16(), raw);
                    prop_assert_eq!(count.as_usize(), usize::from(raw));
                    prop_assert_eq!(count.can_record(), raw < 512);
                    prop_assert_eq!(
                        count.increment().map(SessionLateNotificationCount::as_u16),
                        (raw < 512).then_some(raw + 1)
                    );
                }
            }
        }
    }

    mod epoch_millis {
        use proptest::prelude::*;

        use super::super::EpochMillis;

        mod from_millis {
            use super::*;

            proptest! {
                #[test]
                fn preserves_arbitrary_millisecond_values_and_order(
                    lhs in any::<u64>(),
                    rhs in any::<u64>(),
                ) {
                    let a = EpochMillis::from_millis(lhs);
                    let b = EpochMillis::from_millis(rhs);
                    prop_assert_eq!(a.as_millis(), lhs);
                    prop_assert_eq!(a == EpochMillis::ZERO, lhs == 0);
                    prop_assert_eq!(a.cmp(&b), lhs.cmp(&rhs));
                }
            }
        }

        mod as_millis {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_raw_millisecond_count(raw in any::<u64>()) {
                    let ts = EpochMillis::from_millis(raw);
                    prop_assert_eq!(ts.as_millis(), raw);
                    prop_assert_eq!(EpochMillis::from_millis(ts.as_millis()), ts);
                }
            }
        }

        mod saturating_add_millis {
            use super::*;

            proptest! {
                #[test]
                fn matches_u64_saturating_add(base in any::<u64>(), delta in any::<u64>()) {
                    let ts = EpochMillis::from_millis(base);
                    let out = ts.saturating_add_millis(delta);
                    prop_assert_eq!(out.as_millis(), base.saturating_add(delta));
                    prop_assert!(out.has_reached(ts));
                }
            }
        }

        mod has_reached {
            use super::*;

            proptest! {
                #[test]
                fn matches_total_order_on_millis(lhs in any::<u64>(), rhs in any::<u64>()) {
                    let a = EpochMillis::from_millis(lhs);
                    let b = EpochMillis::from_millis(rhs);
                    prop_assert_eq!(a.has_reached(b), lhs >= rhs);
                }
            }
        }

        #[cfg(feature = "serde")]
        mod serde {
            use super::*;

            proptest! {
                #[test]
                fn roundtrips_any_u64_epoch_millis(raw in any::<u64>()) {
                    let ts = EpochMillis::from_millis(raw);
                    let expected = raw.to_string();
                    let encoded = serde_json::to_string(&ts).ok();
                    prop_assert_eq!(encoded.as_deref(), Some(expected.as_str()));
                    if let Some(json) = encoded {
                        let decoded: Result<EpochMillis, _> = serde_json::from_str(&json);
                        prop_assert_eq!(decoded.ok(), Some(ts));
                    }
                }
            }
        }
    }

    mod splice_rejection_reason {
        use proptest::prelude::*;
        use symbiote_petri::{PlaceId, SpliceError, TransitionId};

        use super::super::SpliceRejectionReason;

        mod from_splice_error {
            use super::*;

            proptest! {
                #[test]
                fn classifies_every_splice_error_variant_deterministically(
                    variant in 0u8..=7u8,
                    id_raw in 1u16..=4096u16,
                    count in 2usize..=512usize,
                ) {
                    let place = PlaceId::try_new(id_raw);
                    let tr = TransitionId::try_new(id_raw);
                    prop_assert!(place.is_ok());
                    prop_assert!(tr.is_ok());
                    if let (Ok(place), Ok(tr)) = (place, tr) {
                        let (err, expected) = match variant {
                            0 => (
                                SpliceError::UnknownTargetTransition(tr),
                                SpliceRejectionReason::UnknownTargetTransition,
                            ),
                            1 => (
                                SpliceError::PlaceLimitExceeded {
                                    total: count,
                                    max: symbiote_petri::MAX_PLACES,
                                },
                                SpliceRejectionReason::PlaceLimitExceeded,
                            ),
                            2 => (
                                SpliceError::TransitionLimitExceeded {
                                    total: count,
                                    max: symbiote_petri::MAX_TRANSITIONS,
                                },
                                SpliceRejectionReason::TransitionLimitExceeded,
                            ),
                            3 => (
                                SpliceError::OutputPortLimitExceeded {
                                    transition: tr,
                                    count,
                                    max: 64,
                                },
                                SpliceRejectionReason::OutputPortLimitExceeded,
                            ),
                            4 => (
                                SpliceError::TerminalInDegreeExceeded { place, in_degree: count },
                                SpliceRejectionReason::TerminalInDegreeExceeded,
                            ),
                            5 => (
                                SpliceError::EmptyTargetOutputs,
                                SpliceRejectionReason::InvalidTargetOutputs,
                            ),
                            6 => (
                                SpliceError::UnknownTargetOutputPlace(place),
                                SpliceRejectionReason::InvalidTargetOutputs,
                            ),
                            _ => (
                                SpliceError::TargetOutputTargetsEntry(place),
                                SpliceRejectionReason::InvalidTargetOutputs,
                            ),
                        };
                        prop_assert_eq!(SpliceRejectionReason::from_splice_error(err), expected);
                        prop_assert_eq!(SpliceRejectionReason::from(err), expected);
                    }
                }
            }
        }
    }
}
