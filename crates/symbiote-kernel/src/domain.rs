//! Bounded `verin` domain types, closed sets, and retry-authorization attestations for `symbiote-kernel`.

use core::fmt;
use core::num::{NonZeroU8, NonZeroU16, NonZeroU64};
use core::str::FromStr;

use symbiote_context::ContextId;
use symbiote_event_log::EventId;
use symbiote_petri::{ColoredToken, GuardTag, SpliceError};
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, SpecBitAnd, View, int, nat, old};

/// Bounded identifier for a top-level `Session` in `1..=9223372036854775807`.
///
/// Backed by [`NonZeroU64`] so `0` is unrepresentable in layout and
/// `Option<SessionId>` carries zero size overhead.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(NonZeroU64);

const _: () =
    assert!(core::mem::size_of::<Option<SessionId>>() == core::mem::size_of::<SessionId>());

/// Closed lifecycle state of one `Session` threaded through the shared `WorkflowNet`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SessionStatus {
    /// Active `Session` permitted to materialize `Transition`s, submit `Job`s, and advance its head `ContextId`.
    #[verin(wire = "active")]
    Active,
    /// Terminal `Session` that reached root `exit` with all work drained and completed cleanly.
    #[verin(wire = "completed")]
    Completed,
    /// Terminal `Session` cancelled without disturbing sibling `Session`s in the shared `WorkflowNet`.
    #[verin(wire = "cancelled")]
    Cancelled,
}

/// Closed set of supported content-addressed artifact digest algorithms.
///
/// - [`DigestAlgorithm::Fnv1a128`]: legacy non-cryptographic 128-bit FNV-1a
///   retained for backward-compatible reads of historical `FormatVersion`
///   v0/v1/v2 artifacts and non-adversarial internal deduplication.
/// - [`DigestAlgorithm::Sha256`]: cryptographic FIPS 180-4 256-bit SHA-256
///   providing collision resistance for untrusted plan text and external
///   provider outputs.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DigestAlgorithm {
    /// Legacy non-cryptographic 128-bit FNV-1a (`fnv1a128:<32-hex>` or bare `<32-hex>`).
    #[verin(wire = "fnv1a128")]
    Fnv1a128,
    /// Cryptographic FIPS 180-4 256-bit SHA-256 (`sha256:<64-hex>`).
    #[verin(wire = "sha256")]
    Sha256,
}

impl DigestAlgorithm {
    /// Return the canonical wire prefix including trailing `:` for this algorithm.
    #[inline]
    #[must_use]
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::Fnv1a128 => "fnv1a128:",
            Self::Sha256 => "sha256:",
        }
    }
}

/// Closed error classification when validating an [`ArtifactDigest`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ArtifactDigestError {
    /// Digest used an unknown or unsupported algorithm prefix before `:`.
    #[verin(wire = "unknown_algorithm")]
    UnknownAlgorithm,
    /// Digest hexadecimal payload had an invalid byte length for its algorithm.
    #[verin(wire = "invalid_length")]
    InvalidLength,
    /// Digest hexadecimal payload contained a non-lowercase-hexadecimal byte.
    #[verin(wire = "invalid_hex")]
    InvalidHex,
}

impl core::error::Error for ArtifactDigestError {}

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

/// Constant-time equality comparison over fixed 64-byte hexadecimal SHA-256 digests.
#[inline]
#[must_use]
fn constant_time_eq_64(lhs: &[u8; 64], rhs: &[u8; 64]) -> bool {
    let mut diff = 0u8;
    for (&left, &right) in lhs.iter().zip(rhs.iter()) {
        diff |= core::hint::black_box(left ^ right);
    }
    core::hint::black_box(diff) == 0
}

impl ArtifactDigest {
    /// Compute the legacy unlabeled 128-bit FNV-1a [`ArtifactDigest`] of `bytes`.
    ///
    /// Retained for backward compatibility with existing `FormatVersion` v0/v1/v2
    /// fixtures and non-adversarial callers. For untrusted plan text or external
    /// provider outputs, prefer [`Self::sha256_from_bytes`].
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactDigestError`] if the computed hexadecimal string
    /// violates digest domain invariants.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ArtifactDigestError> {
        Self::try_new(fnv1a_128_hex(bytes))
    }

    /// Compute an explicitly algorithm-labeled legacy 128-bit FNV-1a
    /// [`ArtifactDigest`] (`fnv1a128:<32-hex>`) of `bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactDigestError`] if the computed hexadecimal string
    /// violates digest domain invariants.
    pub fn fnv1a128_from_bytes(bytes: &[u8]) -> Result<Self, ArtifactDigestError> {
        let mut labeled = String::with_capacity(41);
        labeled.push_str(DigestAlgorithm::Fnv1a128.prefix());
        labeled.push_str(&fnv1a_128_hex(bytes));
        Self::try_new(labeled)
    }

    /// Compute an explicitly algorithm-labeled cryptographic FIPS 180-4 SHA-256
    /// [`ArtifactDigest`] (`sha256:<64-hex>`) of `bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactDigestError`] if the computed hexadecimal string
    /// violates digest domain invariants.
    pub fn sha256_from_bytes(bytes: &[u8]) -> Result<Self, ArtifactDigestError> {
        let mut labeled = String::with_capacity(71);
        labeled.push_str(DigestAlgorithm::Sha256.prefix());
        labeled.push_str(&crate::sha256::sha256_hex(bytes));
        Self::try_new(labeled)
    }

    /// Compute an explicitly algorithm-labeled [`ArtifactDigest`] of `bytes`
    /// using the selected [`DigestAlgorithm`].
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactDigestError`] if the computed hexadecimal string
    /// violates digest domain invariants.
    pub fn from_bytes_with_algorithm(
        algorithm: DigestAlgorithm,
        bytes: &[u8],
    ) -> Result<Self, ArtifactDigestError> {
        match algorithm {
            DigestAlgorithm::Fnv1a128 => Self::fnv1a128_from_bytes(bytes),
            DigestAlgorithm::Sha256 => Self::sha256_from_bytes(bytes),
        }
    }

    /// Borrow the lowercase hexadecimal payload portion of this [`ArtifactDigest`],
    /// excluding any leading `<algorithm>:` prefix.
    #[inline]
    #[must_use]
    pub fn hex_str(&self) -> &str {
        match self.raw.len() {
            32 => self.raw.as_str(),
            41 => &self.raw[9..],
            _ => &self.raw[7..],
        }
    }

    /// Verify that `bytes` matches this content-addressed [`ArtifactDigest`]
    /// under its declared [`DigestAlgorithm`].
    ///
    /// Uses FIPS 180-4 SHA-256 with constant-time byte comparison for
    /// [`DigestAlgorithm::Sha256`] and 128-bit FNV-1a for
    /// [`DigestAlgorithm::Fnv1a128`].
    #[must_use]
    pub fn verify_bytes(&self, bytes: &[u8]) -> bool {
        match self.algorithm() {
            DigestAlgorithm::Sha256 => {
                let computed = crate::sha256::sha256_hex_bytes(bytes);
                let mut expected = [0u8; 64];
                expected.copy_from_slice(self.hex_str().as_bytes());
                constant_time_eq_64(&expected, &computed)
            }
            DigestAlgorithm::Fnv1a128 => self.hex_str() == fnv1a_128_hex(bytes),
        }
    }

    /// Return the cross-platform portable on-disk filename for this [`ArtifactDigest`].
    ///
    /// Preserves legacy unlabeled digests verbatim (`<32-hex>`) and encodes
    /// algorithm-labeled digests with `_` instead of `:` (`fnv1a128_<32-hex>`,
    /// `sha256_<64-hex>`) so filenames remain valid across POSIX, macOS, and
    /// Windows filesystems and never collide with `-` temporary-file delimiters.
    #[must_use]
    pub fn storage_file_name(&self) -> String {
        if self.is_labeled() {
            format!("{}_{}", self.algorithm().as_str(), self.hex_str())
        } else {
            self.raw.clone()
        }
    }

    /// Parse a portable on-disk filename produced by [`Self::storage_file_name`]
    /// back into its canonical [`ArtifactDigest`].
    ///
    /// Fails closed on raw `:` separators, unknown algorithm prefixes, wrong
    /// hex lengths, and non-lowercase-hex bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactDigestError`] if `name` is not a valid portable digest
    /// filename.
    pub fn from_storage_file_name(name: &str) -> Result<Self, ArtifactDigestError> {
        if name.as_bytes().contains(&b':') {
            return Err(ArtifactDigestError::UnknownAlgorithm);
        }
        match name.split_once('_') {
            Some((prefix, hex)) => Self::try_new(format!("{prefix}:{hex}")),
            None => Self::try_new(name.to_owned()),
        }
    }
}

