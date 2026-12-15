use super::{can_record_rejected, compute_next_depth};
use crate::CausalDepth;

#[test]
fn can_record_rejected_checks_strict_capacity_bound() {
    assert!(can_record_rejected(0, 1));
    assert!(!can_record_rejected(0, 0));
    assert!(!can_record_rejected(1, 1));
    assert!(!can_record_rejected(5, 4));
}

#[test]
fn compute_next_depth_handles_empty_ordered_and_max_slices() {
    const D0: CausalDepth = CausalDepth::ZERO;
    const D1: CausalDepth = CausalDepth::const_new::<1>();
    const D2: CausalDepth = CausalDepth::const_new::<2>();
    const D3: CausalDepth = CausalDepth::const_new::<3>();

    assert_eq!(compute_next_depth(&[]), Some(D0));
    assert_eq!(compute_next_depth(&[D0]), Some(D1));
    assert_eq!(compute_next_depth(&[D1, D2]), Some(D3));
    assert_eq!(compute_next_depth(&[D2, D1]), Some(D3));
    assert_eq!(compute_next_depth(&[D1, CausalDepth::MAX]), None);
}

#[test]
fn compute_next_depth_handles_wide_fan_in_without_stack_overflow() {
    let mut wide = vec![CausalDepth::const_new::<2>(); 62_000];
    wide[31_000] = CausalDepth::const_new::<42>();
    assert_eq!(compute_next_depth(&wide), Some(CausalDepth::const_new::<43>()));

    wide[61_999] = CausalDepth::MAX;
    assert_eq!(compute_next_depth(&wide), None);
}

#[cfg(feature = "serde")]
mod event_log_id_snapshot {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::super::{
                DEFAULT_MAX_EVENTS, DEFAULT_MAX_REJECTED, EventLogIdSnapshot,
            };
            use crate::EventId;

            fn json_array_of_ids(producer: u16, count: usize) -> String {
                let ids: Vec<EventId> = (1..=u64::try_from(count).unwrap_or(0))
                    .filter_map(|seq| EventId::try_new(producer, seq).ok())
                    .collect();
                assert_eq!(ids.len(), count);
                serde_json::to_string(&ids).unwrap_or_default()
            }

            #[test]
            fn deserialize_accepts_exact_caps_and_rejects_duplicates_overlap_or_bad_shape() {
                let valid_json = r#"{"accepted":[{"producer":1,"seq":1},{"producer":1,"seq":2}],"rejected":[{"producer":2,"seq":1}]}"#;
                let valid = serde_json::from_str::<EventLogIdSnapshot>(valid_json).ok();
                assert_eq!(valid.as_ref().map(|s| s.accepted().len()), Some(2));
                assert_eq!(valid.as_ref().map(|s| s.rejected().len()), Some(1));

                let exact_accepted = format!(
                    r#"{{"accepted":{},"rejected":[]}}"#,
                    json_array_of_ids(1, DEFAULT_MAX_EVENTS)
                );
                let snap_acc = serde_json::from_str::<EventLogIdSnapshot>(&exact_accepted).ok();
                assert_eq!(snap_acc.as_ref().map(|s| s.accepted().len()), Some(DEFAULT_MAX_EVENTS));

                let exact_rejected = format!(
                    r#"{{"accepted":[],"rejected":{}}}"#,
                    json_array_of_ids(2, DEFAULT_MAX_REJECTED)
                );
                let snap_rej = serde_json::from_str::<EventLogIdSnapshot>(&exact_rejected).ok();
                assert_eq!(
                    snap_rej.as_ref().map(|s| s.rejected().len()),
                    Some(DEFAULT_MAX_REJECTED)
                );

                let dup_acc =
                    r#"{"accepted":[{"producer":1,"seq":1},{"producer":1,"seq":1}],"rejected":[]}"#;
                assert!(
                    serde_json::from_str::<EventLogIdSnapshot>(dup_acc)
                        .err()
                        .is_some_and(|e| e.to_string().contains("duplicate accepted"))
                );

                let dup_rej =
                    r#"{"accepted":[],"rejected":[{"producer":2,"seq":1},{"producer":2,"seq":1}]}"#;
                assert!(
                    serde_json::from_str::<EventLogIdSnapshot>(dup_rej)
                        .err()
                        .is_some_and(|e| e.to_string().contains("duplicate rejected"))
                );

                let overlap =
                    r#"{"accepted":[{"producer":1,"seq":1}],"rejected":[{"producer":1,"seq":1}]}"#;
                assert!(
                    serde_json::from_str::<EventLogIdSnapshot>(overlap)
                        .err()
                        .is_some_and(|e| e.to_string().contains("both accepted and rejected"))
                );

                let non_seq = r#"{"accepted":"not-a-seq","rejected":[]}"#;
                assert!(
                    serde_json::from_str::<EventLogIdSnapshot>(non_seq)
                        .err()
                        .is_some_and(|e| e.to_string().contains("a sequence of at most"))
                );
            }

            #[test]
            fn deserialize_rejects_excess_element_before_parsing_incomplete_value_at_cap_plus_one()
            {
                let accepted_prefix = json_array_of_ids(1, DEFAULT_MAX_EVENTS);
                let accepted_prefix_inner =
                    accepted_prefix.strip_suffix(']').unwrap_or(&accepted_prefix);
                let accepted_truncated =
                    format!(r#"{{"accepted":{accepted_prefix_inner},[[[[[[[["#);
                let err = serde_json::from_str::<EventLogIdSnapshot>(&accepted_truncated).err();
                assert!(
                    err.as_ref().is_some_and(|e| e.to_string().contains("accepted event count")),
                    "expected immediate accepted capacity error before EOF, got {err:?}"
                );

                let rejected_prefix = json_array_of_ids(2, DEFAULT_MAX_REJECTED);
                let rejected_prefix_inner =
                    rejected_prefix.strip_suffix(']').unwrap_or(&rejected_prefix);
                let rejected_truncated =
                    format!(r#"{{"accepted":[],"rejected":{rejected_prefix_inner},[[[[[[[["#);
                let err = serde_json::from_str::<EventLogIdSnapshot>(&rejected_truncated).err();
                assert!(
                    err.as_ref().is_some_and(|e| e.to_string().contains("rejected event count")),
                    "expected immediate rejected capacity error before EOF, got {err:?}"
                );
            }
        }
    }
}
