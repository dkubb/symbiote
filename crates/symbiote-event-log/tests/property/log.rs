#[cfg(feature = "serde")]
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
                    for invalid_json in [
                        r#"{"accepted":[{"producer":0,"seq":1}],"rejected":[]}"#,
                        r#"{"accepted":[],"rejected":[],"extra":1}"#,
                        r#"{"accepted":[],"accepted":[],"rejected":[]}"#,
                        r#"{"accepted":[],"rejected":[],"rejected":[]}"#,
                        r#"{"rejected":[]}"#,
                        r#"{"accepted":[]}"#,
                        "[]",
                        "[[]]",
                        "[[],[]]",
                    ] {
                        let res = serde_json::from_str::<EventLogIdSnapshot>(invalid_json);
                        prop_assert_eq!(res.is_ok(), invalid_json == "[[],[]]");
                    }
                }
            }

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn rejects_cap_plus_one_malformed_token_before_eof(
                    tail in prop_oneof![
                        Just("[[[["),
                        Just("{\"broken\":"),
                        Just("\"unterminated"),
                        Just("null"),
                    ],
                ) {
                    for (is_rejected, max, label) in [
                        (false, DEFAULT_MAX_EVENTS, "accepted event count"),
                        (true, DEFAULT_MAX_REJECTED, "rejected event count"),
                    ] {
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
}

mod causal_clock {
    use std::collections::BTreeMap;

    use proptest::prelude::*;

    use super::super::{
        CausalClock, check_causal_clock_monotonic, insert_clock_entry, merge_causal_clock,
    };
    use crate::EventId;

    proptest! {
        #[test]
        fn merge_causal_clock_matches_btreemap_pointwise_max_and_enforces_monotonicity(
            cause_entries in prop::collection::vec(
                prop::collection::vec((1u16..=8, 1u64..=64), 0..=8),
                0..=4,
            ),
            self_prod in 1u16..=8,
            self_seq in 1u64..=80,
        ) {
            let mut clocks = Vec::with_capacity(cause_entries.len());
            let mut ref_clocks = Vec::with_capacity(cause_entries.len());
            for entries in cause_entries {
                let mut clock = CausalClock::empty();
                let mut ref_map: BTreeMap<u16, EventId> = BTreeMap::new();
                for (p, s) in entries {
                    if let Ok(id) = EventId::try_new(p, s) {
                        clock = insert_clock_entry(&clock, id);
                        let _ = ref_map.insert(p, id);
                    }
                }
                clocks.push(clock);
                ref_clocks.push(ref_map);
            }

            if let Ok(self_id) = EventId::try_new(self_prod, self_seq) {
                let cause_clocks: Vec<&CausalClock> = clocks.iter().collect();
                let merged = merge_causal_clock(&cause_clocks, self_id);

                let mut expected: BTreeMap<u16, EventId> = BTreeMap::new();
                for ref_clock in &ref_clocks {
                    for (&p, &anc) in ref_clock {
                        expected
                            .entry(p)
                            .and_modify(|cur| {
                                if *anc.seq() > *cur.seq() {
                                    *cur = anc;
                                }
                            })
                            .or_insert(anc);
                    }
                }
                let _ = expected.insert(self_prod, self_id);

                for p in 1u16..=9 {
                    prop_assert_eq!(merged.get(p), expected.get(&p).copied());
                }
                for (clock, ref_clock) in clocks.iter().zip(ref_clocks.iter()) {
                    let expected_check = match ref_clock.get(&self_prod).copied() {
                        Some(anc) if *anc.seq() >= self_seq => Err(anc),
                        _ => Ok(()),
                    };
                    prop_assert_eq!(check_causal_clock_monotonic(clock, self_id), expected_check);
                }
            }
        }
    }
}

mod rejected_id_set {
    use std::collections::BTreeSet;

    use proptest::prelude::*;

    use super::super::{RejectedIdSet, RejectedIdSetFull};
    use crate::{EventCapacity, EventId};

    proptest! {
        #[test]
        fn enforces_idempotency_capacity_and_slot_atomicity(
            cap_raw in 1u32..=6,
            seqs in prop::collection::vec(1u64..=12, 1..=16),
            commit_reserved in any::<bool>(),
        ) {
            if let Some(cap) = EventCapacity::try_from_u32(cap_raw) {
                let mut set = RejectedIdSet::new(cap);
                let mut model = BTreeSet::new();
                prop_assert_eq!(set.capacity(), cap);
                prop_assert!(set.is_empty());

                for seq in seqs {
                    if let Ok(id) = EventId::try_new(1, seq) {
                        let res = set.try_insert(id);
                        if model.contains(&id) {
                            prop_assert_eq!(res, Ok(false));
                        } else if model.len() < cap.as_usize() {
                            prop_assert_eq!(res, Ok(true));
                            let _ = model.insert(id);
                        } else {
                            prop_assert_eq!(res, Err(RejectedIdSetFull { capacity: cap }));
                            if let Err(err) = res {
                                prop_assert_eq!(err.capacity(), cap);
                                let msg = err.to_string();
                                prop_assert!(msg.contains("reached capacity"));
                            }
                        }
                        prop_assert_eq!(set.len(), model.len());
                        prop_assert_eq!(set.is_empty(), model.is_empty());
                        prop_assert_eq!(set.contains(id), model.contains(&id));
                        prop_assert_eq!(set.as_btree_set(), &model);
                    }
                }

                if let Ok(fresh) = EventId::try_new(2, 1) {
                    let full = model.len() >= cap.as_usize();
                    match set.try_reserve_fresh(fresh) {
                        Ok(slot) => {
                            prop_assert!(!full);
                            if commit_reserved {
                                slot.commit();
                                let _ = model.insert(fresh);
                            }
                        }
                        Err(err) => {
                            prop_assert!(full);
                            prop_assert_eq!(err.capacity(), cap);
                        }
                    }
                    prop_assert_eq!(set.as_btree_set(), &model);
                }
            }
        }
    }
}

mod event_log_lifecycle {
    use proptest::prelude::*;

    use super::super::EventLog;
    use crate::{CausalRecord, EventCapacity, EventId, Proposal, Refusal};

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct TestPayload {
        tag: u32,
        causes: Vec<EventId>,
    }

    impl CausalRecord for TestPayload {
        fn causes(&self) -> &[EventId] {
            &self.causes
        }
    }

    fn admit_once(
        log: &mut EventLog<TestPayload>,
        id: EventId,
        payload: TestPayload,
        fail_domain: bool,
        fail_persist: bool,
    ) -> Result<Result<crate::Accepted<TestPayload>, Refusal<&'static str>>, &'static str> {
        log.admit_with_persist(
            Proposal::new(id, payload),
            |_, _| if fail_domain { Err("domain-no") } else { Ok(()) },
            |_| if fail_persist { Err("disk full") } else { Ok(()) },
        )
    }

    proptest! {
        #[test]
        fn persistence_rollback_recovery_clone_and_causal_order_hold(
            max_ev_raw in 2u32..=6,
            max_rej_raw in 1u32..=3,
            tag in any::<u32>(),
            commit_reserved_rej in any::<bool>(),
        ) {
            let empty_default: EventLog<TestPayload> = EventLog::default();
            prop_assert_eq!(&empty_default, &EventLog::new());
            prop_assert!(empty_default.is_empty());
            prop_assert_eq!(empty_default.max_events(), EventCapacity::MAX);
            prop_assert_eq!(empty_default.max_rejected(), EventCapacity::MAX);

            if let (Some(max_ev), Some(max_rej)) = (
                EventCapacity::try_from_u32(max_ev_raw),
                EventCapacity::try_from_u32(max_rej_raw),
            ) {
                let sym = EventLog::<TestPayload>::with_max_events(max_ev);
                prop_assert_eq!(sym.max_events(), max_ev);
                prop_assert_eq!(sym.max_rejected(), max_ev);

                let mut log = EventLog::<TestPayload>::with_limits(max_ev, max_rej);
                if let (Ok(e1), Ok(e2), Ok(e3), Ok(e_bad), Ok(e_miss), Ok(e_rej)) = (
                    EventId::try_new(1, 1),
                    EventId::try_new(1, 3),
                    EventId::try_new(1, 2),
                    EventId::try_new(2, 1),
                    EventId::try_new(3, 1),
                    EventId::try_new(4, 1),
                ) {
                    let p1 = TestPayload { tag, causes: Vec::new() };
                    // Failing persistence must leave the log completely unchanged.
                    let before = log.clone();
                    prop_assert_eq!(
                        admit_once(&mut log, e1, p1.clone(), false, true),
                        Err("disk full")
                    );
                    prop_assert_eq!(&log, &before);

                    // Succeeding persistence admits and preserves payload and depth.
                    let admitted1 = admit_once(&mut log, e1, p1.clone(), false, false);
                    prop_assert!(matches!(admitted1, Ok(Ok(_))));
                    if let Ok(Ok(acc1)) = admitted1 {
                        prop_assert_eq!(acc1.into_payload(), p1.clone());
                    }
                    // Repeat admission returns RepeatedAcceptedId without calling persist.
                    prop_assert_eq!(
                        admit_once(&mut log, e1, p1.clone(), false, true),
                        Ok(Err(Refusal::RepeatedAcceptedId(e1)))
                    );
                    prop_assert_eq!(log.len(), 1);
                    prop_assert!(!log.is_empty());
                    prop_assert_eq!(log.causal_depth(e1).map(|d| *d.as_inner()), Some(0));

                    // Child event depending on e1 has depth 1; cloning preserves causal index & clock.
                    let p2 = TestPayload { tag: tag.wrapping_add(1), causes: vec![e1] };
                    let admitted2 = admit_once(&mut log, e2, p2.clone(), false, false);
                    prop_assert!(matches!(admitted2, Ok(Ok(_))));
                    let cloned = log.clone();
                    prop_assert_eq!(&cloned, &log);
                    prop_assert_eq!(cloned.causal_depth(e2).map(|d| *d.as_inner()), Some(1));

                    // Causal order checks reject wrong length, unknown, duplicate, and reversed orders.
                    prop_assert!(log.is_valid_causal_order(&[e1, e2]));
                    prop_assert!(!log.is_valid_causal_order(&[e1]));
                    prop_assert!(!log.is_valid_causal_order(&[e1, e_bad]));
                    prop_assert!(!log.is_valid_causal_order(&[e1, e1]));
                    prop_assert!(!log.is_valid_causal_order(&[e2, e1]));

                    // Domain rejection failure during persist leaves rejected set unchanged;
                    // succeeding persist commits the rejected EventId.
                    let before_dom = log.clone();
                    prop_assert_eq!(
                        admit_once(&mut log, e_bad, TestPayload { tag, causes: Vec::new() }, true, true),
                        Err("disk full")
                    );
                    prop_assert_eq!(&log, &before_dom);

                    // Causal refusal failure during persist leaves rejected set unchanged.
                    prop_assert_eq!(
                        admit_once(&mut log, e_bad, TestPayload { tag, causes: vec![e_miss] }, false, true),
                        Err("disk full")
                    );
                    prop_assert_eq!(&log, &before_dom);

                    // Succeeding persist on domain rejection and causal refusal commits rejected IDs.
                    let dom_persist_ok = admit_once(
                        &mut log,
                        e_bad,
                        TestPayload { tag, causes: Vec::new() },
                        true,
                        false,
                    );
                    let expected_dom = if max_ev_raw == 2 {
                        Ok(Err(Refusal::CapacityExceeded))
                    } else {
                        Ok(Err(Refusal::DomainRejected("domain-no")))
                    };
                    prop_assert_eq!(dom_persist_ok, expected_dom);
                    prop_assert!(log.contains_rejected(e_bad));

                    if let Ok(e_causal_ok) = EventId::try_new(5, 1) {
                        let causal_persist_ok = admit_once(
                            &mut log,
                            e_causal_ok,
                            TestPayload { tag, causes: vec![e_miss] },
                            false,
                            false,
                        );
                        let expected_causal = if max_rej.as_usize() == 1 || max_ev_raw == 2 {
                            Ok(Err(Refusal::CapacityExceeded))
                        } else {
                            Ok(Err(Refusal::MissingCause(e_miss)))
                        };
                        prop_assert_eq!(causal_persist_ok, expected_causal);
                    }

                    // Fill remaining rejected slots and verify both domain & causal overflow paths.
                    for seq in 20u64..26u64 {
                        if let Ok(extra) = EventId::try_new(8, seq) {
                            drop(admit_once(
                                &mut log,
                                extra,
                                TestPayload { tag, causes: vec![e_miss] },
                                false,
                                false,
                            ));
                        }
                    }
                    if let (Ok(e_ov1), Ok(e_ov2)) =
                        (EventId::try_new(11, 1), EventId::try_new(11, 2))
                    {
                        prop_assert_eq!(
                            admit_once(
                                &mut log,
                                e_ov1,
                                TestPayload { tag, causes: Vec::new() },
                                true,
                                false,
                            ),
                            Ok(Err(Refusal::CapacityExceeded))
                        );
                        prop_assert_eq!(
                            admit_once(
                                &mut log,
                                e_ov2,
                                TestPayload { tag, causes: vec![e_miss] },
                                false,
                                false,
                            ),
                            Ok(Err(Refusal::CapacityExceeded))
                        );
                    }

                    // Non-monotonic same-producer cause (seq 2 depending on seq 3) fails closed.
                    if max_ev_raw > 2 {
                        let before_nm = log.clone();
                        let non_mono = admit_once(
                            &mut log,
                            e3,
                            TestPayload { tag, causes: vec![e2] },
                            false,
                            true,
                        );
                        prop_assert_eq!(non_mono, Ok(Err(Refusal::CapacityExceeded)));
                        prop_assert_eq!(&log, &before_nm);
                    }

                    // Recovery replay via restore_accepted + record_rejected + try_reserve_rejected.
                    let mut restored = EventLog::<TestPayload>::with_limits(max_ev, max_rej);
                    prop_assert!(restored.restore_accepted(e1, p1).is_ok());
                    prop_assert!(restored.restore_accepted(e2, p2).is_ok());
                    prop_assert_eq!(
                        restored.restore_accepted(e1, TestPayload { tag, causes: Vec::new() }),
                        Err(Refusal::RepeatedAcceptedId(e1))
                    );
                    prop_assert_eq!(
                        restored.record_rejected(e1),
                        Err(Refusal::RepeatedAcceptedId(e1))
                    );
                    prop_assert_eq!(
                        restored.try_reserve_rejected(e1).err(),
                        Some(Refusal::RepeatedAcceptedId(e1))
                    );
                    prop_assert_eq!(restored.record_rejected(e_bad), Ok(()));
                    prop_assert_eq!(
                        restored.try_reserve_rejected(e_bad).err(),
                        Some(Refusal::RepeatedRejectedId(e_bad))
                    );
                    prop_assert_eq!(restored.rejected_set().len(), 1);

                    // Fill remaining rejected capacity and verify overflow & reservation behavior.
                    match restored.try_reserve_rejected(e_rej) {
                        Ok(slot) => {
                            if commit_reserved_rej {
                                slot.commit();
                                prop_assert!(restored.contains_rejected(e_rej));
                            } else {
                                let _ = slot;
                                prop_assert!(!restored.contains_rejected(e_rej));
                                let expected_err = if max_ev_raw == 2 {
                                    Refusal::CapacityExceeded
                                } else {
                                    Refusal::MissingCause(e_miss)
                                };
                                prop_assert_eq!(
                                    restored.restore_accepted(
                                        e_rej,
                                        TestPayload { tag, causes: vec![e_miss] },
                                    ),
                                    Err(expected_err)
                                );
                                prop_assert!(restored.contains_rejected(e_rej));
                            }
                        }
                        Err(err) => {
                            prop_assert_eq!(err, Refusal::CapacityExceeded);
                            prop_assert_eq!(max_rej.as_usize(), 1);
                        }
                    }

                    // Exhaust rejected set capacity and verify restore_accepted returns CapacityExceeded.
                    for seq in 10u64..20u64 {
                        if let Ok(extra) = EventId::try_new(9, seq) {
                            let _ = restored.record_rejected(extra);
                        }
                    }
                    if let Ok(overflow_id) = EventId::try_new(10, 1) {
                        prop_assert_eq!(
                            restored.restore_accepted(
                                overflow_id,
                                TestPayload { tag, causes: vec![e_miss] },
                            ),
                            Err(Refusal::CapacityExceeded)
                        );
                        prop_assert_eq!(
                            restored.admit(
                                Proposal::new(overflow_id, TestPayload { tag, causes: Vec::new() }),
                                |_, _| Err("domain-no"),
                            ),
                            Err(Refusal::CapacityExceeded)
                        );
                        prop_assert_eq!(
                            restored.admit(
                                Proposal::new(
                                    overflow_id,
                                    TestPayload { tag, causes: vec![e_miss] },
                                ),
                                |_, _| Ok::<(), &'static str>(()),
                            ),
                            Err(Refusal::CapacityExceeded)
                        );
                        prop_assert_eq!(
                            restored.try_reserve_rejected(overflow_id).err(),
                            Some(Refusal::CapacityExceeded)
                        );
                    }
                    let snap = restored.snapshot_ids();
                    prop_assert_eq!(snap.accepted(), &[e1, e2]);
                    prop_assert_eq!(snap.rejected(), restored.rejected());
                }
            }
        }
    }
}

mod depth_math {
    use proptest::prelude::*;

    use super::super::{compute_next_depth, compute_next_depth_bounded};
    use crate::CausalDepth;

    proptest! {
        #[test]
        fn compute_next_depth_and_bounded_match_max_plus_one_and_overflow_semantics(
            raws in prop::collection::vec(
                prop_oneof![0u16..=32, 65_533u16..=65_535u16],
                0..=12,
            ),
        ) {
            let depths: Vec<CausalDepth> =
                raws.iter().filter_map(|&r| CausalDepth::try_new(r).ok()).collect();
            let max_raw = depths.iter().map(|d| *d.as_inner()).max();
            match max_raw {
                None => {
                    prop_assert_eq!(compute_next_depth(&depths), Some(CausalDepth::ZERO));
                    prop_assert_eq!(compute_next_depth_bounded(&depths), CausalDepth::ZERO);
                }
                Some(65_535) => {
                    prop_assert_eq!(compute_next_depth(&depths), None);
                    prop_assert_eq!(compute_next_depth_bounded(&depths), CausalDepth::MAX);
                }
                Some(m) => {
                    let expected = CausalDepth::try_new(m + 1).ok();
                    prop_assert_eq!(compute_next_depth(&depths), expected);
                    prop_assert_eq!(Some(compute_next_depth_bounded(&depths)), expected);
                }
            }
        }
    }
}
