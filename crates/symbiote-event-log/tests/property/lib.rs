use proptest::prelude::*;
use symbiote_event_log::{
    CausalDepth, DiagnosticTimestamp, EventCapacity, EventId, LocalSeq, ProducerId, Proposal,
};

#[cfg(feature = "serde")]
#[path = "../common/compact_serializer.rs"]
mod compact_serializer;

proptest! {
    #[test]
    fn producer_id_round_trips_nonzero_u16(raw in prop_oneof![Just(0u16), 1u16..=u16::MAX]) {
        let expected = raw >= 1;
        let parsed = ProducerId::try_from_u16(raw);
        prop_assert_eq!(parsed.is_some(), expected);
        if let Some(id) = parsed {
            prop_assert_eq!(id.as_u16(), raw);
            prop_assert_eq!(raw.to_string().parse::<ProducerId>().ok(), Some(id));
        } else {
            prop_assert!(raw.to_string().parse::<ProducerId>().is_err());
        }
        let non_numeric = format!("p{raw}");
        prop_assert!(non_numeric.parse::<ProducerId>().is_err());
    }

    #[test]
    fn local_seq_round_trips_positive_i64_range(
        raw in prop_oneof![
            Just(0u64),
            1u64..=1024,
            9_223_372_036_854_775_800u64..=9_223_372_036_854_775_815u64,
        ]
    ) {
        let expected = (1..=9_223_372_036_854_775_807u64).contains(&raw);
        let parsed = LocalSeq::try_from_u64(raw);
        prop_assert_eq!(parsed.is_some(), expected);
        if let Some(seq) = parsed {
            prop_assert_eq!(seq.as_u64(), raw);
            prop_assert_eq!(raw.to_string().parse::<LocalSeq>().ok(), Some(seq));
            if raw < 9_223_372_036_854_775_807 {
                prop_assert_eq!(seq.next().map(LocalSeq::as_u64), Some(raw + 1));
            } else {
                prop_assert_eq!(seq.next(), None);
            }
        } else {
            prop_assert!(raw.to_string().parse::<LocalSeq>().is_err());
        }
        let non_numeric = format!("s{raw}");
        prop_assert!(non_numeric.parse::<LocalSeq>().is_err());
    }

    #[test]
    fn causal_depth_and_event_capacity_enforce_bounds_and_from_str(
        depth_raw in prop_oneof![Just(0u16), Just(65_535u16), 1u16..=65_534u16],
        cap_raw in prop_oneof![Just(0u32), 1u32..=128, 65_530u32..=65_542u32],
    ) {
        let depth = CausalDepth::try_new(depth_raw);
        prop_assert!(depth.is_ok());
        if let Ok(d) = depth {
            prop_assert_eq!(depth_raw.to_string().parse::<CausalDepth>().ok(), Some(d));
            if depth_raw < 65_535 {
                prop_assert_eq!(d.increment().map(CausalDepth::as_u16), Some(depth_raw + 1));
            } else {
                prop_assert_eq!(d.increment(), None);
            }
        }
        let bad_depth = format!("d{depth_raw}");
        prop_assert!(bad_depth.parse::<CausalDepth>().is_err());

        let expected_cap = (1..=65_536u32).contains(&cap_raw);
        let cap = EventCapacity::try_from_u32(cap_raw);
        prop_assert_eq!(cap.is_some(), expected_cap);
        prop_assert_eq!(EventCapacity::try_from_usize(cap_raw as usize), cap);
        prop_assert_eq!(cap_raw.to_string().parse::<EventCapacity>().is_ok(), expected_cap);
        let bad_cap = format!("c{cap_raw}");
        prop_assert!(bad_cap.parse::<EventCapacity>().is_err());
    }

    #[test]
    fn event_id_diagnostic_timestamp_and_proposal_preserve_fields(
        producer in 1u16..=64,
        other_producer in 1u16..=64,
        seq in 1u64..=1024,
        other_seq in 1u64..=1024,
        nanos in any::<u64>(),
        payload in any::<u32>(),
    ) {
        let built = EventId::try_new(producer, seq);
        let other = EventId::try_new(other_producer, other_seq);
        prop_assert!(built.is_ok() && other.is_ok());
        if let (Ok(id), Ok(other_id)) = (built, other) {
            prop_assert_eq!(id.producer_id().as_u16(), producer);
            prop_assert_eq!(id.local_seq().as_u64(), seq);
            prop_assert_eq!(id.same_producer(other_id), producer == other_producer);
            prop_assert_eq!(
                id.precedes_same_producer(other_id),
                producer == other_producer && seq < other_seq
            );
            if let Ok(same_next) = EventId::try_new(producer, seq + 1) {
                prop_assert!(id.same_producer(same_next));
                prop_assert!(id.precedes_same_producer(same_next));
                prop_assert!(!same_next.precedes_same_producer(id));
            }
            let diff_producer = if producer == 1 { 2 } else { 1 };
            if let Ok(diff_id) = EventId::try_new(diff_producer, seq + 1) {
                prop_assert!(!id.same_producer(diff_id));
                prop_assert!(!id.precedes_same_producer(diff_id));
            }
            let formatted = id.to_string();
            prop_assert_eq!(formatted, format!("{producer}:{seq}"));
            let ts = DiagnosticTimestamp::new(nanos);
            prop_assert_eq!(ts.as_u64(), nanos);
            let prop_val = Proposal::with_diagnostic(id, payload, ts);
            prop_assert_eq!(prop_val.id(), id);
            prop_assert_eq!(*prop_val.payload(), payload);
            prop_assert_eq!(*prop_val.diagnostic(), ts);
            prop_assert_eq!(prop_val.into_parts(), (id, payload, ts));
            #[cfg(feature = "serde")]
            {
                if let Ok(encoded) = serde_json::to_string(&id) {
                    prop_assert_eq!(serde_json::from_str::<EventId>(&encoded).ok(), Some(id));
                }
                let bad_json = format!(r#"{{"producer":0,"seq":{seq}}}"#);
                prop_assert!(serde_json::from_str::<EventId>(&bad_json).is_err());
                let compact_ok = serde::Serialize::serialize(
                    &id,
                    compact_serializer::CompactSerializer { fail_at: None },
                );
                prop_assert!(compact_ok.is_ok());
                for fail in [0, 1, usize::MAX] {
                    let compact_err = serde::Serialize::serialize(
                        &id,
                        compact_serializer::CompactSerializer { fail_at: Some(fail) },
                    );
                    prop_assert!(compact_err.is_err());
                }
            }
        }
    }
}
