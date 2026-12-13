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
mod tests {
    use std::collections::BTreeSet;
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    use proptest::prelude::*;

    use super::{LocalSeq, ProducerId};

    #[test]
    fn producer_id_accepts_bounds_and_rejects_zero() {
        const MIN_ID: ProducerId = ProducerId::const_new::<1>();
        const MAX_ID: ProducerId = ProducerId::const_new::<65_535>();

        assert!(ProducerId::try_new(0).is_err());
        assert_eq!(ProducerId::try_new(1), Ok(MIN_ID));
        assert_eq!(MIN_ID.as_u16(), 1);
        assert_eq!(ProducerId::try_new(u16::MAX), Ok(MAX_ID));
        assert_eq!(MAX_ID.as_u16(), u16::MAX);
        assert!(MIN_ID < MAX_ID);
        assert_eq!(MIN_ID.cmp(&MAX_ID), std::cmp::Ordering::Less);
        assert_ne!(format!("{MIN_ID:?}"), "");

        let mut set = BTreeSet::new();
        assert!(set.insert(MIN_ID));
        assert!(set.insert(MAX_ID));

        let mut hasher_a = DefaultHasher::new();
        MIN_ID.hash(&mut hasher_a);
        let mut hasher_b = DefaultHasher::new();
        ProducerId::const_new::<1>().hash(&mut hasher_b);
        assert_eq!(hasher_a.finish(), hasher_b.finish());
    }

    #[test]
    fn producer_id_parses_decimal_strings() {
        const FIRST: ProducerId = ProducerId::const_new::<1>();
        assert_eq!("1".parse::<ProducerId>(), Ok(FIRST));
        assert!("0".parse::<ProducerId>().is_err());
        assert!("bad".parse::<ProducerId>().is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn producer_id_serde_round_trips_and_rejects_zero() -> Result<(), Box<dyn std::error::Error>> {
        let id = ProducerId::try_new(42)?;
        let json = serde_json::to_string(&id)?;
        let decoded: ProducerId = serde_json::from_str(&json)?;
        assert_eq!(decoded, id);
        assert!(serde_json::from_str::<ProducerId>("0").is_err());
        Ok(())
    }

    proptest! {
        #[test]
        fn producer_id_round_trips_nonzero_u16(raw in 1u16..=u16::MAX) {
            prop_assert_eq!(ProducerId::try_new(raw).map(ProducerId::as_u16), Ok(raw));
        }

        #[test]
        fn local_seq_round_trips_positive_i64_range(raw in 1u64..=9_223_372_036_854_775_807u64) {
            prop_assert_eq!(LocalSeq::try_new(raw).map(LocalSeq::as_u64), Ok(raw));
        }
    }

    #[test]
    fn local_seq_enforces_bounds_and_increments() {
        const FIRST: LocalSeq = LocalSeq::const_new::<1>();
        const SECOND: LocalSeq = LocalSeq::const_new::<2>();
        const MAX_SEQ: LocalSeq = LocalSeq::const_new::<9_223_372_036_854_775_807>();

        assert!(LocalSeq::try_new(0).is_err());
        assert!(LocalSeq::try_new(9_223_372_036_854_775_808).is_err());
        assert_eq!(LocalSeq::try_new(1), Ok(FIRST));
        assert_eq!(FIRST.as_u64(), 1);
        assert_eq!(FIRST.next(), Some(SECOND));
        assert_eq!(MAX_SEQ.next(), None);
        assert_eq!(FIRST.cmp(&MAX_SEQ), std::cmp::Ordering::Less);
        assert_ne!(format!("{FIRST:?}"), "");
        assert_eq!("1".parse::<LocalSeq>(), Ok(FIRST));
        assert!("0".parse::<LocalSeq>().is_err());
        assert!("bad".parse::<LocalSeq>().is_err());

        let mut hasher_a = DefaultHasher::new();
        FIRST.hash(&mut hasher_a);
        let mut hasher_b = DefaultHasher::new();
        LocalSeq::const_new::<1>().hash(&mut hasher_b);
        assert_eq!(hasher_a.finish(), hasher_b.finish());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn local_seq_serde_round_trips_and_rejects_out_of_bounds()
    -> Result<(), Box<dyn std::error::Error>> {
        let seq = LocalSeq::try_new(99)?;
        let json = serde_json::to_string(&seq)?;
        let decoded: LocalSeq = serde_json::from_str(&json)?;
        assert_eq!(decoded, seq);
        assert!(serde_json::from_str::<LocalSeq>("0").is_err());
        assert!(serde_json::from_str::<LocalSeq>("9223372036854775808").is_err());
        Ok(())
    }

    #[cfg(feature = "serde")]
    #[test]
    fn event_log_wire_types_deny_unknown_fields() {
        assert!(
            serde_json::from_str::<crate::EventLogIdSnapshot>(
                r#"{"accepted":[],"rejected":[],"extra":true}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<crate::Proposal<u8>>(
                r#"{"id":{"producer":1,"seq":1},"payload":1,"diagnostic":null,"extra":1}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<crate::Refusal<u8>>(
                r#"{"NonMonotonicProducerCause":{"proposed":{"producer":1,"seq":1},"cause":{"producer":1,"seq":2},"extra":1}}"#
            )
            .is_err()
        );
    }
}
