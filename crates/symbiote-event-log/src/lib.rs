//! Timestamp-free causal `EventLog` foundation.
//!
//! This crate defines bounded causal identifiers and append-only admission
//! rules with zero semantic wall clock.

#![forbid(unsafe_code)]

mod causal_index;
mod log;
#[cfg(verus_keep_ghost)]
mod proofs;

use core::fmt;
use core::num::{NonZeroU16, NonZeroU32, NonZeroU64};

pub use crate::log::{
    Accepted, DEFAULT_MAX_EVENTS, DEFAULT_MAX_REJECTED, EventLog, EventLogIdSnapshot,
    RejectedIdSet, RejectedIdSetFull, RejectedIdSlot,
};

/// Unique identifier for one event producer in `1..=65535`.
///
/// Zero is invalid. Two distinct producers do not share a causal order.
/// Backed by [`NonZeroU16`] so `0` is unrepresentable in layout and
/// `Option<ProducerId>` carries zero size overhead.
#[verin::domain(1..=65535)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProducerId(NonZeroU16);

const _: () =
    assert!(core::mem::size_of::<Option<ProducerId>>() == core::mem::size_of::<ProducerId>());

/// Per-producer sequence number in `1..=9223372036854775807` (`1..=i64::MAX`).
///
/// Zero is invalid. Values above `i64::MAX` are invalid.
/// Backed by [`NonZeroU64`] so `0` is unrepresentable in layout and
/// `Option<LocalSeq>` carries zero size overhead.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalSeq(NonZeroU64);

const _: () = assert!(core::mem::size_of::<Option<LocalSeq>>() == core::mem::size_of::<LocalSeq>());

/// Unique `(ProducerId, LocalSeq)` event identifier.
///
/// Structural tuple ordering supports deterministic storage keys only.
/// This type defines no cross-producer causal order.
#[verin::model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventId {
    /// Producer that emitted this event (`1..=65535`).
    #[verin(1..=65535)]
    producer: u16,
    /// Per-producer sequence number (`1..=9223372036854775807`).
    #[verin(1..=9223372036854775807)]
    seq: u64,
}

impl fmt::Display for EventId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.producer(), self.seq())
    }
}

/// View-independent causal depth of an accepted event in `0..=65535`.
///
/// Root events with no causes have depth `0`. Every other event has depth
/// equal to `1 + max(depth(cause))` over its direct causes.
#[verin::domain(0..=65535)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CausalDepth(u16);

const _: () = assert!(core::mem::size_of::<CausalDepth>() == core::mem::size_of::<u16>());

impl CausalDepth {
    /// Depth of a root event with zero causes.
    pub const ZERO: Self = Self::const_new::<0>();

    /// Maximum permitted causal depth (`65535`).
    pub const MAX: Self = Self::const_new::<65_535>();
}

/// Bounded positive capacity for accepted events or permanently rejected
/// [`EventId`]s held in one [`EventLog`] (`1..=65_536`).
///
/// Expected realistic worst case (`1x`): `32_768` accepted events (or rejected
/// identifiers) in one long-lived causal log ([`Self::EXPECTED_WORST_CASE`]).
/// Hard ceiling (`2x`): `65_536` ([`Self::MAX`]), sized at twice the expected
/// worst case so soft-limit telemetry warns before refusal while guaranteeing
/// every admitted event stays within [`CausalDepth::MAX`] (`65_535`).
///
/// Backed by [`NonZeroU32`] (the tightest integer backing for `1..=65_536`
/// because `65_536 > u16::MAX` and `0` is excluded) so zero capacity is
/// unrepresentable and `Option<EventCapacity>` carries zero size overhead.
#[verin::domain(1..=65536)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventCapacity(NonZeroU32);

const _: () =
    assert!(core::mem::size_of::<Option<EventCapacity>>() == core::mem::size_of::<EventCapacity>());

impl EventCapacity {
    /// Minimum permitted capacity (`1`).
    pub const MIN: Self = Self::const_new::<1>();

    /// Expected realistic worst-case (`1x`) soft-limit watermark (`32_768`).
    ///
    /// Crossing this threshold signals that a log is approaching the `2x`
    /// hard ceiling ([`Self::MAX`] = `65_536`).
    pub const EXPECTED_WORST_CASE: Self = Self::const_new::<32_768>();

    /// Maximum permitted capacity (`65_536`), sized at `2x`
    /// [`Self::EXPECTED_WORST_CASE`].
    pub const MAX: Self = Self::const_new::<65_536>();
}

