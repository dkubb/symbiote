//! Verus-verified `verin` domain types for `symbiote-runtime`.

use core::fmt;
use core::num::NonZeroU64;

use symbiote_kernel::SessionId;
pub use symbiote_kernel::{
    ArtifactDigest, ArtifactDigestError, SessionRunSalt, SessionRunSaltError, fnv1a_128,
    fnv1a_128_hex,
};
use symbiote_scheduler::BlockedCounts;
#[cfg(verus_keep_ghost)]
use vstd::prelude::{SpecBitOr, SpecBitXor, SpecShl, SpecShr, View, int, nat, old};

/// Closed five-state availability taxonomy for an artifact lookup.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ArtifactStatus {
    /// Artifact bytes are present and valid.
    #[verin(wire = "available")]
    Available,
    /// Artifact cannot be fetched right now; a later lookup may succeed.
    #[verin(wire = "transiently_unavailable")]
    TransientlyUnavailable,
    /// Artifact is permanently absent from storage.
    #[verin(wire = "durably_missing")]
    DurablyMissing,
    /// Stored artifact failed integrity or format validation.
    #[verin(wire = "invalid")]
    Invalid,
    /// Artifact was intentionally removed by redaction policy.
    #[verin(wire = "redacted")]
    Redacted,
}

/// Closed six-state classification of a single `Coordinator::tick` outcome.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TickKind {
    /// One `Fact` was admitted to the `EventLog` and persisted.
    #[verin(wire = "progressed")]
    Progressed,
    /// A worker report failed admission and its `EventId` was persisted as rejected.
    #[verin(wire = "report_refused")]
    ReportRefused,
    /// Root `WorkflowNet` returned exit output and every `ScopeInstance` drained.
    #[verin(wire = "completed")]
    Completed,
    /// Admitted `Job`s or exhausted capacity prevent submitting additional `Job`s.
    #[verin(wire = "blocked")]
    Blocked,
    /// Unmatched guarded `Token`s exist with zero ready work or open `Job`s.
    #[verin(wire = "stuck")]
    Stuck,
    /// Quiescent `Session` awaiting work or `StartSession`.
    #[verin(wire = "idle")]
    Idle,
}

/// Closed five-state classification of a refused worker report returned in
/// [`crate::TickOutcome::ReportRefused`].
///
/// Mirrors `Refusal<KernelError>` with capacity exhaustion excluded by
/// construction because `EventLog` capacity exhaustion surfaces as
/// [`crate::RuntimeError::EventLogCapacityExceeded`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReportRefusalKind {
    /// Proposed `EventId` already exists in the accepted history.
    #[verin(wire = "repeated_accepted_id")]
    RepeatedAcceptedId,
    /// Proposed `EventId` was permanently consumed by an earlier refusal.
    #[verin(wire = "repeated_rejected_id")]
    RepeatedRejectedId,
    /// Declared causal ancestor does not exist in the accepted history.
    #[verin(wire = "missing_cause")]
    MissingCause,
    /// Ancestor from the same producer has a sequence greater than or equal to the proposal.
    #[verin(wire = "non_monotonic_producer_cause")]
    NonMonotonicProducerCause,
    /// Kernel domain check rejected the translated worker report `Command`.
    #[verin(wire = "domain_rejected")]
    DomainRejected,
}

/// Closed two-state stepping mode for [`crate::Coordinator`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TickMode {
    /// Normal stepping: process reports, structural transitions, and submit new `Created` `Job`s.
    #[verin(wire = "normal")]
    Normal,
    /// Drain-only stepping: process reports and structural transitions without submitting new `Job`s.
    #[verin(wire = "drain_only")]
    DrainOnly,
}

/// Closed two-state ownership classification reported by [`crate::WorkerPort`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorkerJobOwnership {
    /// Worker holds neither in-flight execution state nor an unacknowledged report for the `Job`.
    #[verin(wire = "unknown")]
    Unknown,
    /// Worker currently holds in-flight execution state or an unacknowledged report for the `Job`.
    #[verin(wire = "owned")]
    Owned,
}

/// Closed two-state classification of whether a [`crate::WorkerPort`] retains
/// dispatched, queued, in-flight, or unacknowledged work.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorkerRetentionState {
    /// Worker holds zero dispatched, queued, in-flight, or unacknowledged work.
    #[verin(wire = "clean")]
    Clean,
    /// Worker holds dispatched, queued, in-flight, or unacknowledged work.
    #[verin(wire = "retaining_work")]
    RetainingWork,
}

/// Closed two-state classification of whether an append-only JSONL durable log
/// ends cleanly at a newline or carries an unacknowledged incomplete trailing
/// line from an interrupted append.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LogTailHealth {
    /// Every byte in the log belongs to a complete newline-terminated record.
    #[verin(wire = "clean")]
    Clean,
    /// One incomplete unacknowledged trailing line without `\n` is present at EOF.
    #[verin(wire = "torn_trailing_line")]
    TornTrailingLine,
}

/// Bounded persisted on-disk artifact [`FormatVersion`] discriminator (`0..=2`).
///
/// - `0` ([`Self::LEGACY_V0`]): legacy pre-versioning artifact written before
///   explicit `format_version` discriminators existed (decoded from an omitted
///   `format_version` field or explicit `0`).
/// - `1` ([`Self::V1`]): initial explicitly versioned on-disk format.
/// - `2` ([`Self::CURRENT`]): current explicitly versioned on-disk format.
///
/// Any integer strictly greater than [`Self::CURRENT`] is unrepresentable in
/// [`FormatVersion`] and fails closed during decoding.
#[verin::domain(0..=2)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FormatVersion(u8);

const _: () = assert!(core::mem::size_of::<FormatVersion>() == core::mem::size_of::<u8>());

impl FormatVersion {
    /// Legacy pre-versioning format (`0`), assigned when a persisted artifact
    /// omits `format_version` or explicitly records `0`.
    pub const LEGACY_V0: Self = Self::const_new::<0>();

    /// Previous explicitly versioned format (`1`), retained for read compatibility.
    pub const V1: Self = Self::const_new::<1>();

    /// Current explicitly versioned format (`2`) emitted on all newly written artifacts.
    pub const CURRENT: Self = Self::const_new::<2>();
}

