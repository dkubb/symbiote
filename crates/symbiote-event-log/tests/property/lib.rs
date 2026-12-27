use proptest::prelude::*;
use symbiote_event_log::{
    CausalDepth, DiagnosticTimestamp, EventCapacity, EventId, LocalSeq, ProducerId, Proposal,
};

#[cfg(feature = "serde")]
#[path = "../common/compact_serializer.rs"]
mod compact_serializer;

proptest! {
    #[test]
    fn producer_id_round_trips_nonzero_u16(raw in 0u16..=u16::MAX) {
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
            0u64..=1024,
            9_223_372_036_854_775_800u64..=9_223_372_036_854_775_815u64,
        ]
    ) {
        let expected = (1..=9_223_372_036_854_775_807u64).contains(&raw);
        let parsed = LocalSeq::try_from_u64(raw);
        prop_assert_eq!(parsed.is_some(), expected);
        if let Some(seq) = parsed {
            prop_assert_eq!(seq.as_u64(), raw);
            prop_assert_eq!(raw.to_string().parse::<LocalSeq>().ok(), Some(seq));
        } else {
            prop_assert!(raw.to_string().parse::<LocalSeq>().is_err());
        }
        let non_numeric = format!("s{raw}");
        prop_assert!(non_numeric.parse::<LocalSeq>().is_err());
    }

    #[test]
    fn causal_depth_and_event_capacity_enforce_bounds_and_from_str(
        depth_raw in 0u16..=u16::MAX,
        cap_raw in prop_oneof![0u32..=128, 65_530u32..=65_542u32],
    ) {
        let depth = CausalDepth::try_new(depth_raw);
        prop_assert!(depth.is_ok());
        if let Ok(d) = depth {
            prop_assert_eq!(depth_raw.to_string().parse::<CausalDepth>().ok(), Some(d));
        }
        let bad_depth = format!("d{depth_raw}");
        prop_assert!(bad_depth.parse::<CausalDepth>().is_err());

        let expected_cap = (1..=65_536u32).contains(&cap_raw);
        let cap = EventCapacity::try_from_u32(cap_raw);
        prop_assert_eq!(cap.is_some(), expected_cap);
        prop_assert_eq!(cap_raw.to_string().parse::<EventCapacity>().is_ok(), expected_cap);
        let bad_cap = format!("c{cap_raw}");
        prop_assert!(bad_cap.parse::<EventCapacity>().is_err());
    }

    #[test]
    fn event_id_diagnostic_timestamp_and_proposal_preserve_fields(
        producer in 1u16..=64,
        seq in 1u64..=1024,
        nanos in any::<u64>(),
        payload in any::<u32>(),
    ) {
        let built = EventId::try_new(producer, seq);
        prop_assert!(built.is_ok());
        if let Ok(id) = built {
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