impl Clone for ArtifactDigest {
    #[inline]
    fn clone(&self) -> Self {
        Self { raw: self.raw.clone() }
    }
}

impl PartialOrd for ArtifactDigest {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ArtifactDigest {
    #[inline]
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.raw.cmp(&other.raw)
    }
}

impl fmt::Display for ArtifactDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

impl FromStr for ArtifactDigest {
    type Err = ArtifactDigestError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::try_new(raw.to_owned())
    }
}

impl TryFrom<String> for ArtifactDigest {
    type Error = ArtifactDigestError;

    #[inline]
    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::try_new(raw)
    }
}

impl TryFrom<&str> for ArtifactDigest {
    type Error = ArtifactDigestError;

    #[inline]
    fn try_from(raw: &str) -> Result<Self, Self::Error> {
        Self::try_new(raw.to_owned())
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for ArtifactDigest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for ArtifactDigest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

/// Bounded positive run salt in `1..=9223372036854775807` disambiguating
/// independent runs that share identical `SessionId`, `WorkflowNet`, and
/// initial `Context`.
///
/// Backed by [`NonZeroU64`] so `0` is unrepresentable in layout and
/// `Option<SessionRunSalt>` carries zero size overhead.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionRunSalt(NonZeroU64);

const _: () = assert!(
    core::mem::size_of::<Option<SessionRunSalt>>() == core::mem::size_of::<SessionRunSalt>()
);

/// Bounded identifier for a `Revision` of a `WorkflowNet` in `1..=9223372036854775807`.
///
/// Backed by [`NonZeroU64`] so `0` is unrepresentable in layout and
/// `Option<RevisionId>` carries zero size overhead.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RevisionId(NonZeroU64);

const _: () =
    assert!(core::mem::size_of::<Option<RevisionId>>() == core::mem::size_of::<RevisionId>());

/// Bounded identifier for a materialized `Job` in `1..=9223372036854775807`.
///
/// Backed by [`NonZeroU64`] so `0` is unrepresentable in layout and
/// `Option<JobId>` carries zero size overhead.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobId(NonZeroU64);

const _: () = assert!(core::mem::size_of::<Option<JobId>>() == core::mem::size_of::<JobId>());

impl JobId {
    /// Maximum representable [`JobId`] (`9223372036854775807`, `i64::MAX`).
    pub const MAX: Self = Self::const_new::<MAX_JOB_ID>();
}

/// Bounded identifier for an isolated `ScopeInstance` in `1..=9223372036854775807`.
///
/// Backed by [`NonZeroU64`] so `0` is unrepresentable in layout and
/// `Option<ScopeInstanceId>` carries zero size overhead.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScopeInstanceId(NonZeroU64);

const _: () = assert!(
    core::mem::size_of::<Option<ScopeInstanceId>>() == core::mem::size_of::<ScopeInstanceId>()
);

/// Bounded identifier for an atomic capability in `1..=65535`.
///
/// Backed by [`NonZeroU16`] so `0` is unrepresentable in layout and
/// `Option<CapabilityId>` carries zero size overhead.
#[verin::domain(1..=65535)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CapabilityId(NonZeroU16);

const _: () =
    assert!(core::mem::size_of::<Option<CapabilityId>>() == core::mem::size_of::<CapabilityId>());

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

/// Maximum accepted `Fact::RetryEvidenceRecorded` facts permitted in one doubt episode of a `Job`.
///
/// Entering a new doubt resets the per-doubt budget to zero because evidence from an earlier
/// doubt cannot authorize a later retry. `EventLog` capacity bounds total events across doubts.
pub const MAX_RETRY_EVIDENCE_PER_JOB: usize = 16;

/// Bounded count of accepted retry-safety evidence records in the current doubt of one `Job` in `0..=16`.
#[verin::domain(0..=16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RetryEvidenceCount(u8);

impl RetryEvidenceCount {
    /// Zero recorded retry-safety evidence attestations.
    pub const ZERO: Self = Self::const_new::<0>();

    /// Maximum permitted retry-safety evidence attestations in one doubt of a `Job` (`16`).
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
    /// Terminal phase for an `InDoubt` or `Failed` `Job` replaced by a fresh retry `Job`.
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

/// Bounded positive identifier for a retry-authorization witness in `1..=9223372036854775807`.
///
/// Backed by [`NonZeroU64`] so zero is unrepresentable in layout representation and
/// `Option<RetryWitnessId>` occupies the exact same 8 bytes as `u64`.
#[verin::domain(1..=9_223_372_036_854_775_807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RetryWitnessId(NonZeroU64);

const _: () = assert!(core::mem::size_of::<RetryWitnessId>() == core::mem::size_of::<u64>());
const _: () = assert!(
    core::mem::size_of::<Option<RetryWitnessId>>() == core::mem::size_of::<RetryWitnessId>()
);

impl RetryWitnessId {
    /// Maximum representable [`RetryWitnessId`] (`9223372036854775807`, `i64::MAX`).
    pub const MAX: Self = Self::const_new::<9_223_372_036_854_775_807>();
}

impl From<JobId> for RetryWitnessId {
    #[inline]
    fn from(job_id: JobId) -> Self {
        Self::from_job_id(job_id)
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
    impl DigestAlgorithm {
        /// Specification predicate: `true` when this algorithm provides
        /// cryptographic collision resistance.
        pub open spec fn spec_is_cryptographic(self) -> bool {
            matches!(self, DigestAlgorithm::Sha256)
        }

        /// Return `true` when this [`DigestAlgorithm`] is cryptographic (`Sha256`).
        #[inline]
        #[must_use]
        pub const fn is_cryptographic(self) -> (out: bool)
            ensures
                out == self.spec_is_cryptographic(),
        {
            matches!(self, Self::Sha256)
        }

        /// Specification hexadecimal payload byte length (`32` or `64`).
        pub open spec fn spec_hex_len(self) -> usize {
            match self {
                DigestAlgorithm::Fnv1a128 => 32usize,
                DigestAlgorithm::Sha256 => 64usize,
            }
        }

        /// Return the lowercase hexadecimal payload byte length (`32` for
        /// `Fnv1a128`, `64` for `Sha256`).
        #[inline]
        #[must_use]
        pub const fn hex_len(self) -> (out: usize)
            ensures
                out == self.spec_hex_len(),
                out == 32 || out == 64,
        {
            match self {
                Self::Fnv1a128 => 32,
                Self::Sha256 => 64,
            }
        }

        /// Specification prefix byte length including trailing `:` (`9` or `7`).
        pub open spec fn spec_prefix_len(self) -> usize {
            match self {
                DigestAlgorithm::Fnv1a128 => 9usize,
                DigestAlgorithm::Sha256 => 7usize,
            }
        }

        /// Return the algorithm prefix byte length including trailing `:` (`9`
        /// for `fnv1a128:`, `7` for `sha256:`).
        #[inline]
        #[must_use]
        pub const fn prefix_len(self) -> (out: usize)
            ensures
                out == self.spec_prefix_len(),
                out == 7 || out == 9,
        {
            match self {
                Self::Fnv1a128 => 9,
                Self::Sha256 => 7,
            }
        }

        /// Return the exact total byte length of an algorithm-labeled digest
        /// (`41` for `fnv1a128:<32-hex>`, `71` for `sha256:<64-hex>`).
        #[inline]
        #[must_use]
        pub const fn labeled_len(self) -> (out: usize)
            ensures
                out == self.spec_prefix_len() + self.spec_hex_len(),
                out == 41 || out == 71,
        {
            self.prefix_len() + self.hex_len()
        }
    }

    /// Spec predicate: `true` iff `b` is a lowercase ASCII hexadecimal byte (`0-9`, `a-f`).
    pub open spec fn spec_is_lower_hex_byte(b: u8) -> bool {
        (b'0' <= b && b <= b'9') || (b'a' <= b && b <= b'f')
    }

    /// Spec predicate: `true` iff every byte in `bytes[start..end]` is lowercase ASCII hex.
    pub open spec fn spec_slice_is_lower_hex(bytes: Seq<u8>, start: int, end: int) -> bool {
        0 <= start
            && start <= end
            && end <= bytes.len()
            && forall|i: int| start <= i < end ==> spec_is_lower_hex_byte(#[trigger] bytes[i])
    }

    /// Spec predicate: `true` iff `bytes` begins with `"sha256:"`.
    pub open spec fn spec_starts_with_sha256_prefix(bytes: Seq<u8>) -> bool {
        bytes.len() >= 7
            && bytes[0] == b's'
            && bytes[1] == b'h'
            && bytes[2] == b'a'
            && bytes[3] == b'2'
            && bytes[4] == b'5'
            && bytes[5] == b'6'
            && bytes[6] == b':'
    }

    /// Spec predicate: `true` iff `bytes` begins with `"fnv1a128:"`.
    pub open spec fn spec_starts_with_fnv1a128_prefix(bytes: Seq<u8>) -> bool {
        bytes.len() >= 9
            && bytes[0] == b'f'
            && bytes[1] == b'n'
            && bytes[2] == b'v'
            && bytes[3] == b'1'
            && bytes[4] == b'a'
            && bytes[5] == b'1'
            && bytes[6] == b'2'
            && bytes[7] == b'8'
            && bytes[8] == b':'
    }

    /// Spec predicate: `true` iff `bytes` is a legacy unlabeled 32-byte hex FNV-1a-128 digest.
    pub open spec fn spec_is_legacy_fnv1a128_digest(bytes: Seq<u8>) -> bool {
        bytes.len() == 32 && spec_slice_is_lower_hex(bytes, 0, 32)
    }

    /// Spec predicate: `true` iff `bytes` is a labeled `"fnv1a128:"` + 32-byte hex digest.
    pub open spec fn spec_is_labeled_fnv1a128_digest(bytes: Seq<u8>) -> bool {
        bytes.len() == 41
            && spec_starts_with_fnv1a128_prefix(bytes)
            && spec_slice_is_lower_hex(bytes, 9, 41)
    }

    /// Spec predicate: `true` iff `bytes` is a labeled `"sha256:"` + 64-byte hex digest.
    pub open spec fn spec_is_labeled_sha256_digest(bytes: Seq<u8>) -> bool {
        bytes.len() == 71
            && spec_starts_with_sha256_prefix(bytes)
            && spec_slice_is_lower_hex(bytes, 7, 71)
    }

    /// Spec predicate: `true` iff `bytes` matches any accepted [`ArtifactDigest`] grammar.
    pub open spec fn spec_valid_artifact_digest_bytes(bytes: Seq<u8>) -> bool {
        spec_is_legacy_fnv1a128_digest(bytes)
            || spec_is_labeled_fnv1a128_digest(bytes)
            || spec_is_labeled_sha256_digest(bytes)
    }

    /// Specification of checking the digits of an `algorithm` digest that start at `start`.
    pub open spec fn spec_digest_payload_check(
        bytes: Seq<u8>,
        start: int,
        algorithm: DigestAlgorithm,
    ) -> Result<DigestAlgorithm, ArtifactDigestError> {
        let len = start + algorithm.spec_hex_len();
        if bytes.len() != len {
            Err(ArtifactDigestError::InvalidLength)
        } else if !spec_slice_is_lower_hex(bytes, start, len) {
            Err(ArtifactDigestError::InvalidHex)
        } else {
            Ok(algorithm)
        }
    }

    /// Specification of validating `bytes` as an [`ArtifactDigest`], including which error is
    /// reported: an unknown algorithm before a wrong length, and that before a wrong digit.
    pub open spec fn spec_artifact_digest_check(
        bytes: Seq<u8>,
    ) -> Result<DigestAlgorithm, ArtifactDigestError> {
        if forall|j: int| 0 <= j < bytes.len() ==> #[trigger] bytes[j] != b':' {
            spec_digest_payload_check(bytes, 0, DigestAlgorithm::Fnv1a128)
        } else if spec_starts_with_sha256_prefix(bytes) {
            spec_digest_payload_check(bytes, 7, DigestAlgorithm::Sha256)
        } else if spec_starts_with_fnv1a128_prefix(bytes) {
            spec_digest_payload_check(bytes, 9, DigestAlgorithm::Fnv1a128)
        } else {
            Err(ArtifactDigestError::UnknownAlgorithm)
        }
    }

    fn find_colon(bytes: &[u8]) -> (out: Option<usize>)
        ensures
            match out {
                Some(idx) => {
                    idx < bytes@.len()
                        && bytes@[idx as int] == b':'
                        && forall|j: int| 0 <= j < idx ==> #[trigger] bytes@[j] != b':'
                }
                None => forall|j: int| 0 <= j < bytes@.len() ==> #[trigger] bytes@[j] != b':',
            },
    {
        let mut idx: usize = 0;
        while idx < bytes.len()
            invariant
                0 <= idx <= bytes@.len(),
                forall|j: int| 0 <= j < idx ==> #[trigger] bytes@[j] != b':',
            decreases bytes@.len() - idx,
        {
            if bytes[idx] == b':' {
                return Some(idx);
            }
            idx += 1;
        }
        None
    }

    fn match_prefix_bytes(bytes: &[u8], expected: &[u8]) -> (out: bool)
        requires
            bytes@.len() >= expected@.len(),
        ensures
            out <==> forall|k: int|
                0 <= k < expected@.len() ==> #[trigger] bytes@[k] == expected@[k],
    {
        let mut k: usize = 0;
        while k < expected.len()
            invariant
                0 <= k <= expected@.len(),
                expected@.len() <= bytes@.len(),
                forall|j: int| 0 <= j < k ==> #[trigger] bytes@[j] == expected@[j],
            decreases expected@.len() - k,
        {
            if bytes[k] != expected[k] {
                return false;
            }
            k += 1;
        }
        true
    }

    fn check_lower_hex_range(bytes: &[u8], start: usize, end: usize) -> (out: bool)
        requires
            start <= end,
            end <= bytes@.len(),
        ensures
            out <==> spec_slice_is_lower_hex(bytes@, start as int, end as int),
    {
        let mut idx: usize = start;
        while idx < end
            invariant
                start <= idx <= end,
                end <= bytes@.len(),
                forall|j: int|
                    start <= j < idx ==> spec_is_lower_hex_byte(#[trigger] bytes@[j]),
            decreases end - idx,
        {
            let b = bytes[idx];
            #[expect(
                clippy::manual_range_contains,
                reason = "Verus exec proof verifies explicit ASCII byte bounds directly"
            )]
            let is_hex = (b'0' <= b && b <= b'9') || (b'a' <= b && b <= b'f');
            if !is_hex {
                return false;
            }
            idx += 1;
        }
        true
    }

    fn validate_artifact_digest_bytes(
        bytes: &[u8],
    ) -> (out: Result<DigestAlgorithm, ArtifactDigestError>)
        ensures
            out == spec_artifact_digest_check(bytes@),
            out == Ok(DigestAlgorithm::Sha256) <==> spec_is_labeled_sha256_digest(bytes@),
            out == Ok(DigestAlgorithm::Fnv1a128)
                <==> (spec_is_legacy_fnv1a128_digest(bytes@)
                    || spec_is_labeled_fnv1a128_digest(bytes@)),
            out is Ok <==> spec_valid_artifact_digest_bytes(bytes@),
    {
        match find_colon(bytes) {
            None => {
                if bytes.len() != 32 {
                    return Err(ArtifactDigestError::InvalidLength);
                }
                if !check_lower_hex_range(bytes, 0, 32) {
                    return Err(ArtifactDigestError::InvalidHex);
                }
                Ok(DigestAlgorithm::Fnv1a128)
            }
            Some(colon) => {
                #[expect(
                    clippy::byte_char_slices,
                    reason = "explicit byte array exposes per-index byte constants to Verus"
                )]
                let sha256_prefix: [u8; 7] = [b's', b'h', b'a', b'2', b'5', b'6', b':'];
                #[expect(
                    clippy::byte_char_slices,
                    reason = "explicit byte array exposes per-index byte constants to Verus"
                )]
                let fnv_prefix: [u8; 9] =
                    [b'f', b'n', b'v', b'1', b'a', b'1', b'2', b'8', b':'];
                if colon == 6 && match_prefix_bytes(bytes, &sha256_prefix) {
                    if bytes.len() != 71 {
                        return Err(ArtifactDigestError::InvalidLength);
                    }
                    if !check_lower_hex_range(bytes, 7, 71) {
                        return Err(ArtifactDigestError::InvalidHex);
                    }
                    Ok(DigestAlgorithm::Sha256)
                } else if colon == 8 && match_prefix_bytes(bytes, &fnv_prefix) {
                    if bytes.len() != 41 {
                        return Err(ArtifactDigestError::InvalidLength);
                    }
                    if !check_lower_hex_range(bytes, 9, 41) {
                        return Err(ArtifactDigestError::InvalidHex);
                    }
                    Ok(DigestAlgorithm::Fnv1a128)
                } else {
                    proof {
                        if spec_starts_with_sha256_prefix(bytes@) {
                            assert(bytes@[6] == b':');
                            assert(colon == 6);
                            assert(forall|k: int|
                                0 <= k < sha256_prefix@.len()
                                    ==> #[trigger] bytes@[k] == sha256_prefix@[k]);
                        }
                        if spec_starts_with_fnv1a128_prefix(bytes@) {
                            assert(bytes@[8] == b':');
                            assert(colon == 8);
                            assert(forall|k: int|
                                0 <= k < fnv_prefix@.len()
                                    ==> #[trigger] bytes@[k] == fnv_prefix@[k]);
                        }
                    }
                    Err(ArtifactDigestError::UnknownAlgorithm)
                }
            }
        }
    }

    /// Content-addressed artifact digest supporting algorithm-labeled
    /// cryptographic SHA-256 (`sha256:<64-hex>`), algorithm-labeled legacy
    /// FNV-1a-128 (`fnv1a128:<32-hex>`), and legacy bare FNV-1a-128 (`<32-hex>`).
    ///
    /// Unknown algorithm prefixes, unlabeled 64-byte digests, wrong hex lengths,
    /// and non-lowercase-hexadecimal bytes fail closed at construction.
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct ArtifactDigest {
        raw: String,
    }

    #[cfg(verus_keep_ghost)]
    impl View for ArtifactDigest {
        type V = Seq<u8>;

        closed spec fn view(&self) -> Seq<u8> {
            vstd::utf8::encode_utf8(self.raw@)
        }
    }

    impl ArtifactDigest {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            spec_valid_artifact_digest_bytes(vstd::utf8::encode_utf8(self.raw@))
        }

        /// Ghost character sequence underlying this [`ArtifactDigest`].
        pub closed spec fn spec_chars(&self) -> Seq<char> {
            self.raw@
        }

        /// Validate `raw` and construct a bounded [`ArtifactDigest`].
        ///
        /// Accepts:
        /// - `<32-lowercase-hex>` (legacy unlabeled FNV-1a-128)
        /// - `fnv1a128:<32-lowercase-hex>` (algorithm-labeled FNV-1a-128)
        /// - `sha256:<64-lowercase-hex>` (algorithm-labeled cryptographic SHA-256)
        ///
        /// # Errors
        ///
        /// Returns [`ArtifactDigestError::UnknownAlgorithm`] for unrecognized
        /// prefixes, [`ArtifactDigestError::InvalidLength`] for wrong payload
        /// byte length, or [`ArtifactDigestError::InvalidHex`] for uppercase or
        /// non-hexadecimal bytes.
        pub fn try_new(raw: String) -> (out: Result<Self, ArtifactDigestError>)
            ensures
                match out {
                    Ok(valid) => {
                        spec_valid_artifact_digest_bytes(vstd::utf8::encode_utf8(raw@))
                            && valid@ == vstd::utf8::encode_utf8(raw@)
                            && valid.spec_chars() == raw@
                    }
                    Err(error) => {
                        !spec_valid_artifact_digest_bytes(vstd::utf8::encode_utf8(raw@))
                            && spec_artifact_digest_check(vstd::utf8::encode_utf8(raw@))
                                == Err::<DigestAlgorithm, _>(error)
                    }
                },
        {
            #[expect(
                clippy::redundant_as_str,
                reason = "Verus vstd specifies str::as_bytes rather than String::as_bytes"
            )]
            let bytes = raw.as_str().as_bytes();
            match validate_artifact_digest_bytes(bytes) {
                Ok(_) => Ok(Self { raw }),
                Err(err) => Err(err),
            }
        }

        /// Borrow the validated canonical wire string representation.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                out@ == self.spec_chars(),
                spec_valid_artifact_digest_bytes(vstd::utf8::encode_utf8(out@)),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.raw.as_str()
        }

        /// Borrow the underlying validated `String`.
        #[inline]
        #[must_use]
        pub fn as_inner(&self) -> (out: &String)
            ensures
                out@ == self.spec_chars(),
                vstd::utf8::encode_utf8(out@) == self@,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            &self.raw
        }

        /// Consume this [`ArtifactDigest`] and return the underlying validated `String`.
        #[inline]
        #[must_use]
        pub fn into_inner(self) -> (out: String)
            ensures
                out@ == self.spec_chars(),
                vstd::utf8::encode_utf8(out@) == self@,
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            self.raw
        }

        /// Return the closed [`DigestAlgorithm`] of this validated [`ArtifactDigest`].
        #[inline]
        #[must_use]
        pub fn algorithm(&self) -> (out: DigestAlgorithm)
            ensures
                out == DigestAlgorithm::Sha256 <==> spec_is_labeled_sha256_digest(self@),
                out == DigestAlgorithm::Fnv1a128
                    <==> (spec_is_legacy_fnv1a128_digest(self@)
                        || spec_is_labeled_fnv1a128_digest(self@)),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            if self.as_str().len() == 71 {
                DigestAlgorithm::Sha256
            } else {
                DigestAlgorithm::Fnv1a128
            }
        }

        /// Return `true` when this [`ArtifactDigest`] carries an explicit
        /// `<algorithm>:` prefix (`fnv1a128:` or `sha256:`), and `false` for
        /// legacy bare 32-hex FNV-1a-128 digests.
        #[inline]
        #[must_use]
        pub fn is_labeled(&self) -> (out: bool)
            ensures
                out <==> (spec_is_labeled_fnv1a128_digest(self@)
                    || spec_is_labeled_sha256_digest(self@)),
                !out <==> spec_is_legacy_fnv1a128_digest(self@),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.as_str().len() != 32
        }

        /// Return `true` when this [`ArtifactDigest`] uses a cryptographic
        /// [`DigestAlgorithm`] (`Sha256`).
        #[inline]
        #[must_use]
        pub fn is_cryptographic(&self) -> (out: bool)
            ensures
                out <==> spec_is_labeled_sha256_digest(self@),
        {
            self.algorithm().is_cryptographic()
        }

        /// Return the leading ASCII hexadecimal byte of this validated [`ArtifactDigest`]'s
        /// hexadecimal payload (skipping any `<algorithm>:` prefix).
        ///
        /// Verus proves panic-free indexing and lowercase hexadecimal membership
        /// with zero preconditions.
        #[inline]
        #[must_use]
        pub fn first_hex_byte(&self) -> (out: u8)
            ensures
                spec_is_legacy_fnv1a128_digest(self@) ==> out == self@[0],
                spec_is_labeled_fnv1a128_digest(self@) ==> out == self@[9],
                spec_is_labeled_sha256_digest(self@) ==> out == self@[7],
                self@ == vstd::utf8::encode_utf8(self.spec_chars()),
                spec_is_lower_hex_byte(out),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            let bytes = self.as_str().as_bytes();
            let offset: usize = match bytes.len() {
                32 => 0,
                41 => 9,
                _ => 7,
            };
            bytes[offset]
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
            self.as_inner().get()
        }

        /// Validate `raw` (`1..=9223372036854775807`) and construct a [`SessionId`].
        #[inline]
        #[must_use]
        pub fn try_from_u64(raw: u64) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= 9_223_372_036_854_775_807) <==> out is Some,
                out matches Some(id) ==> id@ == raw,
        {
            let nz = NonZeroU64::new(raw)?;
            Self::try_new(nz).ok()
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
            self.as_inner().get()
        }

        /// Validate `raw` (`1..=9223372036854775807`) and construct a [`RevisionId`].
        #[inline]
        #[must_use]
        pub fn try_from_u64(raw: u64) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= 9_223_372_036_854_775_807) <==> out is Some,
                out matches Some(id) ==> id@ == raw,
        {
            let nz = NonZeroU64::new(raw)?;
            Self::try_new(nz).ok()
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
                Self::try_from_u64(raw + 1)
            } else {
                None
            }
        }
    }

    /// Maximum raw [`JobId`] value (`9_223_372_036_854_775_807`, `i64::MAX`).
    pub const MAX_JOB_ID: u64 = 9_223_372_036_854_775_807;

    impl JobId {
        /// Prove from [`JobId`]'s `#[verifier::type_invariant]` that every valid
        /// [`JobId`] lies in `1..=MAX_JOB_ID`.
        pub proof fn lemma_domain_bounds(tracked &self)
            ensures
                1 <= self@ && self@ <= MAX_JOB_ID as int,
        {
            vstd::prelude::use_type_invariant(self);
        }

        /// Return the underlying raw `u64` value in `1..=9223372036854775807`.
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= MAX_JOB_ID,
        {
            self.as_inner().get()
        }

        /// Validate `raw` (`1..=9223372036854775807`) and construct a [`JobId`].
        #[inline]
        #[must_use]
        pub fn try_from_u64(raw: u64) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= MAX_JOB_ID) <==> out is Some,
                out matches Some(id) ==> id@ == raw,
        {
            let nz = NonZeroU64::new(raw)?;
            Self::try_new(nz).ok()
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
            self.as_inner().get()
        }

        /// Validate `raw` (`1..=9223372036854775807`) and construct a [`ScopeInstanceId`].
        #[inline]
        #[must_use]
        pub fn try_from_u64(raw: u64) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= 9_223_372_036_854_775_807) <==> out is Some,
                out matches Some(id) ==> id@ == raw,
        {
            let nz = NonZeroU64::new(raw)?;
            Self::try_new(nz).ok()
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
            self.as_inner().get()
        }

        /// Validate `raw` (`1..=65535`) and construct a [`CapabilityId`].
        #[inline]
        #[must_use]
        pub fn try_from_u16(raw: u16) -> (out: Option<Self>)
            ensures
                (raw >= 1) <==> out is Some,
                out matches Some(id) ==> id@ == raw,
        {
            let nz = NonZeroU16::new(raw)?;
            Self::try_new(nz).ok()
        }

        /// Clamp `raw` into the valid positive capability domain `1..=65535`.
        #[inline]
        #[must_use]
        pub fn saturating_from_u16(raw: u16) -> (out: Self)
            ensures
                raw == 0 ==> out@ == 1,
                raw >= 1 ==> out@ == raw,
        {
            match Self::try_from_u16(raw) {
                Some(id) => id,
                None => Self::const_new::<1>(),
            }
        }
    }

    impl RetryWitnessId {
        /// Return the underlying raw `u64` value in `1..=9223372036854775807`.
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 9_223_372_036_854_775_807,
        {
            self.as_inner().get()
        }

        /// Validate `raw` (`1..=9223372036854775807`) and construct a [`RetryWitnessId`].
        #[inline]
        #[must_use]
        pub fn try_from_u64(raw: u64) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= 9_223_372_036_854_775_807) <==> out is Some,
                out matches Some(id) ==> id@ == raw,
        {
            let nz = NonZeroU64::new(raw)?;
            Self::try_new(nz).ok()
        }

        /// Construct a [`RetryWitnessId`] from an arbitrary 64-bit hash or seed
        /// by masking to 63 bits (`hash & 0x7fff_ffff_ffff_ffff`) and mapping
        /// zero to `1`.
        ///
        /// Verus proves that the output always lies in `1..=9223372036854775807`
        /// and equals `1` when the low 63 bits of `hash` are zero.
        #[inline]
        #[must_use]
        pub fn from_masked_u64(hash: u64) -> (out: Self)
            ensures
                1 <= out@ && out@ <= 9_223_372_036_854_775_807,
                out@ == if (hash & 0x7fff_ffff_ffff_ffffu64) == 0 {
                    1int
                } else {
                    (hash & 0x7fff_ffff_ffff_ffffu64) as int
                },
        {
            let masked = hash & 0x7fff_ffff_ffff_ffffu64;
            proof {
                assert(masked <= 9_223_372_036_854_775_807u64) by (bit_vector)
                    requires
                        masked == (hash & 0x7fff_ffff_ffff_ffffu64);
            }
            match Self::try_from_u64(masked) {
                Some(id) => id,
                None => Self::const_new::<1>(),
            }
        }

        /// Convert a validated [`JobId`] into a [`RetryWitnessId`] preserving its
        /// exact positive 63-bit numeric value (`1..=9223372036854775807`).
        #[inline]
        #[must_use]
        pub fn from_job_id(job_id: JobId) -> (out: Self)
            ensures
                out@ == job_id@,
                1 <= out@ && out@ <= 9_223_372_036_854_775_807,
        {
            let raw = job_id.as_u64();
            proof {
                assert((raw & 0x7fff_ffff_ffff_ffffu64) == raw) by (bit_vector)
                    requires
                        1u64 <= raw && raw <= 9_223_372_036_854_775_807u64;
            }
            Self::from_masked_u64(raw)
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

    /// Data-carrying closed lifecycle state of a materialized `Job`.
    ///
    /// Encodes phase, in-doubt provenance, cooperative cancellation correlation,
    /// and acknowledged cancellation bounding deadline in one algebraic type so
    /// illegal combinations (such as retrying a cancel-signalled `InDoubt` `Job`
    /// or acknowledging cancellation without an active `Fact::CancelRequested`)
    /// are unrepresentable.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum JobLifecycle {
        /// Materialized `Job` waiting for submission.
        Created,
        /// Submitted `Job` awaiting running confirmation, carrying any active
        /// `Fact::CancelRequested` `EventId`.
        Submitted {
            /// Active `Fact::CancelRequested` `EventId`, if cancellation was signalled.
            cancel_request: Option<EventId>,
        },
        /// Actively executing `Job`, carrying any active `Fact::CancelRequested` `EventId`.
        Running {
            /// Active `Fact::CancelRequested` `EventId`, if cancellation was signalled.
            cancel_request: Option<EventId>,
        },
        /// Uncertain `Job` carrying its `Fact::JobInDoubt` `EventId` and any active
        /// `Fact::CancelRequested` `EventId`.
        ///
        /// Retry is defined only when `cancel_request` is `None`.
        InDoubt {
            /// Accepted `Fact::JobInDoubt` `EventId` that placed this `Job` in doubt.
            in_doubt_event: EventId,
            /// Active `Fact::CancelRequested` `EventId`, if cancellation was signalled.
            cancel_request: Option<EventId>,
        },
        /// Running `Job` that acknowledged a matching `Fact::CancelRequested` `EventId`,
        /// carrying its `Fact::CancelAcknowledged` `EventId` and optional bounding
        /// wall-clock deadline.
        CancelObserved {
            /// Accepted `Fact::CancelRequested` `EventId` that was acknowledged.
            cancel_event: EventId,
            /// Accepted `Fact::CancelAcknowledged` `EventId`.
            ack_event: EventId,
            /// Optional bounding wall-clock deadline after which an uncompleted
            /// acknowledged cancellation must terminate.
            bounding_deadline: Option<EpochMillis>,
        },
        /// Terminal state for a `Job` that completed with an output `Token`.
        Succeeded {
            /// Prior `Fact::CancelRequested` `EventId` if cancellation raced with completion.
            cancel_request: Option<EventId>,
        },
        /// Terminal state for a `Job` that ended without emitting data tokens.
        Failed {
            /// Prior `Fact::CancelRequested` `EventId` if cancellation was signalled before failure.
            cancel_request: Option<EventId>,
        },
        /// Terminal state for a `Job` that ended due to cancellation.
        Cancelled {
            /// Prior `Fact::CancelRequested` `EventId`, if cancellation was formally signalled.
            cancel_request: Option<EventId>,
        },
        /// Terminal state for an uncancelled `InDoubt` or `Failed` `Job` replaced by a fresh retry `Job`.
        Retried,
    }

    impl JobLifecycle {
        /// Spec projection from this data-carrying lifecycle state to its coarse [`JobPhase`].
        pub open spec fn spec_phase(self) -> JobPhase {
            match self {
                JobLifecycle::Created => JobPhase::Created,
                JobLifecycle::Submitted { .. } => JobPhase::Submitted,
                JobLifecycle::Running { .. } => JobPhase::Running,
                JobLifecycle::InDoubt { .. } => JobPhase::InDoubt,
                JobLifecycle::CancelObserved { .. } => JobPhase::CancelObserved,
                JobLifecycle::Succeeded { .. } => JobPhase::Succeeded,
                JobLifecycle::Failed { .. } => JobPhase::Failed,
                JobLifecycle::Cancelled { .. } => JobPhase::Cancelled,
                JobLifecycle::Retried => JobPhase::Retried,
            }
        }

        /// Project this data-carrying lifecycle state to its coarse wire [`JobPhase`].
        #[inline]
        #[must_use]
        pub const fn phase(self) -> (out: JobPhase)
            ensures
                out == self.spec_phase(),
        {
            match self {
                Self::Created => JobPhase::Created,
                Self::Submitted { .. } => JobPhase::Submitted,
                Self::Running { .. } => JobPhase::Running,
                Self::InDoubt { .. } => JobPhase::InDoubt,
                Self::CancelObserved { .. } => JobPhase::CancelObserved,
                Self::Succeeded { .. } => JobPhase::Succeeded,
                Self::Failed { .. } => JobPhase::Failed,
                Self::Cancelled { .. } => JobPhase::Cancelled,
                Self::Retried => JobPhase::Retried,
            }
        }

        /// Spec predicate: `true` when this lifecycle state holds one admission capacity unit.
        pub open spec fn spec_is_admitted(self) -> bool {
            self.spec_phase().spec_is_admitted()
        }

        /// Return `true` when this lifecycle state holds one admission capacity unit.
        #[inline]
        #[must_use]
        pub const fn is_admitted(self) -> (out: bool)
            ensures
                out == self.spec_is_admitted(),
        {
            self.phase().is_admitted()
        }

        /// Spec predicate: `true` when this lifecycle state is non-terminal.
        pub open spec fn spec_is_open(self) -> bool {
            self.spec_phase().spec_is_open()
        }

        /// Return `true` when this lifecycle state is non-terminal.
        #[inline]
        #[must_use]
        pub const fn is_open(self) -> (out: bool)
            ensures
                out == self.spec_is_open(),
        {
            self.phase().is_open()
        }

        /// Return `true` when this lifecycle state is terminal.
        #[inline]
        #[must_use]
        pub const fn is_terminal(self) -> (out: bool)
            ensures
                out == !self.spec_is_open(),
        {
            !self.is_open()
        }

        /// Spec accessor for the held `Fact::CancelRequested` `EventId`, if any.
        pub open spec fn spec_cancel_requested_event(self) -> Option<EventId> {
            match self {
                JobLifecycle::Created | JobLifecycle::Retried => None,
                JobLifecycle::Submitted { cancel_request }
                | JobLifecycle::Running { cancel_request }
                | JobLifecycle::InDoubt { cancel_request, .. }
                | JobLifecycle::Succeeded { cancel_request }
                | JobLifecycle::Failed { cancel_request }
                | JobLifecycle::Cancelled { cancel_request } => cancel_request,
                JobLifecycle::CancelObserved { cancel_event, .. } => Some(cancel_event),
            }
        }

        /// Return the accepted `Fact::CancelRequested` `EventId` held by this state, if any.
        #[inline]
        #[must_use]
        pub const fn cancel_requested_event(self) -> (out: Option<EventId>)
            ensures
                out == self.spec_cancel_requested_event(),
        {
            match self {
                Self::Created | Self::Retried => None,
                Self::Submitted { cancel_request }
                | Self::Running { cancel_request }
                | Self::InDoubt { cancel_request, .. }
                | Self::Succeeded { cancel_request }
                | Self::Failed { cancel_request }
                | Self::Cancelled { cancel_request } => cancel_request,
                Self::CancelObserved { cancel_event, .. } => Some(cancel_event),
            }
        }

        /// Spec predicate: `true` when this lifecycle state holds a `Fact::CancelRequested` `EventId`.
        pub open spec fn spec_is_cancel_requested(self) -> bool {
            self.spec_cancel_requested_event() is Some
        }

        /// Return `true` when this lifecycle state holds a `Fact::CancelRequested` `EventId`.
        #[inline]
        #[must_use]
        pub const fn is_cancel_requested(self) -> (out: bool)
            ensures
                out == self.spec_is_cancel_requested(),
        {
            self.cancel_requested_event().is_some()
        }

        /// Spec accessor for the `Fact::JobInDoubt` `EventId` when in `InDoubt`.
        pub open spec fn spec_in_doubt_event(self) -> Option<EventId> {
            match self {
                JobLifecycle::InDoubt { in_doubt_event, .. } => Some(in_doubt_event),
                _ => None,
            }
        }

        /// Return the `Fact::JobInDoubt` `EventId` when in `InDoubt`, or `None` otherwise.
        #[inline]
        #[must_use]
        pub const fn in_doubt_event(self) -> (out: Option<EventId>)
            ensures
                out == self.spec_in_doubt_event(),
        {
            match self {
                Self::InDoubt { in_doubt_event, .. } => Some(in_doubt_event),
                _ => None,
            }
        }

        /// Spec accessor for the `Fact::CancelAcknowledged` `EventId` when in `CancelObserved`.
        pub open spec fn spec_cancel_acknowledged_event(self) -> Option<EventId> {
            match self {
                JobLifecycle::CancelObserved { ack_event, .. } => Some(ack_event),
                _ => None,
            }
        }

        /// Return the `Fact::CancelAcknowledged` `EventId` when in `CancelObserved`, or `None` otherwise.
        #[inline]
        #[must_use]
        pub const fn cancel_acknowledged_event(self) -> (out: Option<EventId>)
            ensures
                out == self.spec_cancel_acknowledged_event(),
        {
            match self {
                Self::CancelObserved { ack_event, .. } => Some(ack_event),
                _ => None,
            }
        }

        /// Spec accessor for the bounding deadline when in `CancelObserved`.
        pub open spec fn spec_cancel_observed_deadline(self) -> Option<EpochMillis> {
            match self {
                JobLifecycle::CancelObserved { bounding_deadline, .. } => bounding_deadline,
                _ => None,
            }
        }

        /// Return the optional bounding deadline when in `CancelObserved`, or `None` otherwise.
        #[inline]
        #[must_use]
        pub const fn cancel_observed_deadline(self) -> (out: Option<EpochMillis>)
            ensures
                out == self.spec_cancel_observed_deadline(),
        {
            match self {
                Self::CancelObserved { bounding_deadline, .. } => bounding_deadline,
                _ => None,
            }
        }

        /// Spec predicate: `true` iff this `InDoubt` or `Failed` `Job` has no active cancel signal.
        pub open spec fn spec_can_retry(self) -> bool {
            matches!(self, JobLifecycle::InDoubt { cancel_request: None, .. }
                | JobLifecycle::Failed { cancel_request: None })
        }

        /// Return `true` iff this `InDoubt` or `Failed` `Job` has no active cancel signal.
        #[inline]
        #[must_use]
        pub const fn can_retry(self) -> (out: bool)
            ensures
                out == self.spec_can_retry(),
        {
            matches!(self, Self::InDoubt { cancel_request: None, .. }
                | Self::Failed { cancel_request: None })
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

#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
enum JobLifecycleWire {
    Created {},
    Submitted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancel_request: Option<EventId>,
    },
    Running {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancel_request: Option<EventId>,
    },
    InDoubt {
        in_doubt_event: EventId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancel_request: Option<EventId>,
    },
    CancelObserved {
        cancel_event: EventId,
        ack_event: EventId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bounding_deadline: Option<EpochMillis>,
    },
    Succeeded {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancel_request: Option<EventId>,
    },
    Failed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancel_request: Option<EventId>,
    },
    Cancelled {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancel_request: Option<EventId>,
    },
    Retried {},
}

