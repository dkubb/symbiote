//! Integration tests for `EventId`.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use proptest::prelude::*;
use symbiote_event_log::{EventId, LocalSeq, ProducerId};

#[test]
fn event_id_pairs_producer_and_seq_without_cross_producer_order()
-> Result<(), Box<dyn std::error::Error>> {
    assert!(EventId::try_new(0, 1).is_err());
    assert!(EventId::try_new(1, 0).is_err());
    assert!(EventId::try_new(1, 9_223_372_036_854_775_808).is_err());
    assert!(EventId::try_new_all(0, 0).is_err());

    let e11 = EventId::try_new(1, 1)?;
    let e12 = EventId::try_new(1, 2)?;
    let e21 = EventId::try_new(2, 1)?;

    assert_eq!(*e11.producer(), 1);
    assert_eq!(*e11.seq(), 1);
    assert_eq!(e11.into_parts(), (1, 1));
    assert_eq!(e11.producer_id(), ProducerId::const_new::<1>());
    assert_eq!(
        EventId::try_new(u16::MAX, 1)?.producer_id(),
        ProducerId::const_new::<{ u16::MAX }>()
    );
    assert_eq!(e11.local_seq(), LocalSeq::const_new::<1>());
    assert_eq!(
        EventId::try_new(1, 9_223_372_036_854_775_807)?.local_seq(),
        LocalSeq::const_new::<9_223_372_036_854_775_807>()
    );
    assert_eq!(format!("{e11}"), "1:1");
    assert_ne!(format!("{e11:?}"), "");
    assert!(e11.same_producer(e12));
    assert!(!e11.same_producer(e21));
    assert!(e11.precedes_same_producer(e12));
    assert!(!e12.precedes_same_producer(e11));
    assert!(!e11.precedes_same_producer(e11));
    assert!(!e11.precedes_same_producer(e21));
    assert!(e11 < e12);
    assert!(e12 < e21);
    assert_eq!(e11.cmp(&e12), std::cmp::Ordering::Less);
    assert_eq!(EventId::try_new_all(1, 1), Ok(e11));

    let mut hasher_a = DefaultHasher::new();
    e11.hash(&mut hasher_a);
    let mut hasher_b = DefaultHasher::new();
    EventId::try_new(1, 1)?.hash(&mut hasher_b);
    assert_eq!(hasher_a.finish(), hasher_b.finish());
    Ok(())
}

#[cfg(feature = "serde")]
#[test]
fn event_id_serde_round_trips_and_rejects_invalid_fields() -> Result<(), Box<dyn std::error::Error>>
{
    let id = EventId::try_new(7, 11)?;
    let json = serde_json::to_string(&id)?;
    let decoded: EventId = serde_json::from_str(&json)?;
    assert_eq!(decoded, id);
    assert!(serde_json::from_str::<EventId>(r#"{"producer":0,"seq":1}"#).is_err());
    assert!(serde_json::from_str::<EventId>(r#"{"producer":1,"seq":0}"#).is_err());
    assert!(serde_json::from_str::<EventId>(r#"{"producer":1,"seq":1,"extra":true}"#).is_err());
    Ok(())
}

mod proptests {
    use super::*;

    proptest! {
        #[test]
        fn event_id_round_trips_parts(
            p in 1u16..=u16::MAX,
            s in 1u64..=9_223_372_036_854_775_807u64,
        ) {
            prop_assert_eq!(EventId::try_new(p, s).map(EventId::into_parts), Ok((p, s)));
            prop_assert_eq!(EventId::try_new(p, s).map(|id| id.producer_id().as_u16()), Ok(p));
            prop_assert_eq!(EventId::try_new(p, s).map(|id| id.local_seq().as_u64()), Ok(s));
        }
    }

    #[cfg(feature = "proptest")]
    proptest! {
        #[test]
        fn event_id_arbitrary_produces_valid_parts(id in proptest::arbitrary::any::<EventId>()) {
            prop_assert!(*id.producer() >= 1);
            prop_assert!(*id.seq() >= 1);
        }
    }
}
