use super::{
    RejectedIdSet, RejectedIdSetFull, can_record_rejected, compute_next_depth,
    compute_next_depth_bounded,
};
use crate::{CausalDepth, EventCapacity, EventId};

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

    assert_eq!(compute_next_depth_bounded(&[]), D0);
    assert_eq!(compute_next_depth_bounded(&[D1, D2]), D3);
    assert_eq!(compute_next_depth_bounded(&[D1, CausalDepth::MAX]), CausalDepth::MAX);
}

#[test]
fn rejected_id_set_enforces_capacity_and_idempotency() -> Result<(), Box<dyn std::error::Error>> {
    let cap = EventCapacity::const_new::<2>();
    let mut set = RejectedIdSet::new(cap);
    let id1 = EventId::try_new(1, 1)?;
    let id2 = EventId::try_new(1, 2)?;
    let id3 = EventId::try_new(1, 3)?;

    assert!(set.is_empty());
    assert_eq!(set.len(), 0);
    assert_eq!(set.capacity(), cap);
    assert!(!set.contains(id1));

    assert_eq!(set.try_insert(id1), Ok(true));
    assert_eq!(set.try_insert(id1), Ok(false));
    assert!(!set.is_empty());
    assert_eq!(set.len(), 1);
    assert!(set.contains(id1));

    // Reserve and drop without committing leaves the set unchanged.
    {
        let _uncommitted = set.try_reserve_fresh(id2)?;
    }
    assert!(!set.contains(id2));
    assert_eq!(set.len(), 1);

    // Reserve and commit inserts id2.
    let slot = set.try_reserve_fresh(id2)?;
    slot.commit();
    assert_eq!(set.len(), 2);
    assert!(set.contains(id2));
    assert_eq!(set.as_btree_set().len(), 2);

    // Existing id remains idempotent even at capacity; fresh id returns typed full error.
    assert_eq!(set.try_insert(id1), Ok(false));
    let full = set.try_insert(id3);
    assert!(matches!(full, Err(err) if err.capacity() == cap));
    if let Err(err) = full {
        let _: RejectedIdSetFull = err;
        assert!(err.to_string().contains("reached capacity 2"));
    }
    assert!(set.try_reserve_fresh(id3).is_err());
    Ok(())
}

#[test]
fn compute_next_depth_handles_wide_fan_in_without_stack_overflow() {
    let mut wide = vec![CausalDepth::const_new::<2>(); 62_000];
    wide[31_000] = CausalDepth::const_new::<42>();
    assert_eq!(compute_next_depth(&wide), Some(CausalDepth::const_new::<43>()));

    wide[61_999] = CausalDepth::MAX;
    assert_eq!(compute_next_depth(&wide), None);
}

mod event_log {
    mod admit_with_persist {
        use super::super::super::{Accepted, EventLog};
        use crate::{CausalRecord, EventId, Proposal, Refusal};

        #[derive(Debug, Clone, PartialEq, Eq)]
        struct SimpleRecord {
            causes: Vec<EventId>,
        }

        impl CausalRecord for SimpleRecord {
            fn causes(&self) -> &[EventId] {
                &self.causes
            }
        }

        fn run_once(
            log: &mut EventLog<SimpleRecord>,
            id: EventId,
            causes: Vec<EventId>,
            fail_domain: bool,
            fail_persist: bool,
        ) -> Result<Result<Accepted<SimpleRecord>, Refusal<&'static str>>, &'static str> {
            log.admit_with_persist(
                Proposal::new(id, SimpleRecord { causes }),
                |_, _| if fail_domain { Err("domain_err") } else { Ok(()) },
                |_| if fail_persist { Err("persist_err") } else { Ok(()) },
            )
        }

