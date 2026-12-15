mod event_log_id_snapshot {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use std::collections::BTreeSet;

            use proptest::prelude::*;

            use super::super::super::super::{
                DEFAULT_MAX_EVENTS, DEFAULT_MAX_REJECTED, EventLogIdSnapshot,
            };
            use crate::EventId;

            proptest! {
                #[test]
                fn round_trips_valid_disjoint_snapshots_and_rejects_duplicates_or_overlap(
                    acc_seqs in prop::collection::btree_set(1u64..=100, 0..=16),
                    rej_seqs in prop::collection::btree_set(101u64..=200, 0..=16),
                ) {
                    let accepted: Vec<EventId> = acc_seqs
                        .iter()
                        .filter_map(|&s| EventId::try_new(1, s).ok())
                        .collect();
                    let rejected: Vec<EventId> = rej_seqs
                        .iter()
                        .filter_map(|&s| EventId::try_new(1, s).ok())
                        .collect();
                    let json = serde_json::json!({
                        "accepted": accepted,
                        "rejected": rejected,
                    })
                    .to_string();
                    let parsed = serde_json::from_str::<EventLogIdSnapshot>(&json);
                    prop_assert!(parsed.is_ok());
                    if let Ok(snap) = parsed {
                        prop_assert_eq!(snap.accepted(), accepted.as_slice());
                        let expected_rej: BTreeSet<EventId> =
                            rejected.iter().copied().collect();
                        prop_assert_eq!(snap.rejected(), &expected_rej);
                        let reencoded = serde_json::to_string(&snap);
                        prop_assert!(reencoded.is_ok());
                        if let Ok(re_json) = reencoded {
                            prop_assert_eq!(
                                serde_json::from_str::<EventLogIdSnapshot>(&re_json).ok(),
                                Some(snap)
                            );
                        }
                    }

                    if let Some(&first_acc) = accepted.first() {
                        let dup_acc_json = serde_json::json!({
                            "accepted": [first_acc, first_acc],
                            "rejected": [],
                        })
                        .to_string();
                        prop_assert!(
                            serde_json::from_str::<EventLogIdSnapshot>(&dup_acc_json).is_err()
                        );

                        let overlap_json = serde_json::json!({
                            "accepted": [first_acc],
                            "rejected": [first_acc],
                        })
                        .to_string();
                        prop_assert!(
                            serde_json::from_str::<EventLogIdSnapshot>(&overlap_json).is_err()
                        );
                    }
                    if let Some(&first_rej) = rejected.first() {
                        let dup_rej_json = serde_json::json!({
                            "accepted": [],
                            "rejected": [first_rej, first_rej],
                        })
                        .to_string();
                        prop_assert!(
                            serde_json::from_str::<EventLogIdSnapshot>(&dup_rej_json).is_err()
                        );
                    }
                }
            }

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn rejects_cap_plus_one_malformed_token_before_eof(
                    is_rejected in any::<bool>(),
                    tail in prop_oneof![
                        Just("[[[["),
                        Just("{\"broken\":"),
                        Just("\"unterminated"),
                        Just("null"),
                    ],
                ) {
                    let (max, label) = if is_rejected {
                        (DEFAULT_MAX_REJECTED, "rejected event count")
                    } else {
                        (DEFAULT_MAX_EVENTS, "accepted event count")
                    };
                    let ids: Vec<EventId> = (1..=u64::try_from(max).unwrap_or(0))
                        .filter_map(|seq| EventId::try_new(1, seq).ok())
                        .collect();
                    let arr = serde_json::to_string(&ids).unwrap_or_default();
                    let exact_raw = if is_rejected {
                        format!(r#"{{"accepted":[],"rejected":{arr}}}"#)
                    } else {
                        format!(r#"{{"accepted":{arr},"rejected":[]}}"#)
                    };
                    let exact_parsed = serde_json::from_str::<EventLogIdSnapshot>(&exact_raw);
                    prop_assert!(exact_parsed.is_ok());

                    let bad_type_raw = if is_rejected {
                        r#"{"accepted":[],"rejected":"bad"}"#
                    } else {
                        r#"{"accepted":"bad","rejected":[]}"#
                    };
                    prop_assert!(
                        serde_json::from_str::<EventLogIdSnapshot>(bad_type_raw)
                            .err()
                            .is_some_and(|e| e.to_string().contains("a sequence of at most"))
                    );

                    let prefix = arr.strip_suffix(']').unwrap_or(&arr);
                    let raw = if is_rejected {
                        format!(r#"{{"accepted":[],"rejected":{prefix},{tail}"#)
                    } else {
                        format!(r#"{{"accepted":{prefix},{tail}"#)
                    };
                    let err = serde_json::from_str::<EventLogIdSnapshot>(&raw).err();
                    prop_assert!(
                        err.as_ref().is_some_and(|e| e.to_string().contains(label)),
                        "expected {label} error, got {err:?}"
                    );
                }
            }
        }
    }
}