/// Closed five-state classification of versioned durable on-disk `Session` artifacts.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PersistedArtifactKind {
    /// Append-only JSONL `EventLog` (`event_log.jsonl`).
    #[verin(wire = "event_log.jsonl")]
    EventLog,
    /// Append-only JSONL `ContextStore` log (`contexts.jsonl`).
    #[verin(wire = "contexts.jsonl")]
    ContextLog,
    /// Atomic JSON `ContextStore` snapshot (`contexts.json`).
    #[verin(wire = "contexts.json")]
    ContextSnapshot,
    /// Atomic JSON compiled plan bindings metadata (`plan_bindings.json`).
    #[verin(wire = "plan_bindings.json")]
    PlanBindings,
    /// Content-addressed JSON `ProducerDescriptor` payload (`producer_descriptor.json`).
    #[verin(wire = "producer_descriptor.json")]
    ProducerDescriptor,
}

/// Bounded positive per-job worker report sequence number in `1..=9223372036854775807`.
///
/// Monotonic per-job sequencing allows workers or transport adapters whose reports
/// can arrive out of order (for example `Succeeded(seq=2)` before `Started(seq=1)`)
/// to buffer future reports durably until every preceding sequence number arrives.
/// Backed by [`NonZeroU64`] so `0` is unrepresentable in layout and
/// `Option<JobReportSeq>` carries zero size overhead.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobReportSeq(NonZeroU64);

const _: () =
    assert!(core::mem::size_of::<Option<JobReportSeq>>() == core::mem::size_of::<JobReportSeq>());

impl JobReportSeq {
    /// First expected sequence number (`1`) for any newly dispatched `Job`.
    pub const INITIAL: Self = Self::const_new::<1>();

    /// Maximum representable [`JobReportSeq`] (`9223372036854775807`, `i64::MAX`).
    pub const MAX: Self = Self::const_new::<9_223_372_036_854_775_807>();
}

/// Closed three-state classification comparing a received [`JobReportSeq`] against
/// the next expected [`JobReportSeq`] for one `Job`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReportSeqDisposition {
    /// Received sequence matches the next expected sequence and is ready immediately.
    #[verin(wire = "in_order")]
    InOrder,
    /// Received sequence is strictly greater than expected and must be held until gaps fill.
    #[verin(wire = "out_of_order_future")]
    OutOfOrderFuture,
    /// Received sequence is strictly less than expected (stale or already delivered).
    #[verin(wire = "stale_or_duplicate")]
    StaleOrDuplicate,
}

