//! Timestamp-free causal `EventLog` foundation.
//!
//! This crate defines bounded causal identifiers and append-only admission
//! rules with zero semantic wall clock.

#![forbid(unsafe_code)]

mod log;
#[cfg(verus_keep_ghost)]
mod proofs;

use core::fmt;

#[cfg(verus_keep_ghost)]
use vstd::prelude::View;

pub use crate::log::{
    Accepted, DEFAULT_MAX_EVENTS, DEFAULT_MAX_REJECTED, EventLog, EventLogIdSnapshot,
};

/// Unique identifier for one event producer in `1..=65535`.
///
/// Zero is invalid. Two distinct producers do not share a causal order.
#[verin::domain(1..=65535)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProducerId(u16);

/// Per-producer sequence number in `1..=9223372036854775807` (`1..=i64::MAX`).
///
/// Zero is invalid. Values above `i64::MAX` are invalid.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalSeq(u64);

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
pub struct CausalDepth(u32);

impl CausalDepth {
    /// Depth of a root event with zero causes.
    pub const ZERO: Self = Self::const_new::<0>();

    /// Maximum permitted causal depth (`65535`).
    pub const MAX: Self = Self::const_new::<65_535>();
}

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
            *self.as_inner()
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
            *self.as_inner()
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
                Self::try_new(raw + 1).ok()
            } else {
                None
            }
        }
    }

    impl EventId {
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
        /// Return the underlying raw `u32` value in `0..=65535`.
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                out <= 65_535,
        {
            *self.as_inner()
        }

        /// Return `self + 1`, or `None` when already at `65535`.
        #[inline]
        #[must_use]
        pub fn increment(self) -> (out: Option<Self>)
            ensures
                out matches Some(next) ==> (next@ == self@ + 1 && next@ <= 65_535),
                out is None ==> self@ == 65_535,
        {
            let raw = self.as_u32();
            if raw < 65_535 {
                Self::try_new(raw + 1).ok()
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/lib.rs"]
mod tests;
