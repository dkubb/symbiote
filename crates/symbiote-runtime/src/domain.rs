//! Verus-verified `verin` domain types for `symbiote-runtime`.

use core::fmt;

use symbiote_kernel::SessionId;
pub use symbiote_kernel::{SessionRunSalt, SessionRunSaltError};
#[cfg(verus_keep_ghost)]
use vstd::prelude::{SpecBitOr, SpecBitXor, SpecShl, SpecShr, View, int, nat, old};

/// Content-addressed 128-bit lowercase hexadecimal digest for an artifact payload.
///
/// Valid values contain exactly 32 lowercase ASCII hexadecimal bytes (`0-9`, `a-f`).
#[verin::domain(bytes(32), each_char(ascii_hexdigit_lower))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArtifactDigest(String);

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

/// Compute the 128-bit FNV-1a hash value for `bytes`.
#[inline]
#[must_use]
pub(crate) fn fnv1a_128(bytes: &[u8]) -> u128 {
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

/// Bounded positive per-job worker report sequence number in `1..=9223372036854775807`.
///
/// Monotonic per-job sequencing allows workers or transport adapters whose reports
/// can arrive out of order (for example `Succeeded(seq=2)` before `Started(seq=1)`)
/// to buffer future reports durably until every preceding sequence number arrives.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobReportSeq(u64);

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
        #[cfg_attr(
            not(verus_keep_ghost),
            expect(
                clippy::cast_possible_truncation,
                reason = "explicitly splits a 128-bit digest into high and low 64-bit halves"
            )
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
        #[cfg_attr(
            not(verus_keep_ghost),
            expect(
                clippy::cast_possible_truncation,
                reason = "explicitly splits a 128-bit digest into high and low 64-bit halves"
            )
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
            *self.as_inner()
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
                Self::try_new(raw + 1).ok()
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
}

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

#[cfg(test)]
mod tests {
    use core::str::FromStr;

    use symbiote_kernel::SessionId;
    use verin::{ClosedSet, DomainType};

    use super::{
        ArtifactDigest, ArtifactStatus, LogTailHealth, SessionBinding, SessionOriginDigest,
        SessionRunSalt, TickKind, TickMode, WorkerJobOwnership, WorkerRetentionState,
        WorkerSessionError, WorkerSessionSlot, fnv1a_128_hex,
    };

    mod fnv1a_128_hex {
        use super::*;

        #[test]
        fn matches_known_fnv1a_128_test_vectors() {
            assert_eq!(fnv1a_128_hex(b""), "6c62272e07bb014262b821756295c58d");
            assert_eq!(fnv1a_128_hex(b"foobar"), "343e1662793c64bf6f0d3597ba446f18");
        }
    }

    mod artifact_digest {
        use super::*;

        #[test]
        fn accepts_valid_hex_and_rejects_invalid_length_or_chars() {
            let valid = "0123456789abcdef0123456789abcdef";
            let parsed = ArtifactDigest::try_new(valid.to_owned());
            assert_eq!(parsed.as_ref().map(ArtifactDigest::as_str), Ok(valid));
            assert_eq!(parsed.as_ref().map(|d| d.as_inner().as_str()), Ok(valid));
            assert_eq!(parsed.as_ref().map(ToString::to_string).as_deref(), Ok(valid));
            assert_eq!(ArtifactDigest::from_str(valid).ok(), parsed.clone().ok());
            assert_eq!(ArtifactDigest::try_from(valid).ok(), parsed.clone().ok());
            assert_eq!(parsed.map(ArtifactDigest::into_inner), Ok(valid.to_owned()));
            let _schema = ArtifactDigest::schema();

            assert!(ArtifactDigest::try_new("0".repeat(31)).is_err());
            assert!(ArtifactDigest::try_new("0".repeat(33)).is_err());
            assert!(ArtifactDigest::try_new("A".repeat(32)).is_err());
            assert!(ArtifactDigest::try_new("g".repeat(32)).is_err());
            assert!(ArtifactDigest::from_str("bad").is_err());
        }

        mod from_bytes {
            use super::*;

            #[test]
            fn hashes_payload_deterministically_into_valid_digest() {
                let empty = ArtifactDigest::from_bytes(b"");
                assert_eq!(
                    empty.as_ref().map(ArtifactDigest::as_str),
                    Ok("6c62272e07bb014262b821756295c58d")
                );
                let first = ArtifactDigest::from_bytes(b"symbiote");
                let second = ArtifactDigest::from_bytes(b"symbiote");
                let other = ArtifactDigest::from_bytes(b"symbiote!");
                assert_eq!(first, second);
                assert_ne!(first, other);
            }
        }

        mod first_hex_byte {
            use super::*;

            #[test]
            fn returns_leading_ascii_hex_byte() {
                let d0 = ArtifactDigest::try_new("0".repeat(32));
                assert_eq!(d0.as_ref().map(ArtifactDigest::first_hex_byte), Ok(b'0'));
                let df = ArtifactDigest::try_new("f".repeat(32));
                assert_eq!(df.as_ref().map(ArtifactDigest::first_hex_byte), Ok(b'f'));
            }
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_invalid_wire_values() {
            let digest = ArtifactDigest::from_bytes(b"payload");
            assert!(digest.is_ok());
            if let Ok(d) = digest {
                let encoded = serde_json::to_string(&d);
                assert!(encoded.is_ok());
                if let Ok(json) = encoded {
                    assert_eq!(serde_json::from_str::<ArtifactDigest>(&json).ok(), Some(d));
                }
            }
            assert!(serde_json::from_str::<ArtifactDigest>("\"short\"").is_err());
            assert!(serde_json::from_str::<ArtifactDigest>("123").is_err());
        }
    }

    mod artifact_status {
        use super::*;

        #[test]
        fn enforces_five_state_closed_set_wire_round_trip() {
            assert_eq!(
                ArtifactStatus::members(),
                &[
                    ArtifactStatus::Available,
                    ArtifactStatus::TransientlyUnavailable,
                    ArtifactStatus::DurablyMissing,
                    ArtifactStatus::Invalid,
                    ArtifactStatus::Redacted,
                ]
            );
            for (idx, &status) in ArtifactStatus::members().iter().enumerate() {
                assert_eq!(status.index(), idx);
                assert_eq!(*status.refined_index().as_inner(), idx);
                assert_eq!(ArtifactStatus::verus_from_index(idx), Some(status));
                assert_eq!(ArtifactStatus::parse(status.as_str()), Ok(status));
                assert_eq!(ArtifactStatus::from_str(status.as_str()), Ok(status));
                assert_eq!(
                    ArtifactStatus::verus_parse_bytes(status.as_str().as_bytes()),
                    Some(status)
                );
                assert_eq!(status.to_string(), status.as_str());
            }
            assert_eq!(ArtifactStatus::verus_from_index(5), None);
            assert_eq!(ArtifactStatus::verus_parse_bytes(b"unknown"), None);
            assert!(ArtifactStatus::parse("unknown").is_err());
            assert!(ArtifactStatus::from_str("unknown").is_err());
        }