#[cfg(feature = "serde")]
impl From<JobLifecycle> for JobLifecycleWire {
    fn from(value: JobLifecycle) -> Self {
        match value {
            JobLifecycle::Created => Self::Created {},
            JobLifecycle::Submitted { cancel_request } => Self::Submitted { cancel_request },
            JobLifecycle::Running { cancel_request } => Self::Running { cancel_request },
            JobLifecycle::InDoubt { in_doubt_event, cancel_request } => {
                Self::InDoubt { in_doubt_event, cancel_request }
            }
            JobLifecycle::CancelObserved { cancel_event, ack_event, bounding_deadline } => {
                Self::CancelObserved { cancel_event, ack_event, bounding_deadline }
            }
            JobLifecycle::Succeeded { cancel_request } => Self::Succeeded { cancel_request },
            JobLifecycle::Failed { cancel_request } => Self::Failed { cancel_request },
            JobLifecycle::Cancelled { cancel_request } => Self::Cancelled { cancel_request },
            JobLifecycle::Retried => Self::Retried {},
        }
    }
}

#[cfg(feature = "serde")]
impl From<JobLifecycleWire> for JobLifecycle {
    fn from(wire: JobLifecycleWire) -> Self {
        match wire {
            JobLifecycleWire::Created {} => Self::Created,
            JobLifecycleWire::Submitted { cancel_request } => Self::Submitted { cancel_request },
            JobLifecycleWire::Running { cancel_request } => Self::Running { cancel_request },
            JobLifecycleWire::InDoubt { in_doubt_event, cancel_request } => {
                Self::InDoubt { in_doubt_event, cancel_request }
            }
            JobLifecycleWire::CancelObserved { cancel_event, ack_event, bounding_deadline } => {
                Self::CancelObserved { cancel_event, ack_event, bounding_deadline }
            }
            JobLifecycleWire::Succeeded { cancel_request } => Self::Succeeded { cancel_request },
            JobLifecycleWire::Failed { cancel_request } => Self::Failed { cancel_request },
            JobLifecycleWire::Cancelled { cancel_request } => Self::Cancelled { cancel_request },
            JobLifecycleWire::Retried {} => Self::Retried,
        }
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for JobLifecycle {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        JobLifecycleWire::from(*self).serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for JobLifecycle {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        JobLifecycleWire::deserialize(deserializer).map(Self::from)
    }
}

/// Closed two-state operator admission steering mode persisted in the kernel `EventLog`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CoordinatorSteeringState {
    /// Normal admission mode: ready `Created` `Job`s may be submitted.
    #[default]
    #[verin(wire = "running")]
    Running,
    /// Paused admission mode: in-flight `Job` reports, cancellations, pending `Splice`s,
    /// composite exits/entries, and atomic materializations continue draining while
    /// new `Job` submissions wait until `Command::ResumeAdmissions`.
    #[verin(wire = "paused")]
    Paused,
}

/// Bounded non-empty operator steering guidance text (`1..=4_096` UTF-8 bytes after ASCII trim).
#[verin::domain(normalize(trim_ascii), bytes(1..=4_096))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SteeringGuidance(String);

/// Bounded positive count of pending [`SteeringGuidance`] entries consumed by one
/// `Fact::JobSubmitted` (`1..=64`).
///
/// Backed by [`NonZeroU8`] so zero is unrepresentable in layout representation and
/// `Option<ConsumedGuidanceCount>` occupies the exact same 1 byte as `u8`.
#[verin::domain(1..=64)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConsumedGuidanceCount(NonZeroU8);

const _: () = assert!(core::mem::size_of::<ConsumedGuidanceCount>() == core::mem::size_of::<u8>());
const _: () = assert!(
    core::mem::size_of::<Option<ConsumedGuidanceCount>>()
        == core::mem::size_of::<ConsumedGuidanceCount>()
);

verin::verus! {
    /// Maximum UTF-8 byte length permitted in a single [`SteeringGuidance`] (`4_096`).
    pub const MAX_STEERING_GUIDANCE_BYTES: usize = 4_096;

    /// Maximum number of queued [`SteeringGuidance`] values buffered in one `Session` (`64`).
    pub const MAX_PENDING_STEERING_GUIDANCE: usize = 64;

    impl SessionStatus {
        /// Spec predicate: `true` iff this `Session` is `Active`.
        pub open spec fn spec_is_active(self) -> bool {
            self == SessionStatus::Active
        }

        /// Return `true` when this `Session` is `Active` and may start new work.
        #[inline]
        #[must_use]
        pub const fn is_active(self) -> (out: bool)
            ensures
                out == self.spec_is_active(),
        {
            matches!(self, Self::Active)
        }

        /// Return `true` when this `Session` is terminal (`Completed` or `Cancelled`).
        #[inline]
        #[must_use]
        pub const fn is_terminal(self) -> (out: bool)
            ensures
                out == !self.spec_is_active(),
        {
            !self.is_active()
        }
    }

    /// Formal proof that [`SessionStatus`] cleanly partitions active and terminal `Session` states.
    pub proof fn lemma_session_status_partition(status: SessionStatus)
        ensures
            status.spec_is_active() <==> (status == SessionStatus::Active),
            !status.spec_is_active()
                <==> (status == SessionStatus::Completed || status == SessionStatus::Cancelled),
    {
    }

    impl CoordinatorSteeringState {
        /// Spec predicate returning `true` when this steering mode permits submitting new `Job`s.
        pub open spec fn spec_allows_admissions(self) -> bool {
            self == CoordinatorSteeringState::Running
        }

        /// Return `true` when new `Created` `Job`s may be submitted.
        #[inline]
        #[must_use]
        pub const fn allows_admissions(self) -> (out: bool)
            ensures
                out == self.spec_allows_admissions(),
        {
            matches!(self, Self::Running)
        }

        /// Return `true` when new `Job` admissions are paused.
        #[inline]
        #[must_use]
        pub const fn is_paused(self) -> (out: bool)
            ensures
                out == !self.spec_allows_admissions(),
        {
            matches!(self, Self::Paused)
        }
    }

    /// Formal proof that [`CoordinatorSteeringState::Running`] and
    /// [`CoordinatorSteeringState::Paused`] cleanly partition admission control.
    pub proof fn lemma_steering_state_partition(state: CoordinatorSteeringState)
        ensures
            state.spec_allows_admissions() != (state == CoordinatorSteeringState::Paused),
            CoordinatorSteeringState::Running.spec_allows_admissions(),
            !CoordinatorSteeringState::Paused.spec_allows_admissions(),
    {
    }

    impl ConsumedGuidanceCount {
        /// Return the underlying raw `u8` count in `1..=64`.
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self@,
                1 <= out && out <= 64,
        {
            self.as_inner().get()
        }

        /// Return the underlying count widened to `usize` (`1..=64`).
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@ as usize,
                1 <= out && out <= 64,
        {
            self.as_u8() as usize
        }

        /// Convert a pending guidance queue length (`0..=64`) into `None` when empty or
        /// `Some(ConsumedGuidanceCount)` when `1..=64`, returning `None` out of bounds.
        #[inline]
        #[must_use]
        #[expect(
            clippy::missing_panics_doc,
            reason = "Verus statically proves 1 <= len <= 64 so neither unwrap can panic"
        )]
        #[expect(
            clippy::unwrap_used,
            reason = "Verus statically proves 1 <= len <= 64 so NonZeroU8::new and try_new always succeed"
        )]
        pub fn from_len(len: usize) -> (out: Option<Self>)
            ensures
                (1 <= len && len <= 64) <==> out is Some,
                out matches Some(count) ==> count@ as usize == len,
        {
            if len == 0 || len > 64 {
                return None;
            }
            #[expect(
                clippy::cast_possible_truncation,
                reason = "bounded by `1 <= len <= 64`, verified by Verus"
            )]
            let raw = len as u8;
            let nz = NonZeroU8::new(raw).unwrap();
            Some(Self::try_new(nz).unwrap())
        }
    }

    /// Bounded FIFO queue of unconsumed [`SteeringGuidance`] values (`0..=64`)
    /// enforced by Verus `#[verifier::type_invariant]`.
    #[derive(Debug, PartialEq, Eq)]
    pub struct PendingSteeringGuidance {
        items: Vec<SteeringGuidance>,
    }

    impl PendingSteeringGuidance {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.items@.len() <= MAX_PENDING_STEERING_GUIDANCE
        }

        /// Specification view of the buffered [`SteeringGuidance`] sequence.
        pub closed spec fn spec_items(self) -> Seq<SteeringGuidance> {
            self.items@
        }

        /// Specification predicate: `true` when at least one slot remains below capacity.
        pub open spec fn spec_can_push(self) -> bool {
            self.spec_items().len() < MAX_PENDING_STEERING_GUIDANCE
        }

        /// Construct an empty [`PendingSteeringGuidance`] queue.
        #[inline]
        #[must_use]
        pub const fn new() -> (out: Self)
            ensures
                out.spec_items().len() == 0,
        {
            Self { items: Vec::new() }
        }

        /// Return the current buffered guidance count (`0..=64`).
        #[inline]
        #[must_use]
        pub fn len(&self) -> (out: usize)
            ensures
                out as nat == self.spec_items().len(),
                out <= MAX_PENDING_STEERING_GUIDANCE,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.items.len()
        }

        /// Return `true` when zero guidance entries are buffered.
        #[inline]
        #[must_use]
        pub fn is_empty(&self) -> (out: bool)
            ensures
                out <==> self.spec_items().len() == 0,
        {
            self.len() == 0
        }

        /// Return `true` when another [`SteeringGuidance`] entry fits within [`MAX_PENDING_STEERING_GUIDANCE`].
        #[inline]
        #[must_use]
        pub fn can_push(&self) -> (out: bool)
            ensures
                out == self.spec_can_push(),
                out <==> self.spec_items().len() < MAX_PENDING_STEERING_GUIDANCE,
        {
            self.len() < MAX_PENDING_STEERING_GUIDANCE
        }

        /// Append one [`SteeringGuidance`] entry in FIFO order if below [`MAX_PENDING_STEERING_GUIDANCE`].
        pub fn try_push(&mut self, guidance: SteeringGuidance) -> (out: bool)
            ensures
                out == old(self).spec_can_push(),
                out ==> (
                    final(self).spec_items().len() == old(self).spec_items().len() + 1
                    && final(self).spec_items().len() <= MAX_PENDING_STEERING_GUIDANCE
                ),
                !out ==> final(self).spec_items() == old(self).spec_items(),
        {
            proof {
                vstd::prelude::use_type_invariant(&*self);
            }
            if self.items.len() >= MAX_PENDING_STEERING_GUIDANCE {
                return false;
            }
            let mut owned = Self::new();
            core::mem::swap(self, &mut owned);
            let mut items = owned.items;
            items.push(guidance);
            *self = Self { items };
            true
        }

        /// Borrow the buffered [`SteeringGuidance`] entries in FIFO order.
        #[inline]
        #[must_use]
        pub fn as_slice(&self) -> (out: &[SteeringGuidance])
            ensures
                out@ == self.spec_items(),
                out@.len() <= MAX_PENDING_STEERING_GUIDANCE,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.items.as_slice()
        }

        /// Project the current queue length as `None` (empty) or `Some(ConsumedGuidanceCount)` (`1..=64`).
        #[inline]
        #[must_use]
        pub fn consumed_count(&self) -> (out: Option<ConsumedGuidanceCount>)
            ensures
                (self.spec_items().len() > 0) <==> out is Some,
                out matches Some(count) ==> count@ as nat == self.spec_items().len(),
        {
            ConsumedGuidanceCount::from_len(self.len())
        }

        /// Drain and return all buffered [`SteeringGuidance`] entries in FIFO order, leaving the queue empty.
        pub fn take_all(&mut self) -> (out: Vec<SteeringGuidance>)
            ensures
                out@ == old(self).spec_items(),
                out@.len() <= MAX_PENDING_STEERING_GUIDANCE,
                final(self).spec_items().len() == 0,
        {
            proof {
                vstd::prelude::use_type_invariant(&*self);
            }
            let mut owned = Self::new();
            core::mem::swap(self, &mut owned);
            owned.items
        }
    }
}

impl Default for PendingSteeringGuidance {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for PendingSteeringGuidance {
    #[inline]
    fn clone(&self) -> Self {
        Self { items: self.items.clone() }
    }
}