verin::verus! {
    /// 128-bit content-addressed digest anchoring a `Session`'s durable origin.
    ///
    /// Represented as big-endian `(high, low)` 64-bit halves so every representable
    /// inhabitant is a valid 128-bit digest with zero heap allocation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct SessionOriginDigest {
        high: u64,
        low: u64,
    }

    impl SessionOriginDigest {
        /// Spec accessor for the upper 64 bits of this digest.
        pub closed spec fn spec_high(self) -> u64 {
            self.high
        }

        /// Spec accessor for the lower 64 bits of this digest.
        pub closed spec fn spec_low(self) -> u64 {
            self.low
        }

        /// Construct a [`SessionOriginDigest`] from explicit big-endian 64-bit halves.
        #[inline]
        #[must_use]
        pub const fn from_parts(high: u64, low: u64) -> (out: Self)
            ensures
                out.spec_high() == high,
                out.spec_low() == low,
        {
            Self { high, low }
        }

        /// Construct a [`SessionOriginDigest`] from a raw 128-bit hash value.
        #[inline]
        #[must_use]
        #[expect(
            clippy::cast_possible_truncation,
            reason = "explicitly splits a 128-bit digest into high and low 64-bit halves"
        )]
        pub const fn from_u128(value: u128) -> (out: Self)
            ensures
                out.spec_high() == (value >> 64u32) as u64,
                out.spec_low() == value as u64,
        {
            Self { high: (value >> 64u32) as u64, low: value as u64 }
        }

        /// Return the upper 64 bits of this digest.
        #[inline]
        #[must_use]
        pub const fn high(self) -> (out: u64)
            ensures
                out == self.spec_high(),
        {
            self.high
        }

        /// Return the lower 64 bits of this digest.
        #[inline]
        #[must_use]
        pub const fn low(self) -> (out: u64)
            ensures
                out == self.spec_low(),
        {
            self.low
        }

        /// Reconstruct the 128-bit big-endian integer value of this digest.
        #[inline]
        #[must_use]
        pub const fn as_u128(self) -> (out: u128)
            ensures
                out == (((self.spec_high() as u128) << 64u32) | (self.spec_low() as u128)),
        {
            ((self.high as u128) << 64u32) | (self.low as u128)
        }
    }

    /// 128-bit content-addressed digest identifying one original [`crate::WorkerReport`].
    ///
    /// Preserves original proposal identity (such as distinct
    /// [`crate::ExpansionProposal::PatternRef`] identifiers resolving to identical
    /// `WorkflowNet`s and distinct `ValidationRejected` fallbacks) across crash recovery.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct WorkerReportDigest {
        high: u64,
        low: u64,
    }

    impl WorkerReportDigest {
        /// Spec accessor for the upper 64 bits of this digest.
        pub closed spec fn spec_high(self) -> u64 {
            self.high
        }

        /// Spec accessor for the lower 64 bits of this digest.
        pub closed spec fn spec_low(self) -> u64 {
            self.low
        }

        /// Construct a [`WorkerReportDigest`] from explicit big-endian 64-bit halves.
        #[inline]
        #[must_use]
        pub const fn from_parts(high: u64, low: u64) -> (out: Self)
            ensures
                out.spec_high() == high,
                out.spec_low() == low,
        {
            Self { high, low }
        }

        /// Construct a [`WorkerReportDigest`] from a raw 128-bit hash value.
        #[inline]
        #[must_use]
        #[expect(
            clippy::cast_possible_truncation,
            reason = "explicitly splits a 128-bit digest into high and low 64-bit halves"
        )]
        pub const fn from_u128(value: u128) -> (out: Self)
            ensures
                out.spec_high() == (value >> 64u32) as u64,
                out.spec_low() == value as u64,
        {
            Self { high: (value >> 64u32) as u64, low: value as u64 }
        }

        /// Return the upper 64 bits of this digest.
        #[inline]
        #[must_use]
        pub const fn high(self) -> (out: u64)
            ensures
                out == self.spec_high(),
        {
            self.high
        }

        /// Return the lower 64 bits of this digest.
        #[inline]
        #[must_use]
        pub const fn low(self) -> (out: u64)
            ensures
                out == self.spec_low(),
        {
            self.low
        }

        /// Reconstruct the 128-bit big-endian integer value of this digest.
        #[inline]
        #[must_use]
        pub const fn as_u128(self) -> (out: u128)
            ensures
                out == (((self.spec_high() as u128) << 64u32) | (self.spec_low() as u128)),
        {
            ((self.high as u128) << 64u32) | (self.low as u128)
        }
    }

    impl SessionOriginDigest {

        /// Spec bijective avalanche mask derived from a non-zero 63-bit salt.
        pub closed spec fn spec_salt_mask(salt: u64) -> u64 {
            let m: u64 = ((salt as int * 0x9E37_79B9_7F4A_7C15_int)
                % 0x1_0000_0000_0000_0000_int) as u64;
            m ^ (m >> 30u32)
        }

        /// Spec mixing of a [`SessionRunSalt`] into this [`SessionOriginDigest`].
        pub closed spec fn spec_with_run_salt(self, run_salt: SessionRunSalt) -> Self {
            let s: u64 = run_salt@ as u64;
            let b: u64 = Self::spec_salt_mask(s);
            let new_low: u64 = self.low ^ b;
            let sum: u64 = ((b as int + self.low as int)
                % 0x1_0000_0000_0000_0000_int) as u64;
            let prod: u64 = ((sum as int * 0xBF58_476D_1CE4_E5B9_int)
                % 0x1_0000_0000_0000_0000_int) as u64;
            let new_high: u64 = self.high ^ (prod ^ 0x6C62_272E_07BB_0142u64);
            Self { high: new_high, low: new_low }
        }

        /// Mix an explicit [`SessionRunSalt`] into this [`SessionOriginDigest`] so
        /// independent runs with identical `SessionId`, `WorkflowNet`, and initial
        /// `Context` produce distinct durable [`SessionBinding`]s.
        ///
        /// Verus proves across the full 63-bit [`SessionRunSalt`] domain that:
        /// - every salted digest differs from the unsalted base digest,
        /// - distinct salts always produce distinct digests for any base digest, and
        /// - distinct base digests remain distinct under any fixed salt.
        #[inline]
        #[must_use]
        pub const fn with_run_salt(self, run_salt: SessionRunSalt) -> (out: Self)
            ensures
                out == self.spec_with_run_salt(run_salt),
                out.spec_low() != self.spec_low(),
                out != self,
        {
            let s = run_salt.as_inner().get();
            let m = s.wrapping_mul(0x9E37_79B9_7F4A_7C15u64);
            let b = m ^ (m >> 30u32);
            let low = self.low;
            let new_low = low ^ b;
            let h_mix = b.wrapping_add(low).wrapping_mul(0xBF58_476D_1CE4_E5B9u64)
                ^ 0x6C62_272E_07BB_0142u64;
            let new_high = self.high ^ h_mix;
            proof {
                Self::lemma_salt_mask_nonzero(s);
                assert((low ^ b) != low) by (bit_vector)
                    requires
                        b != 0u64,
                {}
            }
            Self { high: new_high, low: new_low }
        }

        proof fn lemma_mul_low_injective(a: u64, b: u64)
            requires
                ((a as int * 0x9E37_79B9_7F4A_7C15_int) % 0x1_0000_0000_0000_0000_int)
                    == ((b as int * 0x9E37_79B9_7F4A_7C15_int) % 0x1_0000_0000_0000_0000_int),
            ensures
                a == b,
        {
            let m: int = 0x9E37_79B9_7F4A_7C15_int;
            let inv: int = 0xF1DE_83E1_9937_733D_int;
            let modulus: int = 0x1_0000_0000_0000_0000_int;
            let ra: int = (a as int * m) % modulus;
            let qa: int = (a as int * m) / modulus;
            let rb: int = (b as int * m) % modulus;
            let qb: int = (b as int * m) / modulus;
            let k: int = (m * inv) / modulus;
            assert(m * inv == k * modulus + 1) by (nonlinear_arith)
                requires
                    m == 0x9E37_79B9_7F4A_7C15_int,
                    inv == 0xF1DE_83E1_9937_733D_int,
                    modulus == 0x1_0000_0000_0000_0000_int,
                    k == (m * inv) / modulus,
            {}
            assert(a as int * m == qa * modulus + ra);
            assert(b as int * m == qb * modulus + rb);
            assert(ra * inv == (a as int * k - qa * inv) * modulus + a as int) by (nonlinear_arith)
                requires
                    m * inv == k * modulus + 1,
                    a as int * m == qa * modulus + ra,
            {}
            assert(rb * inv == (b as int * k - qb * inv) * modulus + b as int) by (nonlinear_arith)
                requires
                    m * inv == k * modulus + 1,
                    b as int * m == qb * modulus + rb,
            {}
            vstd::arithmetic::div_mod::lemma_mod_multiples_vanish(
                a as int * k - qa * inv,
                a as int,
                modulus,
            );
            vstd::arithmetic::div_mod::lemma_mod_multiples_vanish(
                b as int * k - qb * inv,
                b as int,
                modulus,
            );
            vstd::arithmetic::div_mod::lemma_small_mod(a as nat, modulus as nat);
            vstd::arithmetic::div_mod::lemma_small_mod(b as nat, modulus as nat);
        }

        proof fn lemma_shift_xor_injective(x: u64, y: u64)
            requires
                (x ^ (x >> 30u32)) == (y ^ (y >> 30u32)),
            ensures
                x == y,
        {
            assert(x == y) by (bit_vector)
                requires
                    (x ^ (x >> 30u32)) == (y ^ (y >> 30u32)),
            {}
        }

        proof fn lemma_salt_mask_injective(a: u64, b: u64)
            requires
                Self::spec_salt_mask(a) == Self::spec_salt_mask(b),
            ensures
                a == b,
        {
            let ma: u64 = ((a as int * 0x9E37_79B9_7F4A_7C15_int)
                % 0x1_0000_0000_0000_0000_int) as u64;
            let mb: u64 = ((b as int * 0x9E37_79B9_7F4A_7C15_int)
                % 0x1_0000_0000_0000_0000_int) as u64;
            Self::lemma_shift_xor_injective(ma, mb);
            Self::lemma_mul_low_injective(a, b);
        }

        proof fn lemma_salt_mask_nonzero(s: u64)
            requires
                s != 0u64,
            ensures
                Self::spec_salt_mask(s) != 0u64,
        {
            assert((0u64 ^ (0u64 >> 30u32)) == 0u64) by (bit_vector);
            if Self::spec_salt_mask(s) == 0u64 {
                Self::lemma_salt_mask_injective(s, 0u64);
            }
        }

        /// Prove that distinct [`SessionRunSalt`] values across the full 63-bit
        /// domain always produce distinct [`SessionOriginDigest`]s for any base.
        pub proof fn with_run_salt_separates_distinct_salts(
            self,
            salt_a: SessionRunSalt,
            salt_b: SessionRunSalt,
        )
            requires
                1 <= salt_a@ <= 9_223_372_036_854_775_807,
                1 <= salt_b@ <= 9_223_372_036_854_775_807,
                salt_a@ != salt_b@,
            ensures
                self.spec_with_run_salt(salt_a) != self.spec_with_run_salt(salt_b),
        {
            let low: u64 = self.low;
            let sa: u64 = salt_a@ as u64;
            let sb: u64 = salt_b@ as u64;
            let ba: u64 = Self::spec_salt_mask(sa);
            let bb: u64 = Self::spec_salt_mask(sb);
            if self.spec_with_run_salt(salt_a) == self.spec_with_run_salt(salt_b) {
                assert((low ^ ba) == (low ^ bb));
                assert(ba == bb) by (bit_vector)
                    requires
                        (low ^ ba) == (low ^ bb),
                {}
                Self::lemma_salt_mask_injective(sa, sb);
            }
        }

        /// Prove that mixing any [`SessionRunSalt`] always produces a digest
        /// distinct from the unsalted base [`SessionOriginDigest`].
        pub proof fn with_run_salt_differs_from_base(self, salt: SessionRunSalt)
            requires
                1 <= salt@ <= 9_223_372_036_854_775_807,
            ensures
                self.spec_with_run_salt(salt) != self,
        {
            let low: u64 = self.low;
            let s: u64 = salt@ as u64;
            let b: u64 = Self::spec_salt_mask(s);
            Self::lemma_salt_mask_nonzero(s);
            assert((low ^ b) != low) by (bit_vector)
                requires
                    b != 0u64,
            {}
        }

        /// Prove that mixing a fixed [`SessionRunSalt`] preserves distinctness
        /// of any two distinct base [`SessionOriginDigest`]s.
        pub proof fn with_run_salt_preserves_distinct_bases(
            base_a: Self,
            base_b: Self,
            salt: SessionRunSalt,
        )
            requires
                1 <= salt@ <= 9_223_372_036_854_775_807,
                base_a != base_b,
            ensures
                base_a.spec_with_run_salt(salt) != base_b.spec_with_run_salt(salt),
        {
            let la: u64 = base_a.low;
            let lb: u64 = base_b.low;
            let ha: u64 = base_a.high;
            let hb: u64 = base_b.high;
            let s: u64 = salt@ as u64;
            let b: u64 = Self::spec_salt_mask(s);
            if base_a.spec_with_run_salt(salt) == base_b.spec_with_run_salt(salt) {
                assert((la ^ b) == (lb ^ b));
                assert(la == lb) by (bit_vector)
                    requires
                        (la ^ b) == (lb ^ b),
                {}
                let sum: u64 = ((b as int + la as int)
                    % 0x1_0000_0000_0000_0000_int) as u64;
                let prod: u64 = ((sum as int * 0xBF58_476D_1CE4_E5B9_int)
                    % 0x1_0000_0000_0000_0000_int) as u64;
                let h_mix: u64 = prod ^ 0x6C62_272E_07BB_0142u64;
                assert((ha ^ h_mix) == (hb ^ h_mix));
                assert(ha == hb) by (bit_vector)
                    requires
                        (ha ^ h_mix) == (hb ^ h_mix),
                {}
            }
        }
    }

    /// Durable identity binding a [`crate::WorkerPort`] to one `Session`.
    ///
    /// Pairs the `Session`'s [`SessionId`] with a deterministic [`SessionOriginDigest`]
    /// derived from the persisted `Fact::SessionStarted` origin (`EventId`, `SessionId`,
    /// initial `WorkflowNet`, initial `Context` contents, and entry outcome `GuardTag`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct SessionBinding {
        session_id: SessionId,
        origin_digest: SessionOriginDigest,
    }

    impl SessionBinding {
        /// Spec accessor for the bound [`SessionId`].
        pub closed spec fn spec_session_id(self) -> SessionId {
            self.session_id
        }

        /// Spec accessor for the bound [`SessionOriginDigest`].
        pub closed spec fn spec_origin_digest(self) -> SessionOriginDigest {
            self.origin_digest
        }

        /// Construct a [`SessionBinding`] from a `SessionId` and its [`SessionOriginDigest`].
        #[inline]
        #[must_use]
        pub const fn new(session_id: SessionId, origin_digest: SessionOriginDigest) -> (out: Self)
            ensures
                out.spec_session_id() == session_id,
                out.spec_origin_digest() == origin_digest,
        {
            Self { session_id, origin_digest }
        }

        /// Return the bound [`SessionId`].
        #[inline]
        #[must_use]
        pub const fn session_id(self) -> (out: SessionId)
            ensures
                out == self.spec_session_id(),
        {
            self.session_id
        }

        /// Return the bound [`SessionOriginDigest`].
        #[inline]
        #[must_use]
        pub const fn origin_digest(self) -> (out: SessionOriginDigest)
            ensures
                out == self.spec_origin_digest(),
        {
            self.origin_digest
        }
    }

    /// Typed rejection returned by [`WorkerSessionSlot`] and [`crate::WorkerPort::bind_session`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum WorkerSessionError {
        /// Worker is already bound to a different durable [`SessionBinding`].
        AlreadyBound(SessionBinding),
        /// Worker is unbound yet already retains dispatched, in-flight, or buffered work.
        DirtyUnbound,
    }

    /// Write-once durable [`SessionBinding`] slot for retaining [`crate::WorkerPort`]s.
    ///
    /// Starts unbound, accepts one [`SessionBinding`] on first attachment, succeeds
    /// idempotently for identical bindings, and fails closed with the existing
    /// binding on any cross-`Session` mismatch.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct WorkerSessionSlot {
        bound: Option<SessionBinding>,
    }

    impl WorkerSessionSlot {
        /// Spec accessor for the bound [`SessionBinding`].
        pub closed spec fn spec_bound(self) -> Option<SessionBinding> {
            self.bound
        }

        /// Construct an unbound [`WorkerSessionSlot`].
        #[inline]
        #[must_use]
        pub const fn new() -> (out: Self)
            ensures
                out.spec_bound() is None,
        {
            Self { bound: None }
        }

        /// Return the currently bound [`SessionBinding`], if any.
        #[inline]
        #[must_use]
        pub const fn binding(&self) -> (out: Option<SessionBinding>)
            ensures
                out == self.spec_bound(),
        {
            self.bound
        }

        /// Bind once to `expected`, succeeding idempotently for identical bindings
        /// and failing closed with `Err(existing)` without overwriting on mismatch.
        ///
        /// # Errors
        ///
        /// Returns `Err(existing)` when this slot is already bound to a different
        /// [`SessionBinding`].
        pub fn bind_or_verify(&mut self, expected: SessionBinding) -> (out: Result<(), SessionBinding>)
            ensures
                match old(self).spec_bound() {
                    None => out is Ok && final(self).spec_bound() == Some(expected),
                    Some(existing) => {
                        if existing.spec_session_id()@ == expected.spec_session_id()@
                            && existing.spec_origin_digest().spec_high()
                                == expected.spec_origin_digest().spec_high()
                            && existing.spec_origin_digest().spec_low()
                                == expected.spec_origin_digest().spec_low()
                        {
                            out is Ok && final(self).spec_bound() == Some(existing)
                        } else {
                            out == Err(existing) && final(self).spec_bound() == Some(existing)
                        }
                    }
                },
        {
            match self.bound {
                None => {
                    self.bound = Some(expected);
                    Ok(())
                }
                Some(existing) => {
                    if existing.session_id.as_u64() == expected.session_id.as_u64()
                        && existing.origin_digest.high == expected.origin_digest.high
                        && existing.origin_digest.low == expected.origin_digest.low
                    {
                        Ok(())
                    } else {
                        Err(existing)
                    }
                }
            }
        }

        /// Bind once to `expected` only when `retention` is [`WorkerRetentionState::Clean`],
        /// succeeding idempotently for identical bindings and failing closed without
        /// overwriting on mismatch or dirty unbound state.
        ///
        /// # Errors
        ///
        /// Returns [`WorkerSessionError::DirtyUnbound`] when unbound with retained work,
        /// or [`WorkerSessionError::AlreadyBound`] when bound to a different [`SessionBinding`].
        pub fn bind_or_verify_with_state(
            &mut self,
            expected: SessionBinding,
            retention: WorkerRetentionState,
        ) -> (out: Result<(), WorkerSessionError>)
            ensures
                match old(self).spec_bound() {
                    None => {
                        if matches!(retention, WorkerRetentionState::Clean) {
                            out is Ok && final(self).spec_bound() == Some(expected)
                        } else {
                            out == Err(WorkerSessionError::DirtyUnbound)
                                && final(self).spec_bound() is None
                        }
                    }
                    Some(existing) => {
                        if existing.spec_session_id()@ == expected.spec_session_id()@
                            && existing.spec_origin_digest().spec_high()
                                == expected.spec_origin_digest().spec_high()
                            && existing.spec_origin_digest().spec_low()
                                == expected.spec_origin_digest().spec_low()
                        {
                            out is Ok && final(self).spec_bound() == Some(existing)
                        } else {
                            out == Err(WorkerSessionError::AlreadyBound(existing))
                                && final(self).spec_bound() == Some(existing)
                        }
                    }
                },
        {
            match self.bound {
                None => match retention {
                    WorkerRetentionState::Clean => {
                        self.bound = Some(expected);
                        Ok(())
                    }
                    WorkerRetentionState::RetainingWork => Err(WorkerSessionError::DirtyUnbound),
                },
                Some(existing) => {
                    if existing.session_id.as_u64() == expected.session_id.as_u64()
                        && existing.origin_digest.high == expected.origin_digest.high
                        && existing.origin_digest.low == expected.origin_digest.low
                    {
                        Ok(())
                    } else {
                        Err(WorkerSessionError::AlreadyBound(existing))
                    }
                }
            }
        }
    }

    impl ArtifactStatus {
        /// Return `true` when the artifact payload is [`ArtifactStatus::Available`].
        #[inline]
        #[must_use]
        pub const fn is_available(self) -> (out: bool)
            ensures
                out <==> matches!(self, ArtifactStatus::Available),
        {
            matches!(self, Self::Available)
        }

        /// Return `true` when the lookup failure is transient and safe to retry.
        #[inline]
        #[must_use]
        pub const fn is_retryable(self) -> (out: bool)
            ensures
                out <==> matches!(self, ArtifactStatus::TransientlyUnavailable),
        {
            matches!(self, Self::TransientlyUnavailable)
        }
    }

    impl TickKind {
        /// Return `true` when the tick recorded either an accepted `Fact` or a refused report.
        #[inline]
        #[must_use]
        pub const fn made_progress(self) -> (out: bool)
            ensures
                out <==> matches!(self, TickKind::Progressed | TickKind::ReportRefused),
        {
            matches!(self, Self::Progressed | Self::ReportRefused)
        }

        /// Return `true` when the `Session` reached a terminal tick classification (`Completed` or `Stuck`).
        #[inline]
        #[must_use]
        pub const fn is_terminal(self) -> (out: bool)
            ensures
                out <==> matches!(self, TickKind::Completed | TickKind::Stuck),
        {
            matches!(self, Self::Completed | Self::Stuck)
        }
    }

    impl JobReportSeq {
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

        /// Validate `raw` (`1..=9223372036854775807`) and construct a [`JobReportSeq`].
        #[inline]
        #[must_use]
        pub fn try_from_u64(raw: u64) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= 9_223_372_036_854_775_807) <==> out is Some,
                out matches Some(seq) ==> seq@ == raw,
        {
            let nz = NonZeroU64::new(raw)?;
            Self::try_new(nz).ok()
        }

        /// Specification predicate: `true` when a strictly greater [`JobReportSeq`] exists.
        pub open spec fn spec_has_next(self) -> bool {
            self@ < 9_223_372_036_854_775_807
        }

        /// Return the next strictly greater [`JobReportSeq`], or `None` at [`Self::MAX`].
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

    /// Canonical specification classifying `received` against the `expected` [`JobReportSeq`].
    pub open spec fn spec_classify_report_seq(
        expected: JobReportSeq,
        received: JobReportSeq,
    ) -> ReportSeqDisposition {
        if received@ == expected@ {
            ReportSeqDisposition::InOrder
        } else if received@ > expected@ {
            ReportSeqDisposition::OutOfOrderFuture
        } else {
            ReportSeqDisposition::StaleOrDuplicate
        }
    }

    /// Classify a received per-job report sequence number against the next expected sequence.
    #[inline]
    #[must_use]
    pub const fn check_report_seq(
        expected: JobReportSeq,
        received: JobReportSeq,
    ) -> (out: ReportSeqDisposition)
        ensures
            out == spec_classify_report_seq(expected, received),
            matches!(out, ReportSeqDisposition::InOrder) <==> received@ == expected@,
            matches!(out, ReportSeqDisposition::OutOfOrderFuture) <==> received@ > expected@,
            matches!(out, ReportSeqDisposition::StaleOrDuplicate) <==> received@ < expected@,
    {
        let exp = expected.as_u64();
        let rec = received.as_u64();
        if rec == exp {
            ReportSeqDisposition::InOrder
        } else if rec > exp {
            ReportSeqDisposition::OutOfOrderFuture
        } else {
            ReportSeqDisposition::StaleOrDuplicate
        }
    }

    /// Prove trichotomy: every `(expected, received)` sequence pair classifies uniquely.
    pub proof fn report_seq_trichotomy(expected: JobReportSeq, received: JobReportSeq)
        ensures
            (spec_classify_report_seq(expected, received) == ReportSeqDisposition::InOrder)
                <==> (received@ == expected@),
            (spec_classify_report_seq(expected, received) == ReportSeqDisposition::OutOfOrderFuture)
                <==> (received@ > expected@),
            (spec_classify_report_seq(expected, received) == ReportSeqDisposition::StaleOrDuplicate)
                <==> (received@ < expected@),
    {
    }

    /// Monotonic durable per-job worker report cursor tracking either the next
    /// expected [`JobReportSeq`] or sequence exhaustion after consuming
    /// [`JobReportSeq::MAX`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum JobReportCursor {
        /// Next expected monotonic [`JobReportSeq`].
        Next(JobReportSeq),
        /// Sequence space ([`JobReportSeq::MAX`]) was consumed; no further sequences exist.
        Exhausted,
    }

    impl JobReportCursor {
        /// Spec predicate: `true` when `seq` has already been consumed according to `self`.
        pub open spec fn spec_is_consumed(self, seq: JobReportSeq) -> bool {
            match self {
                Self::Next(next_expected) => seq@ < next_expected@,
                Self::Exhausted => true,
            }
        }

        /// Advance past a consumed [`JobReportSeq`], returning [`Self::Exhausted`]
        /// when `seq` is [`JobReportSeq::MAX`].
        #[inline]
        #[must_use]
        pub fn after_consumed(seq: JobReportSeq) -> (out: Self)
            ensures
                seq.spec_has_next() <==> (out matches JobReportCursor::Next(_)),
                out matches JobReportCursor::Next(next) ==> (next@ == seq@ + 1 && next@ <= 9_223_372_036_854_775_807),
                (out is Exhausted) <==> (seq@ == 9_223_372_036_854_775_807),
                out.spec_is_consumed(seq),
        {
            match seq.next() {
                Some(next) => Self::Next(next),
                None => Self::Exhausted,
            }
        }

        /// Return `true` when `seq` has already been consumed according to `self`.
        #[inline]
        #[must_use]
        pub const fn is_consumed(self, seq: JobReportSeq) -> (out: bool)
            ensures
                out == self.spec_is_consumed(seq),
        {
            match self {
                Self::Next(next_expected) => seq.as_u64() < next_expected.as_u64(),
                Self::Exhausted => true,
            }
        }

        /// Return the next expected [`JobReportSeq`], or `None` when [`Self::Exhausted`].
        #[inline]
        #[must_use]
        pub const fn next_seq(self) -> (out: Option<JobReportSeq>)
            ensures
                match self {
                    JobReportCursor::Next(seq) => out == Some(seq),
                    JobReportCursor::Exhausted => out is None,
                },
        {
            match self {
                Self::Next(seq) => Some(seq),
                Self::Exhausted => None,
            }
        }

        /// Return `true` when sequence space is exhausted ([`JobReportSeq::MAX`] consumed).
        #[inline]
        #[must_use]
        pub const fn is_exhausted(self) -> (out: bool)
            ensures
                out <==> (self is Exhausted),
        {
            matches!(self, Self::Exhausted)
        }

        /// Return the monotonic maximum of `self` and `other`, treating
        /// [`Self::Exhausted`] as strictly greater than every [`Self::Next`].
        #[inline]
        #[must_use]
        pub const fn max_cursor(self, other: Self) -> (out: Self)
            ensures
                forall|seq: JobReportSeq|
                    #[trigger] out.spec_is_consumed(seq)
                        <==> (self.spec_is_consumed(seq) || other.spec_is_consumed(seq)),
        {
            match (self, other) {
                (Self::Exhausted, _) | (_, Self::Exhausted) => Self::Exhausted,
                (Self::Next(a), Self::Next(b)) => {
                    if a.as_u64() >= b.as_u64() {
                        Self::Next(a)
                    } else {
                        Self::Next(b)
                    }
                }
            }
        }
    }

    impl WorkerJobOwnership {
        /// Return `true` when the worker actively owns in-flight state or an unacknowledged report for the `Job`.
        #[inline]
        #[must_use]
        pub const fn is_owned(self) -> (out: bool)
            ensures
                out <==> matches!(self, WorkerJobOwnership::Owned),
        {
            matches!(self, Self::Owned)
        }
    }

    impl WorkerRetentionState {
        /// Return `true` when the worker holds zero retained work.
        #[inline]
        #[must_use]
        pub const fn is_clean(self) -> (out: bool)
            ensures
                out <==> matches!(self, WorkerRetentionState::Clean),
        {
            matches!(self, Self::Clean)
        }

        /// Return `true` when the worker holds dispatched, queued, in-flight, or unacknowledged work.
        #[inline]
        #[must_use]
        pub const fn has_retained_work(self) -> (out: bool)
            ensures
                out <==> matches!(self, WorkerRetentionState::RetainingWork),
        {
            matches!(self, Self::RetainingWork)
        }
    }

    impl LogTailHealth {
        /// Return `true` when an unacknowledged incomplete trailing line was observed at EOF.
        #[inline]
        #[must_use]
        pub const fn is_torn(self) -> (out: bool)
            ensures
                out <==> matches!(self, LogTailHealth::TornTrailingLine),
        {
            matches!(self, Self::TornTrailingLine)
        }
    }

    impl TickMode {
        /// Return `true` only when `self` permits submitting new `Created` `Job`s.
        #[inline]
        #[must_use]
        pub const fn allows_job_submission(self) -> (out: bool)
            ensures
                out <==> matches!(self, TickMode::Normal),
        {
            matches!(self, Self::Normal)
        }
    }

    /// Typed error returned when a persisted artifact declares an unsupported
    /// future `format_version` strictly greater than [`FormatVersion::CURRENT`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct UnsupportedFormatVersion {
        artifact: PersistedArtifactKind,
        found: u64,
        max_supported: FormatVersion,
    }

    impl UnsupportedFormatVersion {
        /// Spec accessor for the persisted artifact kind whose version was rejected.
        pub closed spec fn spec_artifact(self) -> PersistedArtifactKind {
            self.artifact
        }

        /// Spec accessor for the unsupported numeric `format_version` observed on disk.
        pub closed spec fn spec_found(self) -> u64 {
            self.found
        }

        /// Spec accessor for the maximum supported [`FormatVersion`].
        pub closed spec fn spec_max_supported(self) -> FormatVersion {
            self.max_supported
        }

        /// Return the persisted artifact kind whose `format_version` was rejected.
        #[inline]
        #[must_use]
        pub const fn artifact(self) -> (out: PersistedArtifactKind)
            ensures
                out == self.spec_artifact(),
        {
            self.artifact
        }

        /// Return the unsupported numeric `format_version` observed on disk.
        #[inline]
        #[must_use]
        pub const fn found(self) -> (out: u64)
            ensures
                out == self.spec_found(),
        {
            self.found
        }

        /// Return the maximum supported [`FormatVersion`].
        #[inline]
        #[must_use]
        pub const fn max_supported(self) -> (out: FormatVersion)
            ensures
                out == self.spec_max_supported(),
        {
            self.max_supported
        }
    }

    /// Canonical specification decoding an optional raw `format_version` integer
    /// into a bounded [`FormatVersion`] or failing closed on future versions.
    pub open spec fn spec_decode_format_version(raw: Option<u64>) -> Option<int> {
        match raw {
            None => Some(0int),
            Some(v) => if v <= 2u64 {
                Some(v as int)
            } else {
                None
            },
        }
    }

    impl FormatVersion {
        /// Return the legacy pre-versioning [`FormatVersion`] (`0`) for serde defaults.
        #[inline]
        #[must_use]
        pub const fn legacy_v0() -> (out: Self)
            ensures
                out@ == 0int,
        {
            Self::const_new::<0>()
        }

        /// Return the current [`FormatVersion`] (`2`) emitted on all newly written artifacts.
        #[inline]
        #[must_use]
        pub const fn current() -> (out: Self)
            ensures
                out@ == 2int,
        {
            Self::const_new::<2>()
        }

        /// Return the numeric `u8` value of this [`FormatVersion`].
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out as int == self@,
                out <= 2u8,
        {
            *self.as_inner()
        }

        /// Return `true` when this [`FormatVersion`] is legacy pre-versioning (`0`).
        #[inline]
        #[must_use]
        pub const fn is_legacy(self) -> (out: bool)
            ensures
                out <==> self@ == 0int,
        {
            self.as_u8() == 0
        }

        /// Return `true` when this [`FormatVersion`] is the current format (`2`).
        #[inline]
        #[must_use]
        pub const fn is_current(self) -> (out: bool)
            ensures
                out <==> self@ == 2int,
        {
            self.as_u8() == 2
        }

        /// Decode an optional raw `format_version` discriminator for `artifact`.
        ///
        /// - `None` decodes explicitly as [`Self::LEGACY_V0`] (`0`).
        /// - `Some(0)` decodes as [`Self::LEGACY_V0`] (`0`).
        /// - `Some(1)` decodes as [`Self::V1`] (`1`).
        /// - `Some(2)` decodes as [`Self::CURRENT`] (`2`).
        /// - Any `Some(found)` strictly greater than `2` fails closed with
        ///   [`UnsupportedFormatVersion`].
        #[inline]
        pub const fn decode_optional(
            artifact: PersistedArtifactKind,
            raw: Option<u64>,
        ) -> (out: Result<Self, UnsupportedFormatVersion>)
            ensures
                match out {
                    Ok(ver) => spec_decode_format_version(raw) == Some(ver@),
                    Err(err) => {
                        spec_decode_format_version(raw) is None
                            && err.spec_artifact() == artifact
                            && raw == Some(err.spec_found())
                            && err.spec_found() > 2u64
                            && err.spec_max_supported()@ == 2int
                    }
                },
        {
            match raw {
                None | Some(0) => Ok(Self::legacy_v0()),
                Some(1) => Ok(Self::const_new::<1>()),
                Some(2) => Ok(Self::current()),
                Some(found) => Err(UnsupportedFormatVersion {
                    artifact,
                    found,
                    max_supported: Self::current(),
                }),
            }
        }
    }

    /// Closed four-state input to the Verus-verified total [`diagnose_tick_outcome`] function.
    ///
    /// Both `Selected` and `Blocked` carry Verus-proven non-empty [`BlockedCounts`],
    /// so [`diagnose_tick_outcome`] is unconditionally total with zero fallback arms.
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    pub enum TickDiagnosisInput<T> {
        /// Scheduler selected `Created` `Job`s while diagnosing without submitting;
        /// carries the Verus-proven non-empty [`BlockedCounts`].
        Selected(BlockedCounts),
        /// Scheduler reported `Blocked` with Verus-proven non-empty [`BlockedCounts`].
        Blocked(BlockedCounts),
        /// Scheduler reported `Stuck` with non-empty unmatched guarded `Token`s.
        Stuck(T),
        /// Scheduler reported `Waiting`; completion depends on root exit and drained scopes.
        Waiting {
            /// Whether the root `WorkflowNet` `exit` place holds at least one `Token`.
            root_exited: bool,
            /// Whether every `ScopeInstance` has zero active work.
            scopes_drained: bool,
        },
    }

    /// Closed four-state Verus-verified classification returned by [`diagnose_tick_outcome`].
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    pub enum DiagnosedTickOutcome<T> {
        /// Root `WorkflowNet` returned exit output and every `ScopeInstance` drained.
        Completed,
        /// Admitted or queued `Created` `Job`s prevent further progress without mutation.
        Blocked(BlockedCounts),
        /// Unmatched guarded `Token`s exist with zero ready work or open `Job`s.
        Stuck(T),
        /// Quiescent `Session` awaiting external input or `StartSession`.
        Idle,
    }

    impl<T> DiagnosedTickOutcome<T> {
        /// Return the closed [`TickKind`] corresponding to this diagnosed outcome.
        #[inline]
        #[must_use]
        pub const fn kind(&self) -> (out: TickKind)
            ensures
                self is Completed <==> out == TickKind::Completed,
                self is Blocked <==> out == TickKind::Blocked,
                self is Stuck <==> out == TickKind::Stuck,
                self is Idle <==> out == TickKind::Idle,
        {
            match self {
                Self::Completed => TickKind::Completed,
                Self::Blocked(_) => TickKind::Blocked,
                Self::Stuck(_) => TickKind::Stuck,
                Self::Idle => TickKind::Idle,
            }
        }
    }

    /// Total Verus-verified mapping from scheduler disposition and completion flags
    /// to a non-mutating [`DiagnosedTickOutcome`].
    ///
    /// Unconditionally total with zero fallback arms:
    /// - `Selected(counts)` and `Blocked(counts)` always map to `Blocked(counts)`
    ///   and never collapse to `Idle`.
    /// - `Stuck(tokens)` always maps to `Stuck(tokens)`.
    /// - `Waiting { root_exited, scopes_drained }` maps to `Completed` if and only
    ///   if `root_exited && scopes_drained`, otherwise `Idle`.
    #[inline]
    #[must_use]
    pub fn diagnose_tick_outcome<T>(
        input: TickDiagnosisInput<T>,
    ) -> (out: DiagnosedTickOutcome<T>)
        ensures
            match input {
                TickDiagnosisInput::Selected(counts)
                | TickDiagnosisInput::Blocked(counts) => {
                    out == DiagnosedTickOutcome::Blocked(counts)
                }
                TickDiagnosisInput::Stuck(tokens) => out == DiagnosedTickOutcome::Stuck(tokens),
                TickDiagnosisInput::Waiting { root_exited, scopes_drained } => {
                    if root_exited && scopes_drained {
                        out == DiagnosedTickOutcome::Completed
                    } else {
                        out == DiagnosedTickOutcome::Idle
                    }
                }
            },
            (input is Selected || input is Blocked) ==> !(out is Idle),
            out is Completed <==> (
                input matches TickDiagnosisInput::Waiting { root_exited: true, scopes_drained: true }
            ),
    {
        match input {
            TickDiagnosisInput::Selected(counts) | TickDiagnosisInput::Blocked(counts) => {
                DiagnosedTickOutcome::Blocked(counts)
            }
            TickDiagnosisInput::Stuck(tokens) => DiagnosedTickOutcome::Stuck(tokens),
            TickDiagnosisInput::Waiting { root_exited, scopes_drained } => {
                if root_exited && scopes_drained {
                    DiagnosedTickOutcome::Completed
                } else {
                    DiagnosedTickOutcome::Idle
                }
            }
        }
    }

    /// Prove that [`ReportRefusalKind`] partitions into causal vs domain refusal classes.
    impl ReportRefusalKind {
        /// Spec predicate returning `true` when this refusal came from a kernel domain check.
        pub open spec fn spec_is_domain(self) -> bool {
            self == ReportRefusalKind::DomainRejected
        }

        /// Return `true` when this refusal came from a kernel domain check rather than causal log rules.
        #[inline]
        #[must_use]
        pub const fn is_domain(self) -> (out: bool)
            ensures
                out == self.spec_is_domain(),
        {
            matches!(self, Self::DomainRejected)
        }

        /// Return `true` when this refusal came from causal `EventLog` rules.
        #[inline]
        #[must_use]
        pub const fn is_causal(self) -> (out: bool)
            ensures
                out == !self.spec_is_domain(),
        {
            !self.is_domain()
        }
    }

    /// Formal proof that [`ReportRefusalKind::is_causal`] and [`ReportRefusalKind::is_domain`]
    /// cleanly partition all five closed refusal kinds.
    pub proof fn lemma_report_refusal_kind_partition(kind: ReportRefusalKind)
        ensures
            kind.spec_is_domain() != (!kind.spec_is_domain()),
            ReportRefusalKind::DomainRejected.spec_is_domain(),
            !ReportRefusalKind::RepeatedAcceptedId.spec_is_domain(),
            !ReportRefusalKind::RepeatedRejectedId.spec_is_domain(),
            !ReportRefusalKind::MissingCause.spec_is_domain(),
            !ReportRefusalKind::NonMonotonicProducerCause.spec_is_domain(),
    {
    }

    /// Prove every [`FormatVersion`] is in `{0, 1, 2}` and `spec_decode_format_version`
    /// accepts omitted/`0`/`1`/`2` while failing closed on `future > 2`.
    pub proof fn format_version_partition_and_fail_closed(
        tracked ver: FormatVersion,
        future: u64,
    )
        requires
            future > 2u64,
        ensures
            (ver@ == 0int) || (ver@ == 1int) || (ver@ == 2int),
            spec_decode_format_version(None) == Some(0int),
            spec_decode_format_version(Some(0u64)) == Some(0int),
            spec_decode_format_version(Some(1u64)) == Some(1int),
            spec_decode_format_version(Some(2u64)) == Some(2int),
            spec_decode_format_version(Some(future)) is None,
    {
        vstd::prelude::use_type_invariant(&ver);
    }
}