        mod is_available {
            use super::*;

            #[test]
            fn returns_true_only_for_available() {
                assert!(ArtifactStatus::Available.is_available());
                assert!(!ArtifactStatus::TransientlyUnavailable.is_available());
                assert!(!ArtifactStatus::DurablyMissing.is_available());
                assert!(!ArtifactStatus::Invalid.is_available());
                assert!(!ArtifactStatus::Redacted.is_available());
            }
        }

        mod is_retryable {
            use super::*;

            #[test]
            fn returns_true_only_for_transiently_unavailable() {
                assert!(!ArtifactStatus::Available.is_retryable());
                assert!(ArtifactStatus::TransientlyUnavailable.is_retryable());
                assert!(!ArtifactStatus::DurablyMissing.is_retryable());
                assert!(!ArtifactStatus::Invalid.is_retryable());
                assert!(!ArtifactStatus::Redacted.is_retryable());
            }
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_unknown_wire_values() {
            for &status in ArtifactStatus::members() {
                let encoded = serde_json::to_string(&status);
                assert!(encoded.is_ok());
                if let Ok(json) = encoded {
                    assert_eq!(serde_json::from_str::<ArtifactStatus>(&json).ok(), Some(status));
                }
            }
            assert!(serde_json::from_str::<ArtifactStatus>("\"unknown\"").is_err());
        }
    }

    mod tick_kind {
        use super::*;