const _: () = assert!(
    EventCapacity::MAX.as_usize() == EventCapacity::EXPECTED_WORST_CASE.as_usize() * 2,
    "EventCapacity::MAX must equal 2x EventCapacity::EXPECTED_WORST_CASE"
);

/// Diagnostic-only wall-clock wrapper accepted on `Proposal` metadata.
///
/// Admission drops this value before minting an `Accepted` fact so wall-clock
/// time never enters semantic state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, verin::Value)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DiagnosticTimestamp(u64);

impl DiagnosticTimestamp {
    /// Wrap a raw diagnostic wall-clock reading in nanoseconds.
    #[inline]
    #[must_use]
    pub const fn new(epoch_nanos: u64) -> Self {
        Self(epoch_nanos)
    }

    /// Return the raw diagnostic wall-clock reading in nanoseconds.
    #[inline]
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

/// Payload contract that declares direct causal ancestors.
///
/// Every returned [`EventId`] must already exist in the `EventLog` before
/// admission succeeds.
///
/// ```
/// use symbiote_event_log::{CausalRecord, EventId};
///
/// struct Note {
///     causes: Vec<EventId>,
/// }
///
/// impl CausalRecord for Note {
///     fn causes(&self) -> &[EventId] {
///         &self.causes
///     }
/// }
///
/// let root = Note { causes: Vec::new() };
/// assert!(root.causes().is_empty());
/// ```
pub trait CausalRecord {
    /// Return the slice of direct causal ancestor identifiers.
    fn causes(&self) -> &[EventId];
}

/// Untrusted input claim submitted for admission with a fresh [`EventId`] and
/// optional diagnostic metadata.
///
/// Admission drops `diagnostic` before minting an `Accepted` fact.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct Proposal<E, Diag = ()> {
    /// Proposed unique event identifier.
    pub id: EventId,
    /// Untrusted event payload.
    pub payload: E,
    /// Optional non-semantic diagnostic metadata.
    pub diagnostic: Diag,
}

impl<E> Proposal<E, ()> {
    /// Create a proposal with unit diagnostic metadata.
    #[inline]
    #[must_use]
    pub const fn new(id: EventId, payload: E) -> Self {
        Self { id, payload, diagnostic: () }
    }
}

impl<E, Diag> Proposal<E, Diag> {
    /// Create a proposal carrying explicit diagnostic metadata.
    #[inline]
    #[must_use]
    pub const fn with_diagnostic(id: EventId, payload: E, diagnostic: Diag) -> Self {
        Self { id, payload, diagnostic }
    }

    /// Return the proposed [`EventId`].
    #[inline]
    #[must_use]
    pub const fn id(&self) -> EventId {
        self.id
    }

    /// Borrow the untrusted payload.
    #[inline]
    #[must_use]
    pub const fn payload(&self) -> &E {
        &self.payload
    }

    /// Borrow the non-semantic diagnostic metadata.
    #[inline]
    #[must_use]
    pub const fn diagnostic(&self) -> &Diag {
        &self.diagnostic
    }

    /// Split the proposal into its `(id, payload, diagnostic)` parts.
    #[inline]
    #[must_use]
    pub fn into_parts(self) -> (EventId, E, Diag) {
        (self.id, self.payload, self.diagnostic)
    }
}

/// Typed rejection returned when event admission fails.
///
/// Any failure after the fresh-identifier check permanently consumes the
/// proposed [`EventId`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub enum Refusal<D> {
    /// Proposed [`EventId`] already exists in the accepted history.
    RepeatedAcceptedId(EventId),
    /// Proposed [`EventId`] was permanently consumed by an earlier refusal.
    RepeatedRejectedId(EventId),
    /// Declared causal ancestor does not exist in the accepted history.
    MissingCause(EventId),
    /// Direct or transitive ancestor from the same producer has a sequence
    /// greater than or equal to the proposed [`EventId`].
    NonMonotonicProducerCause {
        /// Proposed event identifier that violated producer monotonicity.
        proposed: EventId,
        /// Existing ancestor identifier from the same producer.
        cause: EventId,
    },
    /// Domain check rejected the proposed payload.
    DomainRejected(D),
    /// Event log reached its event limit or maximum [`CausalDepth`].
    CapacityExceeded,
}

