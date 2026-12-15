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
#[path = "../tests/unit/domain.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/domain.rs"]
mod proptests;