impl fmt::Display for UnsupportedFormatVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unsupported format_version {} in `{}` (maximum supported: {})",
            self.found,
            self.artifact.as_str(),
            self.max_supported.as_u8()
        )
    }
}

impl core::error::Error for UnsupportedFormatVersion {}

impl SessionOriginDigest {
    /// Compute the deterministic 128-bit FNV-1a [`SessionOriginDigest`] of `bytes`.
    #[inline]
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self::from_u128(fnv1a_128(bytes))
    }
}

impl fmt::Display for SessionOriginDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}{:016x}", self.high, self.low)
    }
}

impl fmt::Display for SessionBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "session {} ({})", self.session_id, self.origin_digest)
    }
}

impl fmt::Display for WorkerSessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyBound(existing) => {
                write!(f, "worker port is already bound to {existing}")
            }
            Self::DirtyUnbound => f.write_str("unbound worker port already holds retained work"),
        }
    }
}

impl core::error::Error for WorkerSessionError {}

#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionOriginDigestWire {
    high: u64,
    low: u64,
}

#[cfg(feature = "serde")]
impl serde::Serialize for SessionOriginDigest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SessionOriginDigestWire { high: self.high(), low: self.low() }.serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for SessionOriginDigest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = SessionOriginDigestWire::deserialize(deserializer)?;
        Ok(Self::from_parts(wire.high, wire.low))
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionBindingWire {
    session_id: SessionId,
    origin_digest: SessionOriginDigest,
}