impl<D: fmt::Display> fmt::Display for Refusal<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RepeatedAcceptedId(id) => write!(f, "event id {id} is already accepted"),
            Self::RepeatedRejectedId(id) => write!(f, "event id {id} is permanently rejected"),
            Self::MissingCause(cause) => write!(f, "causal ancestor {cause} is missing"),
            Self::NonMonotonicProducerCause { proposed, cause } => {
                write!(
                    f,
                    "proposed event {proposed} does not strictly follow same-producer cause {cause}"
                )
            }
            Self::DomainRejected(err) => write!(f, "domain check rejected proposal: {err}"),
            Self::CapacityExceeded => write!(f, "event log capacity exceeded"),
        }
    }
}

impl<D: fmt::Debug + fmt::Display> core::error::Error for Refusal<D> {}

verin::verus! {
    impl ProducerId {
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

        /// Validate `raw` (`1..=65535`) and construct a [`ProducerId`].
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
    }

    impl LocalSeq {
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

        /// Validate `raw` (`1..=9223372036854775807`) and construct a [`LocalSeq`].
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

        /// Return the next sequence number, or `None` at `i64::MAX`.
        #[inline]
        #[must_use]
        pub fn next(self) -> (out: Option<Self>)
            ensures
                out matches Some(n) ==> (n@ == self@ + 1 && n@ <= 9_223_372_036_854_775_807),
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

    impl EventId {
        /// Return the producer as a [`ProducerId`].
        ///
        /// Verus proves that the conversion never uses its fallback.
        #[inline]
        #[must_use]
        pub fn producer_id(self) -> (out: ProducerId)
            ensures
                out@ == self.spec_producer(),
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            ProducerId::try_from_u16(*self.producer()).unwrap_or(ProducerId::const_new::<1>())
        }

        /// Return the sequence number as a [`LocalSeq`].
        ///
        /// Verus proves that the conversion never uses its fallback.
        #[inline]
        #[must_use]
        pub fn local_seq(self) -> (out: LocalSeq)
            ensures
                out@ == self.spec_seq(),
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            LocalSeq::try_from_u64(*self.seq()).unwrap_or(LocalSeq::const_new::<1>())
        }

        /// Return `true` when both identifiers belong to the same producer.
        #[inline]
        #[must_use]
        pub const fn same_producer(self, other: Self) -> (out: bool)
            ensures
                out <==> (self.spec_producer() == other.spec_producer()),
        {
            *self.producer() == *other.producer()
        }

        /// Return `true` when `self` precedes `other` on the same producer.
        #[inline]
        #[must_use]
        pub const fn precedes_same_producer(self, other: Self) -> (out: bool)
            ensures
                out <==> (
                    self.spec_producer() == other.spec_producer()
                    && self.spec_seq() < other.spec_seq()
                ),
        {
            *self.producer() == *other.producer() && *self.seq() < *other.seq()
        }
    }

    impl CausalDepth {
        /// Return the underlying raw `u16` value in `0..=65535`.
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
        {
            *self.as_inner()
        }

        /// Return the underlying value widened to `u32` (`0..=65535`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                out <= 65_535,
        {
            self.as_u16() as u32
        }

        /// Return `self + 1`, or `None` when already at `65535`.
        #[inline]
        #[must_use]
        pub fn increment(self) -> (out: Option<Self>)
            ensures
                out matches Some(next) ==> (next@ == self@ + 1 && next@ <= 65_535),
                out is None ==> self@ == 65_535,
        {
            let raw = self.as_u16();
            if raw < 65_535 {
                Self::try_new(raw + 1).ok()
            } else {
                None
            }
        }
    }

    impl EventCapacity {
        /// Return the underlying positive `u32` capacity in `1..=65_536`.
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= 65_536,
        {
            self.as_inner().get()
        }

        /// Return the underlying positive capacity widened to `usize` in `1..=65_536`.
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@ as usize,
                1 <= out && out <= 65_536,
        {
            self.as_u32() as usize
        }

        /// Validate `raw` (`1..=65_536`) and construct an [`EventCapacity`].
        #[inline]
        #[must_use]
        pub fn try_from_u32(raw: u32) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= 65_536) <==> out is Some,
                out matches Some(cap) ==> cap@ == raw,
        {
            let nz = NonZeroU32::new(raw)?;
            Self::try_new(nz).ok()
        }

        /// Validate `raw` (`1..=65_536`) and construct an [`EventCapacity`].
        #[inline]
        #[must_use]
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Verus proves raw <= 65_536 before narrowing to u32"
        )]
        pub fn try_from_usize(raw: usize) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= 65_536) <==> out is Some,
                out matches Some(cap) ==> cap@ == raw,
        {
            if raw > 65_536 {
                return None;
            }
            Self::try_from_u32(raw as u32)
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/lib.rs"]
mod tests;