        #[test]
        fn enforces_six_state_closed_set_wire_round_trip() {
            assert_eq!(
                TickKind::members(),
                &[
                    TickKind::Progressed,
                    TickKind::ReportRefused,
                    TickKind::Completed,
                    TickKind::Blocked,
                    TickKind::Stuck,
                    TickKind::Idle,
                ]
            );
            for (idx, &kind) in TickKind::members().iter().enumerate() {
                assert_eq!(kind.index(), idx);
                assert_eq!(*kind.refined_index().as_inner(), idx);
                assert_eq!(TickKind::verus_from_index(idx), Some(kind));
                assert_eq!(TickKind::parse(kind.as_str()), Ok(kind));
                assert_eq!(TickKind::from_str(kind.as_str()), Ok(kind));
                assert_eq!(TickKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
                assert_eq!(kind.to_string(), kind.as_str());
            }
            assert_eq!(TickKind::verus_from_index(6), None);
            assert_eq!(TickKind::verus_parse_bytes(b"unknown"), None);
            assert!(TickKind::parse("unknown").is_err());
            assert!(TickKind::from_str("unknown").is_err());
        }

        mod made_progress {
            use super::*;

            #[test]
            fn returns_true_only_for_progressed_and_report_refused() {
                assert!(TickKind::Progressed.made_progress());
                assert!(TickKind::ReportRefused.made_progress());
                assert!(!TickKind::Completed.made_progress());
                assert!(!TickKind::Blocked.made_progress());
                assert!(!TickKind::Stuck.made_progress());
                assert!(!TickKind::Idle.made_progress());
            }
        }

        mod is_terminal {
            use super::*;

            #[test]
            fn returns_true_only_for_completed_and_stuck() {
                assert!(!TickKind::Progressed.is_terminal());
                assert!(!TickKind::ReportRefused.is_terminal());
                assert!(TickKind::Completed.is_terminal());
                assert!(!TickKind::Blocked.is_terminal());
                assert!(TickKind::Stuck.is_terminal());
                assert!(!TickKind::Idle.is_terminal());
            }
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_unknown_wire_values() {
            for &kind in TickKind::members() {
                let encoded = serde_json::to_string(&kind);
                assert!(encoded.is_ok());
                if let Ok(json) = encoded {
                    assert_eq!(serde_json::from_str::<TickKind>(&json).ok(), Some(kind));
                }
            }
            assert!(serde_json::from_str::<TickKind>("\"unknown\"").is_err());
        }
    }

    mod tick_mode {
        use super::*;

        #[test]
        fn enforces_two_state_closed_set_wire_round_trip() {
            assert_eq!(TickMode::members(), &[TickMode::Normal, TickMode::DrainOnly]);
            for (idx, &mode) in TickMode::members().iter().enumerate() {
                assert_eq!(mode.index(), idx);
                assert_eq!(*mode.refined_index().as_inner(), idx);
                assert_eq!(TickMode::verus_from_index(idx), Some(mode));
                assert_eq!(TickMode::parse(mode.as_str()), Ok(mode));
                assert_eq!(TickMode::from_str(mode.as_str()), Ok(mode));
                assert_eq!(TickMode::verus_parse_bytes(mode.as_str().as_bytes()), Some(mode));
                assert_eq!(mode.to_string(), mode.as_str());
            }
            assert_eq!(TickMode::verus_from_index(2), None);
            assert_eq!(TickMode::verus_parse_bytes(b"unknown"), None);
            assert!(TickMode::parse("unknown").is_err());
            assert!(TickMode::from_str("unknown").is_err());
        }

        mod allows_job_submission {
            use super::*;

            #[test]
            fn returns_true_only_for_normal_mode() {
                assert!(TickMode::Normal.allows_job_submission());
                assert!(!TickMode::DrainOnly.allows_job_submission());
            }
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_unknown_wire_values() {
            for &mode in TickMode::members() {
                let encoded = serde_json::to_string(&mode);
                assert!(encoded.is_ok());
                if let Ok(json) = encoded {
                    assert_eq!(serde_json::from_str::<TickMode>(&json).ok(), Some(mode));
                }
            }
            assert!(serde_json::from_str::<TickMode>("\"unknown\"").is_err());
        }
    }

    mod worker_job_ownership {
        use super::*;

        #[test]
        fn enforces_two_state_closed_set_wire_round_trip() {
            assert_eq!(
                WorkerJobOwnership::members(),
                &[WorkerJobOwnership::Unknown, WorkerJobOwnership::Owned]
            );
            for (idx, &ownership) in WorkerJobOwnership::members().iter().enumerate() {
                assert_eq!(ownership.index(), idx);
                assert_eq!(*ownership.refined_index().as_inner(), idx);
                assert_eq!(WorkerJobOwnership::verus_from_index(idx), Some(ownership));
                assert_eq!(WorkerJobOwnership::parse(ownership.as_str()), Ok(ownership));
                assert_eq!(WorkerJobOwnership::from_str(ownership.as_str()), Ok(ownership));
                assert_eq!(
                    WorkerJobOwnership::verus_parse_bytes(ownership.as_str().as_bytes()),
                    Some(ownership)
                );
                assert_eq!(ownership.to_string(), ownership.as_str());
            }
            assert_eq!(WorkerJobOwnership::verus_from_index(2), None);
            assert_eq!(WorkerJobOwnership::verus_parse_bytes(b"other"), None);
            assert!(WorkerJobOwnership::parse("other").is_err());
            assert!(WorkerJobOwnership::from_str("other").is_err());
        }

        mod is_owned {
            use super::*;

            #[test]
            fn returns_true_only_for_owned() {
                assert!(!WorkerJobOwnership::Unknown.is_owned());
                assert!(WorkerJobOwnership::Owned.is_owned());
            }
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_unknown_wire_values() {
            for &ownership in WorkerJobOwnership::members() {
                let encoded = serde_json::to_string(&ownership);
                assert!(encoded.is_ok());
                if let Ok(json) = encoded {
                    assert_eq!(
                        serde_json::from_str::<WorkerJobOwnership>(&json).ok(),
                        Some(ownership)
                    );
                }
            }
            assert!(serde_json::from_str::<WorkerJobOwnership>("\"other\"").is_err());
        }
    }

    mod worker_report_digest {
        use super::super::WorkerReportDigest;

        mod from_parts {
            use super::*;

            #[test]
            fn constructs_digest_from_high_and_low_halves() {
                let d =
                    WorkerReportDigest::from_parts(0x1111_2222_3333_4444, 0x5555_6666_7777_8888);
                assert_eq!(d.high(), 0x1111_2222_3333_4444);
                assert_eq!(d.low(), 0x5555_6666_7777_8888);
                assert_eq!(
                    d.as_u128(),
                    (u128::from(0x1111_2222_3333_4444_u64) << 64)
                        | u128::from(0x5555_6666_7777_8888_u64)
                );
            }
        }

        mod high {
            use super::*;

            #[test]
            fn returns_upper_64_bits() {
                assert_eq!(WorkerReportDigest::from_parts(42, 99).high(), 42);
            }
        }

        mod low {
            use super::*;

            #[test]
            fn returns_lower_64_bits() {
                assert_eq!(WorkerReportDigest::from_parts(42, 99).low(), 99);
            }
        }

        mod from_u128 {
            use super::*;

            #[test]
            fn round_trips_128_bit_value() {
                let raw = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210_u128;
                let digest = WorkerReportDigest::from_u128(raw);
                assert_eq!(digest.as_u128(), raw);
                assert_ne!(digest, WorkerReportDigest::from_u128(raw ^ 1));
            }
        }

        mod as_u128 {
            use super::*;

            #[test]
            fn reconstructs_high_and_low_bits_losslessly() {
                assert_eq!(WorkerReportDigest::from_u128(0).as_u128(), 0);
                assert_eq!(WorkerReportDigest::from_u128(u128::MAX).as_u128(), u128::MAX);
                assert_eq!(WorkerReportDigest::from_u128(1u128 << 64).as_u128(), 1u128 << 64);
            }
        }
    }

    mod session_origin_digest {
        use super::*;

        mod from_parts {
            use super::*;

            #[test]
            fn constructs_digest_from_high_and_low_halves() {
                let d =
                    SessionOriginDigest::from_parts(0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210);
                assert_eq!(d.high(), 0x0123_4567_89ab_cdef);
                assert_eq!(d.low(), 0xfedc_ba98_7654_3210);
                assert_eq!(d.to_string(), "0123456789abcdeffedcba9876543210");
            }
        }

        mod from_u128 {
            use super::*;

            #[test]
            fn splits_128_bit_value_into_big_endian_halves() {
                let d = SessionOriginDigest::from_u128(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210);
                assert_eq!(
                    d,
                    SessionOriginDigest::from_parts(0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210)
                );
            }
        }

        mod high {
            use super::*;

            #[test]
            fn returns_upper_64_bits() {
                let d =
                    SessionOriginDigest::from_parts(0x1111_2222_3333_4444, 0x5555_6666_7777_8888);
                assert_eq!(d.high(), 0x1111_2222_3333_4444);
            }
        }

        mod low {
            use super::*;

            #[test]
            fn returns_lower_64_bits() {
                let d =
                    SessionOriginDigest::from_parts(0x1111_2222_3333_4444, 0x5555_6666_7777_8888);
                assert_eq!(d.low(), 0x5555_6666_7777_8888);
            }
        }

        mod as_u128 {
            use super::*;

            #[test]
            fn reconstructs_big_endian_128_bit_value() {
                let raw = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210;
                assert_eq!(SessionOriginDigest::from_u128(raw).as_u128(), raw);
            }
        }

        mod from_bytes {
            use super::*;

            #[test]
            fn hashes_bytes_deterministically_with_fnv1a_128() {
                let empty = SessionOriginDigest::from_bytes(b"");
                assert_eq!(empty.to_string(), "6c62272e07bb014262b821756295c58d");
                let foobar = SessionOriginDigest::from_bytes(b"foobar");
                assert_eq!(foobar.to_string(), "343e1662793c64bf6f0d3597ba446f18");
                assert_ne!(empty, foobar);
            }
        }

        mod with_run_salt {
            use super::*;

            #[test]
            fn disambiguates_distinct_run_salts_deterministically() {
                let base = SessionOriginDigest::from_bytes(b"same-plan");
                let s1 = SessionRunSalt::const_new::<1>();
                let s2 = SessionRunSalt::const_new::<2>();
                let d1 = base.with_run_salt(s1);
                let d1_again = base.with_run_salt(s1);
                let d2 = base.with_run_salt(s2);
                assert_eq!(d1, d1_again);
                assert_ne!(d1, base);
                assert_ne!(d1, d2);
            }
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_denies_unknown_fields() {
            let d = SessionOriginDigest::from_u128(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210);
            let encoded = serde_json::to_string(&d);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<SessionOriginDigest>(&json).ok(), Some(d));
            }
            assert!(
                serde_json::from_str::<SessionOriginDigest>(r#"{"high":1,"low":2,"extra":true}"#)
                    .is_err()
            );
        }
    }

    mod session_binding {
        use super::*;

        mod new {
            use super::*;

            #[test]
            fn pairs_session_id_and_origin_digest() {
                let sid = SessionId::const_new::<42>();
                let digest = SessionOriginDigest::from_bytes(b"origin-a");
                let binding = SessionBinding::new(sid, digest);
                assert_eq!(binding.session_id(), sid);
                assert_eq!(binding.origin_digest(), digest);
                assert_eq!(binding.to_string(), format!("session {sid} ({digest})"));
            }
        }

        mod session_id {
            use super::*;

            #[test]
            fn returns_bound_session_id() {
                let sid = SessionId::const_new::<7>();
                let binding = SessionBinding::new(sid, SessionOriginDigest::from_parts(1, 2));
                assert_eq!(binding.session_id(), sid);
            }
        }

        mod origin_digest {
            use super::*;

            #[test]
            fn returns_bound_origin_digest() {
                let digest = SessionOriginDigest::from_parts(9, 10);
                let binding = SessionBinding::new(SessionId::const_new::<7>(), digest);
                assert_eq!(binding.origin_digest(), digest);
            }
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_denies_unknown_fields() {
            let binding = SessionBinding::new(
                SessionId::const_new::<42>(),
                SessionOriginDigest::from_bytes(b"origin-a"),
            );
            let encoded = serde_json::to_string(&binding);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<SessionBinding>(&json).ok(), Some(binding));
            }
            assert!(
                serde_json::from_str::<SessionBinding>(
                    r#"{"session_id":42,"origin_digest":{"high":1,"low":2},"extra":1}"#
                )
                .is_err()
            );
        }
    }

    mod worker_session_slot {
        use super::*;

        mod new {
            use super::*;

            #[test]
            fn constructs_unbound_slot_matching_default() {
                let slot = WorkerSessionSlot::new();
                assert_eq!(slot, WorkerSessionSlot::default());
                assert_eq!(slot.binding(), None);
            }
        }

        mod binding {
            use super::*;

            #[test]
            fn returns_none_until_bound_then_returns_bound_session() {
                let mut slot = WorkerSessionSlot::new();
                assert_eq!(slot.binding(), None);
                let b = SessionBinding::new(
                    SessionId::const_new::<1>(),
                    SessionOriginDigest::from_bytes(b"slot"),
                );
                assert_eq!(slot.bind_or_verify(b), Ok(()));
                assert_eq!(slot.binding(), Some(b));
            }
        }

        mod bind_or_verify {
            use super::*;

            #[test]
            fn binds_once_succeeds_idempotently_and_rejects_mismatches_without_overwrite() {
                let b_a = SessionBinding::new(
                    SessionId::const_new::<41>(),
                    SessionOriginDigest::from_bytes(b"goal-A"),
                );
                let b_b_same_id = SessionBinding::new(
                    SessionId::const_new::<41>(),
                    SessionOriginDigest::from_bytes(b"goal-B"),
                );
                let b_c_diff_id = SessionBinding::new(
                    SessionId::const_new::<42>(),
                    SessionOriginDigest::from_bytes(b"goal-A"),
                );

                let mut slot = WorkerSessionSlot::new();
                assert_eq!(slot.bind_or_verify(b_a), Ok(()));
                assert_eq!(slot.binding(), Some(b_a));
                assert_eq!(slot.bind_or_verify(b_a), Ok(()));
                assert_eq!(slot.binding(), Some(b_a));

                assert_eq!(slot.bind_or_verify(b_b_same_id), Err(b_a));
                assert_eq!(slot.binding(), Some(b_a));
                assert_eq!(slot.bind_or_verify(b_c_diff_id), Err(b_a));
                assert_eq!(slot.binding(), Some(b_a));
            }
        }

        mod bind_or_verify_with_state {
            use super::*;

            #[test]
            fn rejects_dirty_unbound_binds_clean_and_allows_idempotent_bound_reattach() {
                let b_a = SessionBinding::new(
                    SessionId::const_new::<41>(),
                    SessionOriginDigest::from_bytes(b"goal-A"),
                );
                let b_b = SessionBinding::new(
                    SessionId::const_new::<42>(),
                    SessionOriginDigest::from_bytes(b"goal-B"),
                );

                let mut slot = WorkerSessionSlot::new();
                assert_eq!(
                    slot.bind_or_verify_with_state(b_a, WorkerRetentionState::RetainingWork),
                    Err(WorkerSessionError::DirtyUnbound)
                );
                assert_eq!(slot.binding(), None);

                assert_eq!(
                    slot.bind_or_verify_with_state(b_a, WorkerRetentionState::Clean),
                    Ok(())
                );
                assert_eq!(slot.binding(), Some(b_a));
                assert_eq!(
                    slot.bind_or_verify_with_state(b_a, WorkerRetentionState::RetainingWork),
                    Ok(())
                );
                assert_eq!(
                    slot.bind_or_verify_with_state(b_b, WorkerRetentionState::Clean),
                    Err(WorkerSessionError::AlreadyBound(b_a))
                );
                assert_eq!(slot.binding(), Some(b_a));
            }
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_for_unbound_and_bound_slots_and_denies_unknown_fields() {
            let empty = WorkerSessionSlot::new();
            let empty_json = serde_json::to_string(&empty);
            assert!(empty_json.is_ok());
            if let Ok(json) = empty_json {
                assert_eq!(serde_json::from_str::<WorkerSessionSlot>(&json).ok(), Some(empty));
            }

            let mut bound = WorkerSessionSlot::new();
            let binding = SessionBinding::new(
                SessionId::const_new::<42>(),
                SessionOriginDigest::from_bytes(b"slot-serde"),
            );
            assert_eq!(bound.bind_or_verify(binding), Ok(()));
            let bound_json = serde_json::to_string(&bound);
            assert!(bound_json.is_ok());
            if let Ok(json) = bound_json {
                assert_eq!(serde_json::from_str::<WorkerSessionSlot>(&json).ok(), Some(bound));
            }

            assert!(
                serde_json::from_str::<WorkerSessionSlot>(r#"{"bound":null,"extra":true}"#)
                    .is_err()
            );
        }
    }

    mod worker_retention_state {
        use super::*;

        #[test]
        fn enforces_two_state_closed_set_wire_round_trip() {
            assert_eq!(
                WorkerRetentionState::members(),
                &[WorkerRetentionState::Clean, WorkerRetentionState::RetainingWork]
            );
            for (idx, &state) in WorkerRetentionState::members().iter().enumerate() {
                assert_eq!(state.index(), idx);
                assert_eq!(*state.refined_index().as_inner(), idx);
                assert_eq!(WorkerRetentionState::verus_from_index(idx), Some(state));
                assert_eq!(WorkerRetentionState::parse(state.as_str()), Ok(state));
                assert_eq!(WorkerRetentionState::from_str(state.as_str()), Ok(state));
                assert_eq!(
                    WorkerRetentionState::verus_parse_bytes(state.as_str().as_bytes()),
                    Some(state)
                );
                assert_eq!(state.to_string(), state.as_str());
            }
            assert_eq!(WorkerRetentionState::verus_from_index(2), None);
            assert_eq!(WorkerRetentionState::verus_parse_bytes(b"other"), None);
            assert!(WorkerRetentionState::parse("other").is_err());
        }

        mod is_clean {
            use super::*;

            #[test]
            fn returns_true_only_for_clean() {
                assert!(WorkerRetentionState::Clean.is_clean());
                assert!(!WorkerRetentionState::RetainingWork.is_clean());
            }
        }

        mod has_retained_work {
            use super::*;

            #[test]
            fn returns_true_only_for_retaining_work() {
                assert!(!WorkerRetentionState::Clean.has_retained_work());
                assert!(WorkerRetentionState::RetainingWork.has_retained_work());
            }
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_unknown_wire_values() {
            for &state in WorkerRetentionState::members() {
                let encoded = serde_json::to_string(&state);
                assert!(encoded.is_ok());
                if let Ok(json) = encoded {
                    assert_eq!(
                        serde_json::from_str::<WorkerRetentionState>(&json).ok(),
                        Some(state)
                    );
                }
            }
            assert!(serde_json::from_str::<WorkerRetentionState>("\"other\"").is_err());
        }
    }

    mod worker_session_error {
        use super::*;

        #[test]
        fn displays_both_variants() {
            let b = SessionBinding::new(
                SessionId::const_new::<7>(),
                SessionOriginDigest::from_bytes(b"err"),
            );
            assert!(WorkerSessionError::AlreadyBound(b).to_string().contains("already bound"));
            assert!(WorkerSessionError::DirtyUnbound.to_string().contains("retained work"));
        }
    }

    mod log_tail_health {
        use super::*;

        #[test]
        fn round_trips_closed_set_and_reports_torn_state() {
            assert_eq!(
                LogTailHealth::members(),
                &[LogTailHealth::Clean, LogTailHealth::TornTrailingLine]
            );
            assert!(!LogTailHealth::Clean.is_torn());
            assert!(LogTailHealth::TornTrailingLine.is_torn());
            for (idx, &health) in LogTailHealth::members().iter().enumerate() {
                assert_eq!(LogTailHealth::verus_from_index(idx), Some(health));
                assert_eq!(LogTailHealth::parse(health.as_str()), Ok(health));
                assert_eq!(LogTailHealth::from_str(health.as_str()), Ok(health));
                assert_eq!(
                    LogTailHealth::verus_parse_bytes(health.as_str().as_bytes()),
                    Some(health)
                );
            }
            assert_eq!(LogTailHealth::verus_from_index(2), None);
            assert!(LogTailHealth::parse("unknown").is_err());
        }
    }

    mod job_report_seq {
        use super::super::JobReportSeq;

        #[test]
        fn enforces_positive_i64_max_bounds_and_next_progression() {
            assert_eq!(JobReportSeq::INITIAL.as_u64(), 1);
            assert_eq!(JobReportSeq::INITIAL.next().map(JobReportSeq::as_u64), Some(2));
            assert_eq!(JobReportSeq::MAX.as_u64(), 9_223_372_036_854_775_807);
            assert_eq!(JobReportSeq::MAX.next(), None);
            assert!(JobReportSeq::try_new(0).is_err());
            assert!(JobReportSeq::try_new(9_223_372_036_854_775_808).is_err());
        }
    }

    mod check_report_seq {
        use super::super::{JobReportSeq, ReportSeqDisposition, check_report_seq};

        #[test]
        fn classifies_in_order_future_and_stale_sequences() {
            let s1 = JobReportSeq::const_new::<1>();
            let s2 = JobReportSeq::const_new::<2>();
            let s3 = JobReportSeq::const_new::<3>();
            assert_eq!(check_report_seq(s2, s2), ReportSeqDisposition::InOrder);
            assert_eq!(check_report_seq(s2, s3), ReportSeqDisposition::OutOfOrderFuture);
            assert_eq!(check_report_seq(s2, s1), ReportSeqDisposition::StaleOrDuplicate);
            assert_eq!(
                ReportSeqDisposition::members(),
                &[
                    ReportSeqDisposition::InOrder,
                    ReportSeqDisposition::OutOfOrderFuture,
                    ReportSeqDisposition::StaleOrDuplicate,
                ]
            );
            for (idx, &disp) in ReportSeqDisposition::members().iter().enumerate() {
                assert_eq!(ReportSeqDisposition::verus_from_index(idx), Some(disp));
                assert_eq!(ReportSeqDisposition::parse(disp.as_str()), Ok(disp));
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_kernel::SessionId;
    use verin::ClosedSet;

    use super::{
        ArtifactDigest, ArtifactStatus, LogTailHealth, SessionBinding, SessionOriginDigest,
        SessionRunSalt, TickKind, TickMode, WorkerJobOwnership, WorkerRetentionState,
        WorkerSessionError, WorkerSessionSlot, fnv1a_128_hex,
    };

    mod fnv1a_128_hex {
        use super::*;

        proptest! {
            #[test]
            fn always_produces_32_lowercase_hex_bytes(bytes in prop::collection::vec(any::<u8>(), 0..=256)) {
                let hex = fnv1a_128_hex(&bytes);
                prop_assert_eq!(hex.len(), 32);
                prop_assert!(hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
                prop_assert_eq!(hex, fnv1a_128_hex(&bytes));
            }
        }
    }

    mod artifact_digest {
        use super::*;

        proptest! {
            #[test]
            fn try_new_matches_exact_length_and_lowercase_hex(raw in "[0-9a-fA-Fg]{0,40}") {
                let expected_ok = raw.len() == 32
                    && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
                let parsed = ArtifactDigest::try_new(raw.clone());
                prop_assert_eq!(parsed.is_ok(), expected_ok);
                if let Ok(digest) = parsed {
                    prop_assert_eq!(digest.as_str(), raw.as_str());
                }
            }
        }

        mod from_bytes {
            use super::*;

            proptest! {
                #[test]
                fn succeeds_for_any_byte_slice_and_matches_fnv1a_128_hex(
                    bytes in prop::collection::vec(any::<u8>(), 0..=256)
                ) {
                    let digest = ArtifactDigest::from_bytes(&bytes);
                    prop_assert!(digest.is_ok());
                    if let Ok(d) = digest {
                        let expected = fnv1a_128_hex(&bytes);
                        prop_assert_eq!(d.as_str(), expected.as_str());
                    }
                }
            }
        }

        mod first_hex_byte {
            use super::*;

            proptest! {
                #[test]
                fn equals_leading_byte_of_digest_str(raw in "[0-9a-f]{32}") {
                    let expected = raw.as_bytes()[0];
                    let digest = ArtifactDigest::try_new(raw);
                    prop_assert_eq!(digest.as_ref().map(ArtifactDigest::first_hex_byte), Ok(expected));
                }
            }
        }
    }

    mod artifact_status {
        use super::*;

        proptest! {
            #[test]
            fn index_and_wire_representation_round_trip(idx in 0usize..5) {
                let status = ArtifactStatus::members()[idx];
                prop_assert_eq!(status.index(), idx);
                prop_assert_eq!(ArtifactStatus::verus_from_index(idx), Some(status));
                prop_assert_eq!(ArtifactStatus::parse(status.as_str()), Ok(status));
                prop_assert_eq!(
                    ArtifactStatus::verus_parse_bytes(status.as_str().as_bytes()),
                    Some(status)
                );
            }
        }

        mod is_available {
            use super::*;

            proptest! {
                #[test]
                fn matches_available_variant(idx in 0usize..5) {
                    let status = ArtifactStatus::members()[idx];
                    prop_assert_eq!(status.is_available(), status == ArtifactStatus::Available);
                }
            }
        }

        mod is_retryable {
            use super::*;

            proptest! {
                #[test]
                fn matches_transiently_unavailable_variant(idx in 0usize..5) {
                    let status = ArtifactStatus::members()[idx];
                    prop_assert_eq!(
                        status.is_retryable(),
                        status == ArtifactStatus::TransientlyUnavailable
                    );
                }
            }
        }
    }

    mod tick_kind {
        use super::*;

        proptest! {
            #[test]
            fn index_and_wire_representation_round_trip(idx in 0usize..6) {
                let kind = TickKind::members()[idx];
                prop_assert_eq!(kind.index(), idx);
                prop_assert_eq!(TickKind::verus_from_index(idx), Some(kind));
                prop_assert_eq!(TickKind::parse(kind.as_str()), Ok(kind));
                prop_assert_eq!(TickKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
            }
        }

        mod made_progress {
            use super::*;

            proptest! {
                #[test]
                fn matches_progressed_or_report_refused(idx in 0usize..6) {
                    let kind = TickKind::members()[idx];
                    prop_assert_eq!(
                        kind.made_progress(),
                        matches!(kind, TickKind::Progressed | TickKind::ReportRefused)
                    );
                }
            }
        }

        mod is_terminal {
            use super::*;

            proptest! {
                #[test]
                fn matches_completed_or_stuck(idx in 0usize..6) {
                    let kind = TickKind::members()[idx];
                    prop_assert_eq!(
                        kind.is_terminal(),
                        matches!(kind, TickKind::Completed | TickKind::Stuck)
                    );
                }
            }
        }
    }

    mod tick_mode {
        use super::*;

        proptest! {
            #[test]
            fn index_and_wire_representation_round_trip(idx in 0usize..2) {
                let mode = TickMode::members()[idx];
                prop_assert_eq!(mode.index(), idx);
                prop_assert_eq!(TickMode::verus_from_index(idx), Some(mode));
                prop_assert_eq!(TickMode::parse(mode.as_str()), Ok(mode));
                prop_assert_eq!(TickMode::verus_parse_bytes(mode.as_str().as_bytes()), Some(mode));
            }
        }

        mod allows_job_submission {
            use super::*;

            proptest! {
                #[test]
                fn matches_normal_variant(idx in 0usize..2) {
                    let mode = TickMode::members()[idx];
                    prop_assert_eq!(mode.allows_job_submission(), matches!(mode, TickMode::Normal));
                }
            }
        }
    }

    mod worker_job_ownership {
        use super::*;

        proptest! {
            #[test]
            fn index_and_wire_representation_round_trip(idx in 0usize..2) {
                let ownership = WorkerJobOwnership::members()[idx];
                prop_assert_eq!(ownership.index(), idx);
                prop_assert_eq!(WorkerJobOwnership::verus_from_index(idx), Some(ownership));
                prop_assert_eq!(WorkerJobOwnership::parse(ownership.as_str()), Ok(ownership));
                prop_assert_eq!(
                    WorkerJobOwnership::verus_parse_bytes(ownership.as_str().as_bytes()),
                    Some(ownership)
                );
            }
        }

        mod is_owned {
            use super::*;

            proptest! {
                #[test]
                fn matches_owned_variant(idx in 0usize..2) {
                    let ownership = WorkerJobOwnership::members()[idx];
                    prop_assert_eq!(ownership.is_owned(), ownership == WorkerJobOwnership::Owned);
                }
            }
        }
    }

    mod worker_report_digest {
        use proptest::prelude::*;

        use super::super::WorkerReportDigest;

        mod from_parts {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_any_high_and_low_halves(high in any::<u64>(), low in any::<u64>()) {
                    let digest = WorkerReportDigest::from_parts(high, low);
                    prop_assert_eq!(digest.high(), high);
                    prop_assert_eq!(digest.low(), low);
                    prop_assert_eq!(
                        digest.as_u128(),
                        (u128::from(high) << 64) | u128::from(low)
                    );
                }
            }
        }

        mod high {
            use super::*;

            proptest! {
                #[test]
                fn equals_upper_64_bits_for_any_u128(value in any::<u128>()) {
                    let digest = WorkerReportDigest::from_u128(value);
                    prop_assert_eq!(u128::from(digest.high()), value >> 64);
                }
            }
        }

        mod low {
            use super::*;

            proptest! {
                #[test]
                fn equals_lower_64_bits_for_any_u128(value in any::<u128>()) {
                    let digest = WorkerReportDigest::from_u128(value);
                    prop_assert_eq!(u128::from(digest.low()), value & u128::from(u64::MAX));
                }
            }
        }

        mod from_u128 {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_any_u128_value(value in any::<u128>()) {
                    let digest = WorkerReportDigest::from_u128(value);
                    prop_assert_eq!(digest.as_u128(), value);
                    prop_assert_ne!(digest, WorkerReportDigest::from_u128(value ^ 1));
                }
            }
        }

        mod as_u128 {
            use super::*;

            proptest! {
                #[test]
                fn preserves_all_128_bits(a in any::<u128>(), b in any::<u128>()) {
                    let da = WorkerReportDigest::from_u128(a);
                    let db = WorkerReportDigest::from_u128(b);
                    prop_assert_eq!(da.as_u128(), a);
                    prop_assert_eq!(da == db, a == b);
                }
            }
        }
    }

    mod session_origin_digest {
        use super::*;

        mod from_parts {
            use super::*;

            proptest! {
                #[test]
                fn preserves_high_and_low_halves(high in any::<u64>(), low in any::<u64>()) {
                    let d = SessionOriginDigest::from_parts(high, low);
                    prop_assert_eq!(d.high(), high);
                    prop_assert_eq!(d.low(), low);
                    prop_assert_eq!(d.to_string().len(), 32);
                }
            }
        }

        mod from_u128 {
            use super::*;

            proptest! {
                #[test]
                fn splits_and_round_trips_any_u128(value in any::<u128>()) {
                    let d = SessionOriginDigest::from_u128(value);
                    prop_assert_eq!(d.as_u128(), value);
                    prop_assert_eq!(SessionOriginDigest::from_parts(d.high(), d.low()), d);
                }
            }
        }

        mod high {
            use super::*;

            proptest! {
                #[test]
                fn extracts_upper_64_bits(high in any::<u64>(), low in any::<u64>()) {
                    prop_assert_eq!(SessionOriginDigest::from_parts(high, low).high(), high);
                }
            }
        }

        mod low {
            use super::*;

            proptest! {
                #[test]
                fn extracts_lower_64_bits(high in any::<u64>(), low in any::<u64>()) {
                    prop_assert_eq!(SessionOriginDigest::from_parts(high, low).low(), low);
                }
            }
        }

        mod as_u128 {
            use super::*;

            proptest! {
                #[test]
                fn reconstructs_value_from_parts(high in any::<u64>(), low in any::<u64>()) {
                    let expected = (u128::from(high) << 64) | u128::from(low);
                    prop_assert_eq!(SessionOriginDigest::from_parts(high, low).as_u128(), expected);
                }
            }
        }

        mod from_bytes {
            use super::*;

            proptest! {
                #[test]
                fn matches_fnv1a_128_hex_for_any_slice(
                    bytes in prop::collection::vec(any::<u8>(), 0..=128)
                ) {
                    let from_bytes = SessionOriginDigest::from_bytes(&bytes);
                    prop_assert_eq!(from_bytes.to_string(), fnv1a_128_hex(&bytes));
                }
            }
        }

        mod with_run_salt {
            use core::num::NonZeroU64;

            use super::*;

            proptest! {
                #[test]
                fn is_deterministic_and_separates_distinct_salts(
                    high in any::<u64>(),
                    low in any::<u64>(),
                    salt_a_raw in 1u64..=9_223_372_036_854_775_807,
                    salt_b_raw in 1u64..=9_223_372_036_854_775_807,
                ) {
                    if let (Some(nz_a), Some(nz_b)) =
                        (NonZeroU64::new(salt_a_raw), NonZeroU64::new(salt_b_raw))
                        && let (Ok(salt_a), Ok(salt_b)) = (
                            SessionRunSalt::try_new(nz_a),
                            SessionRunSalt::try_new(nz_b),
                        )
                    {
                        let base = SessionOriginDigest::from_parts(high, low);
                        let da = base.with_run_salt(salt_a);
                        let db = base.with_run_salt(salt_b);
                        prop_assert_eq!(da, base.with_run_salt(salt_a));
                        prop_assert_ne!(da, base);
                        prop_assert_ne!(db, base);
                        if salt_a == salt_b {
                            prop_assert_eq!(da, db);
                        } else {
                            prop_assert_ne!(da, db);
                        }
                    }
                }
            }
        }

        #[cfg(feature = "serde")]
        proptest! {
            #[test]
            fn round_trips_json_for_any_digest(high in any::<u64>(), low in any::<u64>()) {
                let d = SessionOriginDigest::from_parts(high, low);
                let json = serde_json::to_string(&d);
                prop_assert!(json.is_ok());
                if let Ok(encoded) = json {
                    prop_assert_eq!(serde_json::from_str::<SessionOriginDigest>(&encoded).ok(), Some(d));
                }
            }
        }
    }

    mod session_binding {
        use super::*;

        mod new {
            use super::*;

            proptest! {
                #[test]
                fn pairs_any_session_id_and_digest(
                    raw_sid in 1u64..=10_000,
                    high in any::<u64>(),
                    low in any::<u64>(),
                ) {
                    if let Ok(sid) = SessionId::try_new(raw_sid) {
                        let digest = SessionOriginDigest::from_parts(high, low);
                        let binding = SessionBinding::new(sid, digest);
                        prop_assert_eq!(binding.session_id(), sid);
                        prop_assert_eq!(binding.origin_digest(), digest);
                    }
                }
            }
        }

        mod session_id {
            use super::*;

            proptest! {
                #[test]
                fn returns_bound_session_id(raw_sid in 1u64..=10_000, digest in any::<u128>()) {
                    if let Ok(sid) = SessionId::try_new(raw_sid) {
                        let binding = SessionBinding::new(sid, SessionOriginDigest::from_u128(digest));
                        prop_assert_eq!(binding.session_id(), sid);
                    }
                }
            }
        }

        mod origin_digest {
            use super::*;

            proptest! {
                #[test]
                fn returns_bound_origin_digest(raw_sid in 1u64..=10_000, digest in any::<u128>()) {
                    if let Ok(sid) = SessionId::try_new(raw_sid) {
                        let expected = SessionOriginDigest::from_u128(digest);
                        let binding = SessionBinding::new(sid, expected);
                        prop_assert_eq!(binding.origin_digest(), expected);
                    }
                }
            }
        }

        #[cfg(feature = "serde")]
        proptest! {
            #[test]
            fn round_trips_json_for_any_binding(
                raw_sid in 1u64..=10_000,
                high in any::<u64>(),
                low in any::<u64>(),
            ) {
                if let Ok(sid) = SessionId::try_new(raw_sid) {
                    let binding = SessionBinding::new(sid, SessionOriginDigest::from_parts(high, low));
                    let json = serde_json::to_string(&binding);
                    prop_assert!(json.is_ok());
                    if let Ok(encoded) = json {
                        prop_assert_eq!(serde_json::from_str::<SessionBinding>(&encoded).ok(), Some(binding));
                    }
                }
            }
        }
    }

    mod worker_session_slot {
        use super::*;

        mod new {
            use super::*;

            proptest! {
                #[test]
                fn always_starts_unbound(_unit in any::<u8>()) {
                    prop_assert_eq!(WorkerSessionSlot::new().binding(), None);
                }
            }
        }

        mod binding {
            use super::*;

            proptest! {
                #[test]
                fn reflects_none_before_bind_and_some_after(
                    raw_sid in 1u64..=10_000,
                    digest in any::<u128>(),
                ) {
                    if let Ok(sid) = SessionId::try_new(raw_sid) {
                        let b = SessionBinding::new(sid, SessionOriginDigest::from_u128(digest));
                        let mut slot = WorkerSessionSlot::new();
                        prop_assert_eq!(slot.binding(), None);
                        prop_assert_eq!(slot.bind_or_verify(b), Ok(()));
                        prop_assert_eq!(slot.binding(), Some(b));
                    }
                }
            }
        }

        mod bind_or_verify {
            use super::*;

            proptest! {
                #[test]
                fn enforces_write_once_idempotence_and_mismatch_immutability(
                    raw_sid_a in 1u64..=10_000,
                    raw_sid_b in 1u64..=10_000,
                    digest_a in any::<u128>(),
                    digest_b in any::<u128>(),
                ) {
                    if let (Ok(sid_a), Ok(sid_b)) =
                        (SessionId::try_new(raw_sid_a), SessionId::try_new(raw_sid_b))
                    {
                        let b_a =
                            SessionBinding::new(sid_a, SessionOriginDigest::from_u128(digest_a));
                        let b_b =
                            SessionBinding::new(sid_b, SessionOriginDigest::from_u128(digest_b));
                        let mut slot = WorkerSessionSlot::new();
                        prop_assert_eq!(slot.binding(), None);
                        prop_assert_eq!(slot.bind_or_verify(b_a), Ok(()));
                        prop_assert_eq!(slot.binding(), Some(b_a));
                        prop_assert_eq!(slot.bind_or_verify(b_a), Ok(()));
                        if b_a == b_b {
                            prop_assert_eq!(slot.bind_or_verify(b_b), Ok(()));
                        } else {
                            prop_assert_eq!(slot.bind_or_verify(b_b), Err(b_a));
                        }
                        prop_assert_eq!(slot.binding(), Some(b_a));
                    }
                }
            }
        }

        mod bind_or_verify_with_state {
            use super::*;

            proptest! {
                #[test]
                fn enforces_clean_bind_and_dirty_unbound_rejection(
                    raw_sid_a in 1u64..=10_000,
                    raw_sid_b in 1u64..=10_000,
                    digest_a in any::<u128>(),
                    digest_b in any::<u128>(),
                    clean_idx in 0usize..2,
                ) {
                    if let (Ok(sid_a), Ok(sid_b)) =
                        (SessionId::try_new(raw_sid_a), SessionId::try_new(raw_sid_b))
                    {
                        let b_a = SessionBinding::new(sid_a, SessionOriginDigest::from_u128(digest_a));
                        let b_b = SessionBinding::new(sid_b, SessionOriginDigest::from_u128(digest_b));
                        let retention = WorkerRetentionState::members()[clean_idx];
                        let mut slot = WorkerSessionSlot::new();
                        if retention.is_clean() {
                            prop_assert_eq!(slot.bind_or_verify_with_state(b_a, retention), Ok(()));
                            prop_assert_eq!(slot.binding(), Some(b_a));
                            prop_assert_eq!(
                                slot.bind_or_verify_with_state(
                                    b_a,
                                    WorkerRetentionState::RetainingWork,
                                ),
                                Ok(())
                            );
                            prop_assert_eq!(
                                slot.bind_or_verify_with_state(b_b, WorkerRetentionState::Clean),
                                if b_a == b_b {
                                    Ok(())
                                } else {
                                    Err(WorkerSessionError::AlreadyBound(b_a))
                                }
                            );
                            prop_assert_eq!(slot.binding(), Some(b_a));
                        } else {
                            prop_assert_eq!(
                                slot.bind_or_verify_with_state(b_a, retention),
                                Err(WorkerSessionError::DirtyUnbound)
                            );
                            prop_assert_eq!(slot.binding(), None);
                        }
                    }
                }
            }
        }

        #[cfg(feature = "serde")]
        proptest! {
            #[test]
            fn round_trips_json_for_unbound_or_bound_slot(
                maybe_bound in proptest::option::of((1u64..=10_000, any::<u64>(), any::<u64>()))
            ) {
                let mut slot = WorkerSessionSlot::new();
                if let Some((raw_sid, high, low)) = maybe_bound
                    && let Ok(sid) = SessionId::try_new(raw_sid)
                {
                    let binding = SessionBinding::new(sid, SessionOriginDigest::from_parts(high, low));
                    prop_assert_eq!(slot.bind_or_verify(binding), Ok(()));
                }
                let json = serde_json::to_string(&slot);
                prop_assert!(json.is_ok());
                if let Ok(encoded) = json {
                    prop_assert_eq!(serde_json::from_str::<WorkerSessionSlot>(&encoded).ok(), Some(slot));
                }
            }
        }
    }

    mod worker_retention_state {
        use super::*;

        proptest! {
            #[test]
            fn index_and_wire_representation_round_trip(idx in 0usize..2) {
                let state = WorkerRetentionState::members()[idx];
                prop_assert_eq!(state.index(), idx);
                prop_assert_eq!(WorkerRetentionState::verus_from_index(idx), Some(state));
                prop_assert_eq!(WorkerRetentionState::parse(state.as_str()), Ok(state));
                prop_assert_eq!(
                    WorkerRetentionState::verus_parse_bytes(state.as_str().as_bytes()),
                    Some(state)
                );
                #[cfg(feature = "serde")]
                {
                    let encoded = serde_json::to_string(&state);
                    prop_assert!(encoded.is_ok());
                    if let Ok(json) = encoded {
                        prop_assert_eq!(
                            serde_json::from_str::<WorkerRetentionState>(&json).ok(),
                            Some(state)
                        );
                    }
                }
            }
        }

        mod is_clean {
            use super::*;

            proptest! {
                #[test]
                fn matches_clean_variant(idx in 0usize..2) {
                    let state = WorkerRetentionState::members()[idx];
                    prop_assert_eq!(state.is_clean(), state == WorkerRetentionState::Clean);
                }
            }
        }

        mod has_retained_work {
            use super::*;

            proptest! {
                #[test]
                fn matches_retaining_work_variant(idx in 0usize..2) {
                    let state = WorkerRetentionState::members()[idx];
                    prop_assert_eq!(
                        state.has_retained_work(),
                        state == WorkerRetentionState::RetainingWork
                    );
                }
            }
        }
    }

    mod log_tail_health {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_closed_set_and_is_torn_predicate(idx in 0usize..2) {
                let health = LogTailHealth::members()[idx];
                prop_assert_eq!(LogTailHealth::verus_from_index(idx), Some(health));
                prop_assert_eq!(LogTailHealth::parse(health.as_str()), Ok(health));
                prop_assert_eq!(health.is_torn(), health == LogTailHealth::TornTrailingLine);
            }
        }
    }

    mod job_report_seq {
        use proptest::prelude::*;

        use super::super::JobReportSeq;

        proptest! {
            #[test]
            fn try_new_and_next_match_positive_i64_range(raw in any::<u64>()) {
                let in_range = (1..=9_223_372_036_854_775_807).contains(&raw);
                let parsed = JobReportSeq::try_new(raw);
                prop_assert_eq!(parsed.is_ok(), in_range);
                if let Ok(seq) = parsed {
                    prop_assert_eq!(seq.as_u64(), raw);
                    let expected_next =
                        (raw < 9_223_372_036_854_775_807).then_some(raw.saturating_add(1));
                    prop_assert_eq!(seq.next().map(JobReportSeq::as_u64), expected_next);
                }
            }
        }
    }

    mod check_report_seq {
        use proptest::prelude::*;

        use super::super::{JobReportSeq, ReportSeqDisposition, check_report_seq};

        proptest! {
            #[test]
            fn matches_total_ordering_over_full_domain(
                expected_raw in 1u64..=9_223_372_036_854_775_807,
                received_raw in 1u64..=9_223_372_036_854_775_807,
            ) {
                if let (Ok(expected), Ok(received)) =
                    (JobReportSeq::try_new(expected_raw), JobReportSeq::try_new(received_raw))
                {
                    let expected_disp = match received_raw.cmp(&expected_raw) {
                        core::cmp::Ordering::Equal => ReportSeqDisposition::InOrder,
                        core::cmp::Ordering::Greater => ReportSeqDisposition::OutOfOrderFuture,
                        core::cmp::Ordering::Less => ReportSeqDisposition::StaleOrDuplicate,
                    };
                    prop_assert_eq!(check_report_seq(expected, received), expected_disp);
                }
            }
        }
    }
}