#[cfg(feature = "serde")]
impl serde::Serialize for SessionBinding {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SessionBindingWire { session_id: self.session_id(), origin_digest: self.origin_digest() }
            .serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for SessionBinding {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = SessionBindingWire::deserialize(deserializer)?;
        Ok(Self::new(wire.session_id, wire.origin_digest))
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerSessionSlotWire {
    bound: Option<SessionBinding>,
}

#[cfg(feature = "serde")]
impl serde::Serialize for WorkerSessionSlot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        WorkerSessionSlotWire { bound: self.binding() }.serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for WorkerSessionSlot {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = WorkerSessionSlotWire::deserialize(deserializer)?;
        Ok(Self { bound: wire.bound })
    }
}

impl JobReportCursor {
    /// Initial cursor expecting [`JobReportSeq::INITIAL`] (`1`).
    pub const INITIAL: Self = Self::Next(JobReportSeq::INITIAL);
}

#[cfg(feature = "serde")]
impl serde::Serialize for JobReportCursor {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.next_seq().serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for JobReportCursor {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Option::<JobReportSeq>::deserialize(deserializer)? {
            Some(seq) => Ok(Self::Next(seq)),
            None => Ok(Self::Exhausted),
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/domain.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/domain.rs"]
mod proptests;
