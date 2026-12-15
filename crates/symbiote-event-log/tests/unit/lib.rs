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
fn local_seq_serde_round_trips_and_rejects_out_of_bounds() -> Result<(), Box<dyn std::error::Error>>
{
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