        #[test]
        fn exercises_all_accept_refusal_capacity_and_persist_error_paths()
        -> Result<(), Box<dyn std::error::Error>> {
            let id1 = EventId::try_new(1, 1)?;
            let id2 = EventId::try_new(1, 2)?;
            let id3 = EventId::try_new(1, 3)?;
            let id4 = EventId::try_new(1, 4)?;
            let id5 = EventId::try_new(1, 5)?;
            let missing = EventId::try_new(9, 9)?;

            let mut log = EventLog::with_limits(
                crate::EventCapacity::const_new::<4>(),
                crate::EventCapacity::const_new::<2>(),
            );
            assert_eq!(log.rejected_set().capacity(), crate::EventCapacity::const_new::<2>());

            assert_eq!(run_once(&mut log, id1, Vec::new(), false, true), Err("persist_err"));
            assert!(!log.contains_accepted(id1));

            assert!(matches!(run_once(&mut log, id1, Vec::new(), false, false), Ok(Ok(_))));
            assert!(log.contains_accepted(id1));

            assert_eq!(
                run_once(&mut log, id1, Vec::new(), false, true),
                Ok(Err(Refusal::RepeatedAcceptedId(id1)))
            );

            assert_eq!(run_once(&mut log, id2, Vec::new(), true, true), Err("persist_err"));
            assert!(!log.contains_rejected(id2));

            assert_eq!(
                run_once(&mut log, id2, Vec::new(), true, false),
                Ok(Err(Refusal::DomainRejected("domain_err")))
            );
            assert!(log.contains_rejected(id2));

            assert_eq!(run_once(&mut log, id3, vec![missing], false, true), Err("persist_err"));
            assert!(!log.contains_rejected(id3));

            assert_eq!(
                run_once(&mut log, id3, vec![missing], false, false),
                Ok(Err(Refusal::MissingCause(missing)))
            );
            assert!(log.contains_rejected(id3));

            assert_eq!(
                run_once(&mut log, id4, Vec::new(), true, false),
                Ok(Err(Refusal::CapacityExceeded))
            );

            assert_eq!(
                run_once(&mut log, id5, vec![missing], false, false),
                Ok(Err(Refusal::CapacityExceeded))
            );

            assert_eq!(log.try_reserve_rejected(id1).err(), Some(Refusal::RepeatedAcceptedId(id1)));
            assert_eq!(log.try_reserve_rejected(id2).err(), Some(Refusal::RepeatedRejectedId(id2)));
            assert_eq!(log.try_reserve_rejected(id4).err(), Some(Refusal::CapacityExceeded));

            let mut reserve_log = EventLog::<SimpleRecord>::with_limits(
                crate::EventCapacity::const_new::<2>(),
                crate::EventCapacity::const_new::<1>(),
            );
            let slot = reserve_log.try_reserve_rejected(id1)?;
            slot.commit();
            assert!(reserve_log.contains_rejected(id1));

            Ok(())
        }
    }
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

                let bad_elem = r#"{"accepted":["not-an-event-id"],"rejected":[]}"#;
                assert!(serde_json::from_str::<EventLogIdSnapshot>(bad_elem).is_err());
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

mod causal_clock {
    use super::super::{
        CausalClock, check_causal_clock_monotonic, insert_clock_entry, merge_causal_clock,
        merge_two_clocks,
    };
    use crate::EventId;

    #[test]
    fn binary_search_merge_insert_and_monotonic_check_cover_all_ordering_branches()
    -> Result<(), Box<dyn std::error::Error>> {
        let p1_s1 = EventId::try_new(1, 1)?;
        let p1_s3 = EventId::try_new(1, 3)?;
        let p2_s2 = EventId::try_new(2, 2)?;
        let p2_s5 = EventId::try_new(2, 5)?;
        let p3_s4 = EventId::try_new(3, 4)?;
        let p4_s1 = EventId::try_new(4, 1)?;

        let empty = CausalClock::empty();
        assert_eq!(empty.get(1), None);
        assert_eq!(check_causal_clock_monotonic(&empty, p1_s1), Ok(()));

        // Insert out-of-order producers: trailing append, middle insert, leading insert, replace.
        let c1 = insert_clock_entry(&empty, p2_s2);
        let c2 = insert_clock_entry(&c1, p4_s1);
        let c3 = insert_clock_entry(&c2, p1_s1);
        let c4 = insert_clock_entry(&c3, p3_s4);
        let c5 = insert_clock_entry(&c4, p2_s5);

        assert_eq!(c5.get(1), Some(p1_s1));
        assert_eq!(c5.get(2), Some(p2_s5));
        assert_eq!(c5.get(3), Some(p3_s4));
        assert_eq!(c5.get(4), Some(p4_s1));
        assert_eq!(c5.get(5), None);
        assert_eq!(c5.clone(), c5);

        // Monotonicity check: strictly greater succeeds, equal or lower fails with exact ancestor.
        assert_eq!(check_causal_clock_monotonic(&c5, p1_s3), Ok(()));
        assert_eq!(check_causal_clock_monotonic(&c5, p2_s5), Err(p2_s5));
        assert_eq!(check_causal_clock_monotonic(&c5, p2_s2), Err(p2_s5));
        assert_eq!(check_causal_clock_monotonic(&c5, EventId::try_new(9, 1)?), Ok(()));

        // Merge two clocks exercising lhs < rhs, rhs < lhs, lhs == rhs (both seq branches), and tails.
        let lhs = insert_clock_entry(&insert_clock_entry(&empty, p1_s3), p2_s2);
        let rhs = insert_clock_entry(
            &insert_clock_entry(&insert_clock_entry(&empty, p1_s1), p2_s5),
            p3_s4,
        );
        let merged = merge_two_clocks(&lhs, &rhs);
        assert_eq!(merged.get(1), Some(p1_s3));
        assert_eq!(merged.get(2), Some(p2_s5));
        assert_eq!(merged.get(3), Some(p3_s4));

        let merged_rev = merge_two_clocks(&rhs, &lhs);
        assert_eq!(merged_rev, merged);

        // Full merge_causal_clock over multiple direct causes plus self entry.
        let clocks = vec![lhs, rhs];
        let p4_s2 = EventId::try_new(4, 2)?;
        let full = merge_causal_clock(&clocks, &[0, 1], p4_s2);
        assert_eq!(full.get(1), Some(p1_s3));
        assert_eq!(full.get(2), Some(p2_s5));
        assert_eq!(full.get(3), Some(p3_s4));
        assert_eq!(full.get(4), Some(p4_s2));
        Ok(())
    }
}
