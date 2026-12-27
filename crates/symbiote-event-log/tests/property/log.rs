#[cfg(feature = "serde")]
mod event_log_id_snapshot {
    mod serde {
        mod deserialize {
            use std::collections::BTreeSet;

            use proptest::prelude::*;
            use symbiote_event_log::{
                DEFAULT_MAX_EVENTS, DEFAULT_MAX_REJECTED, EventId, EventLogIdSnapshot,
            };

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

mod rejected_id_set {
    use std::collections::BTreeSet;

    use proptest::prelude::*;
    use symbiote_event_log::{EventCapacity, EventId, RejectedIdSet, RejectedIdSetFull};

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn initializes_empty_set_with_requested_capacity(
                cap_raw in 1u32..=64,
                probe_seq in 1u64..=64,
            ) {
                let cap = EventCapacity::try_from_u32(cap_raw)
                    .ok_or_else(|| TestCaseError::fail("expected valid capacity"))?;
                let probe = EventId::try_new(1, probe_seq)
                    .map_err(|err| TestCaseError::fail(format!("expected valid id: {err}")))?;
                let set = RejectedIdSet::new(cap);
                prop_assert_eq!(set.capacity(), cap);
                prop_assert_eq!(set.len(), 0);
                prop_assert!(set.is_empty());
                prop_assert!(!set.contains(probe));
                prop_assert!(set.as_btree_set().is_empty());
            }
        }
    }

    mod try_insert {
        use super::*;

        proptest! {
            #[test]
            fn enforces_idempotency_and_capacity_bounds(
                cap_raw in 1u32..=6,
                seqs in prop::collection::vec(1u64..=12, 1..=16),
            ) {
                let cap = EventCapacity::try_from_u32(cap_raw)
                    .ok_or_else(|| TestCaseError::fail("expected valid capacity"))?;
                let mut set = RejectedIdSet::new(cap);
                let mut model = BTreeSet::new();

                for seq in seqs {
                    let id = EventId::try_new(1, seq)
                        .map_err(|err| TestCaseError::fail(format!("expected valid id: {err}")))?;
                    let res = set.try_insert(id);
                    if model.contains(&id) {
                        prop_assert_eq!(res, Ok(false));
                    } else if model.len() < cap.as_usize() {
                        prop_assert_eq!(res, Ok(true));
                        let _ = model.insert(id);
                    } else {
                        let err: RejectedIdSetFull = res
                            .err()
                            .ok_or_else(|| TestCaseError::fail("expected full refusal"))?;
                        prop_assert_eq!(err.capacity(), cap);
                        let msg = err.to_string();
                        prop_assert!(msg.contains("reached capacity"));
                    }
                    prop_assert_eq!(set.len(), model.len());
                    prop_assert_eq!(set.is_empty(), model.is_empty());
                    prop_assert_eq!(set.contains(id), model.contains(&id));
                    prop_assert_eq!(set.as_btree_set(), &model);
                }
            }
        }
    }

    mod try_reserve_fresh {
        use super::*;

        proptest! {
            #[test]
            fn enforces_capacity_and_slot_commit_atomicity(
                cap_raw in 1u32..=6,
                initial_count in 0usize..=6,
                commit_reserved in any::<bool>(),
            ) {
                let cap = EventCapacity::try_from_u32(cap_raw)
                    .ok_or_else(|| TestCaseError::fail("expected valid capacity"))?;
                let mut set = RejectedIdSet::new(cap);
                let mut model = BTreeSet::new();
                let seed_count = initial_count.min(cap.as_usize());

                for idx in 1..=seed_count {
                    let seq = u64::try_from(idx)
                        .map_err(|err| TestCaseError::fail(format!("expected u64 seq: {err}")))?;
                    let id = EventId::try_new(1, seq)
                        .map_err(|err| TestCaseError::fail(format!("expected valid id: {err}")))?;
                    prop_assert_eq!(set.try_insert(id), Ok(true));
                    let _ = model.insert(id);
                }

                let fresh = EventId::try_new(2, 1)
                    .map_err(|err| TestCaseError::fail(format!("expected fresh id: {err}")))?;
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
                prop_assert_eq!(set.contains(fresh), !full && commit_reserved);
            }
        }
    }
}

mod event_log {
    use std::collections::{BTreeMap, BTreeSet};

    use proptest::prelude::*;
    use symbiote_event_log::{
        Accepted, CausalDepth, CausalRecord, EventCapacity, EventId, EventLog, Proposal, Refusal,
    };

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
    ) -> Result<Result<Accepted<TestPayload>, Refusal<&'static str>>, &'static str> {
        log.admit_with_persist(
            Proposal::new(id, payload),
            |_, _| if fail_domain { Err("domain-no") } else { Ok(()) },
            |_| if fail_persist { Err("disk full") } else { Ok(()) },
        )
    }

    mod admit {
        use super::*;

        proptest! {
            #[test]
            fn merged_causal_clock_matches_btreemap_pointwise_max_and_enforces_monotonicity(
                branches in prop::collection::vec(
                    prop::collection::vec(1u16..=12, 1..=6),
                    0..=4,
                ),
                self_prod in 1u16..=12,
            ) {
                // Assign strictly increasing EVEN sequences per producer across all admitted
                // branch events so every odd sequence (`anc - 1`, `anc + 1`, `1`) is guaranteed
                // fresh for non-colliding causal monotonicity probes across all 13 producers.
                let mut log = EventLog::<TestPayload>::new();
                let mut next_even_seq: BTreeMap<u16, u64> = BTreeMap::new();
                let mut branch_tips: Vec<EventId> = Vec::new();
                let mut branch_clocks: Vec<BTreeMap<u16, EventId>> = Vec::new();

                for prod_chain in branches {
                    let mut prev: Option<EventId> = None;
                    let mut clock: BTreeMap<u16, EventId> = BTreeMap::new();
                    for prod in prod_chain {
                        let seq = next_even_seq
                            .entry(prod)
                            .and_modify(|s| *s += 2)
                            .or_insert(2);
                        let id = EventId::try_new(prod, *seq);
                        prop_assert!(id.is_ok());
                        if let Ok(id) = id {
                            let causes: Vec<EventId> = prev.into_iter().collect();
                            let admitted = log.admit(
                                Proposal::new(id, TestPayload { tag: 0, causes }),
                                |_, _| Ok::<(), &'static str>(()),
                            );
                            prop_assert!(admitted.is_ok());
                            let _ = clock.insert(prod, id);
                            prev = Some(id);
                        }
                    }
                    if let Some(tip) = prev {
                        branch_tips.push(tip);
                        branch_clocks.push(clock);
                    }
                }

                let join_seq = next_even_seq
                    .entry(self_prod)
                    .and_modify(|s| *s += 2)
                    .or_insert(2);
                let self_id = EventId::try_new(self_prod, *join_seq);
                prop_assert!(self_id.is_ok());
                if let Ok(self_id) = self_id {
                    let mut rev_tips = branch_tips.clone();
                    rev_tips.reverse();

                    let mut expected: BTreeMap<u16, EventId> = BTreeMap::new();
                    for ref_clock in &branch_clocks {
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

                    for ordered_tips in [branch_tips, rev_tips] {
                        let mut joined = log.clone();
                        let admitted = joined.admit(
                            Proposal::new(self_id, TestPayload { tag: 1, causes: ordered_tips }),
                            |_, _| Ok::<(), &'static str>(()),
                        );
                        prop_assert!(admitted.is_ok());

                        for p in 1u16..=13 {
                            if let Some(anc) = expected.get(&p).copied() {
                                let lower = EventId::try_new(p, *anc.seq() - 1);
                                let higher = EventId::try_new(p, *anc.seq() + 1);
                                prop_assert!(lower.is_ok() && higher.is_ok());
                                if let (Ok(lower), Ok(higher)) = (lower, higher) {
                                    let mut low_probe = joined.clone();
                                    let low_res = low_probe.admit(
                                        Proposal::new(
                                            lower,
                                            TestPayload { tag: 2, causes: vec![self_id] },
                                        ),
                                        |_, _| Ok::<(), &'static str>(()),
                                    );
                                    prop_assert_eq!(
                                        low_res,
                                        Err(Refusal::NonMonotonicProducerCause {
                                            proposed: lower,
                                            cause: anc,
                                        })
                                    );

                                    let mut high_probe = joined.clone();
                                    let high_res = high_probe.admit(
                                        Proposal::new(
                                            higher,
                                            TestPayload { tag: 3, causes: vec![self_id] },
                                        ),
                                        |_, _| Ok::<(), &'static str>(()),
                                    );
                                    prop_assert!(high_res.is_ok());
                                }
                            } else {
                                let fresh = EventId::try_new(p, 1);
                                prop_assert!(fresh.is_ok());
                                if let Ok(fresh) = fresh {
                                    let mut absent_probe = joined.clone();
                                    let res = absent_probe.admit(
                                        Proposal::new(
                                            fresh,
                                            TestPayload { tag: 4, causes: vec![self_id] },
                                        ),
                                        |_, _| Ok::<(), &'static str>(()),
                                    );
                                    prop_assert!(res.is_ok());
                                }
                            }
                        }
                    }
                }
            }

            #[test]
            fn causal_depth_matches_max_cause_depth_plus_one_across_arbitrary_dags(
                cause_masks in prop::collection::vec(prop::collection::vec(0usize..16, 0..=6), 1..=16),
            ) {
                let mut log = EventLog::<TestPayload>::new();
                let mut admitted_ids: Vec<EventId> = Vec::with_capacity(cause_masks.len());
                let mut depth_oracle: BTreeMap<EventId, u16> = BTreeMap::new();

                for (seq, raw_indices) in (1u64..).zip(cause_masks) {
                    let id = EventId::try_new(1, seq);
                    prop_assert!(id.is_ok());
                    if let Ok(id) = id {
                        let causes: Vec<EventId> = if admitted_ids.is_empty() {
                            Vec::new()
                        } else {
                            raw_indices
                                .into_iter()
                                .map(|idx| admitted_ids[idx % admitted_ids.len()])
                                .collect()
                        };
                        let mut max_cause_depth: Option<u16> = None;
                        for cause in &causes {
                            let depth = depth_oracle.get(cause).copied();
                            prop_assert!(depth.is_some());
                            if let Some(depth) = depth {
                                max_cause_depth = Some(
                                    max_cause_depth.map_or(depth, |cur| cur.max(depth)),
                                );
                            }
                        }
                        let expected_depth = max_cause_depth.map_or(0u16, |m| m + 1);
                        let res = log.admit(
                            Proposal::new(id, TestPayload { tag: 0, causes }),
                            |_, _| Ok::<(), &'static str>(()),
                        );
                        prop_assert!(res.is_ok());
                        if let Ok(accepted) = res {
                            prop_assert_eq!(accepted.depth().as_u16(), expected_depth);
                            prop_assert_eq!(
                                log.causal_depth(id),
                                CausalDepth::try_new(expected_depth).ok()
                            );
                        }
                        let _ = depth_oracle.insert(id, expected_depth);
                        admitted_ids.push(id);
                    }
                }
            }
        }
    }

    mod admit_with_persist {
        use super::*;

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
                    let mut model_rejected: BTreeSet<EventId> = BTreeSet::new();
                    if let (Ok(e1), Ok(e2), Ok(e3), Ok(e_bad), Ok(e_miss), Ok(e_rej)) = (
                        EventId::try_new(1, 1),
                        EventId::try_new(1, 3),
                        EventId::try_new(1, 2),
                        EventId::try_new(2, 1),
                        EventId::try_new(3, 1),
                        EventId::try_new(4, 1),
                    ) {
                        let p1 = TestPayload { tag, causes: Vec::new() };
                        let before = log.clone();
                        prop_assert_eq!(
                            admit_once(&mut log, e1, p1.clone(), false, true),
                            Err("disk full")
                        );
                        prop_assert_eq!(&log, &before);
                        prop_assert_eq!(log.rejected(), &model_rejected);

                        let admitted1 = admit_once(&mut log, e1, p1.clone(), false, false);
                        prop_assert!(matches!(admitted1, Ok(Ok(_))));
                        if let Ok(Ok(acc1)) = admitted1 {
                            prop_assert_eq!(acc1.into_payload(), p1.clone());
                        }
                        prop_assert_eq!(
                            admit_once(&mut log, e1, p1.clone(), false, true),
                            Ok(Err(Refusal::RepeatedAcceptedId(e1)))
                        );
                        prop_assert_eq!(log.len(), 1);
                        prop_assert!(!log.is_empty());
                        prop_assert_eq!(log.causal_depth(e1).map(|d| *d.as_inner()), Some(0));

                        let p2 = TestPayload { tag: tag.wrapping_add(1), causes: vec![e1] };
                        let admitted2 = admit_once(&mut log, e2, p2.clone(), false, false);
                        prop_assert!(matches!(admitted2, Ok(Ok(_))));
                        let cloned = log.clone();
                        prop_assert_eq!(&cloned, &log);
                        prop_assert_eq!(cloned.causal_depth(e2).map(|d| *d.as_inner()), Some(1));

                        prop_assert!(log.is_valid_causal_order(&[e1, e2]));
                        prop_assert!(!log.is_valid_causal_order(&[e1]));
                        prop_assert!(!log.is_valid_causal_order(&[e1, e_bad]));
                        prop_assert!(!log.is_valid_causal_order(&[e1, e1]));
                        prop_assert!(!log.is_valid_causal_order(&[e2, e1]));

                        let before_dom = log.clone();
                        prop_assert_eq!(
                            admit_once(
                                &mut log,
                                e_bad,
                                TestPayload { tag, causes: Vec::new() },
                                true,
                                true,
                            ),
                            Err("disk full")
                        );
                        prop_assert_eq!(&log, &before_dom);
                        prop_assert_eq!(log.rejected(), &model_rejected);

                        prop_assert_eq!(
                            admit_once(
                                &mut log,
                                e_bad,
                                TestPayload { tag, causes: vec![e_miss] },
                                false,
                                true,
                            ),
                            Err("disk full")
                        );
                        prop_assert_eq!(&log, &before_dom);
                        prop_assert_eq!(log.rejected(), &model_rejected);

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
                        let _ = model_rejected.insert(e_bad);
                        prop_assert_eq!(log.rejected(), &model_rejected);

                        if let Ok(e_causal_ok) = EventId::try_new(5, 1) {
                            let causal_persist_ok = admit_once(
                                &mut log,
                                e_causal_ok,
                                TestPayload { tag, causes: vec![e_miss] },
                                false,
                                false,
                            );
                            if model_rejected.len() >= max_rej.as_usize() {
                                prop_assert_eq!(causal_persist_ok, Ok(Err(Refusal::CapacityExceeded)));
                            } else if max_ev_raw == 2 {
                                prop_assert_eq!(causal_persist_ok, Ok(Err(Refusal::CapacityExceeded)));
                                let _ = model_rejected.insert(e_causal_ok);
                            } else {
                                prop_assert_eq!(
                                    causal_persist_ok,
                                    Ok(Err(Refusal::MissingCause(e_miss)))
                                );
                                let _ = model_rejected.insert(e_causal_ok);
                            }
                            prop_assert_eq!(log.rejected(), &model_rejected);
                        }

                        // Fill remaining rejected slots against the independent model.
                        for seq in 20u64..26u64 {
                            if let Ok(extra) = EventId::try_new(8, seq) {
                                let res = admit_once(
                                    &mut log,
                                    extra,
                                    TestPayload { tag, causes: vec![e_miss] },
                                    false,
                                    false,
                                );
                                if model_rejected.len() < max_rej.as_usize() {
                                    let _ = model_rejected.insert(extra);
                                    if max_ev_raw == 2 {
                                        prop_assert_eq!(res, Ok(Err(Refusal::CapacityExceeded)));
                                    } else {
                                        prop_assert_eq!(res, Ok(Err(Refusal::MissingCause(e_miss))));
                                    }
                                } else {
                                    prop_assert_eq!(res, Ok(Err(Refusal::CapacityExceeded)));
                                }
                                prop_assert_eq!(log.rejected(), &model_rejected);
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
                            prop_assert_eq!(log.rejected(), &model_rejected);
                        }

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

                        // Recovery replay verified against an independent restored_rejected model.
                        let mut restored = EventLog::<TestPayload>::with_limits(max_ev, max_rej);
                        let mut restored_rejected: BTreeSet<EventId> = BTreeSet::new();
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
                        let _ = restored_rejected.insert(e_bad);
                        prop_assert_eq!(
                            restored.try_reserve_rejected(e_bad).err(),
                            Some(Refusal::RepeatedRejectedId(e_bad))
                        );
                        prop_assert_eq!(restored.rejected(), &restored_rejected);

                        match restored.try_reserve_rejected(e_rej) {
                            Ok(slot) => {
                                prop_assert!(restored_rejected.len() < max_rej.as_usize());
                                if commit_reserved_rej {
                                    slot.commit();
                                    let _ = restored_rejected.insert(e_rej);
                                    prop_assert_eq!(restored.rejected(), &restored_rejected);
                                } else {
                                    let _ = slot;
                                    prop_assert_eq!(restored.rejected(), &restored_rejected);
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
                                    let _ = restored_rejected.insert(e_rej);
                                    prop_assert_eq!(restored.rejected(), &restored_rejected);
                                }
                            }
                            Err(err) => {
                                prop_assert_eq!(err, Refusal::CapacityExceeded);
                                prop_assert_eq!(max_rej.as_usize(), 1);
                            }
                        }

                        for seq in 10u64..20u64 {
                            if let Ok(extra) = EventId::try_new(9, seq) {
                                let res = restored.record_rejected(extra);
                                if restored_rejected.len() < max_rej.as_usize() {
                                    prop_assert_eq!(res, Ok(()));
                                    let _ = restored_rejected.insert(extra);
                                } else {
                                    prop_assert_eq!(res, Err(Refusal::CapacityExceeded));
                                }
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
                                    Proposal::new(
                                        overflow_id,
                                        TestPayload { tag, causes: Vec::new() },
                                    ),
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
                        prop_assert_eq!(snap.rejected(), &restored_rejected);
                    }
                }
            }
        }
    }

    mod contains_rejected {
        use super::*;

        proptest! {
            #[test]
            fn returns_true_iff_event_id_was_permanently_rejected(
                ops in prop::collection::vec((1u16..=4, 1u64..=8, any::<bool>()), 1..=16),
                probe_prod in 1u16..=5,
                probe_seq in 1u64..=10,
            ) {
                let mut log: EventLog<TestPayload> = EventLog::new();
                let mut accepted = BTreeSet::new();
                let mut rejected = BTreeSet::new();

                for (prod, seq, allow) in ops {
                    let id = EventId::try_new(prod, seq)
                        .map_err(|err| TestCaseError::fail(format!("expected valid id: {err}")))?;
                    let res = log.admit(
                        Proposal::new(id, TestPayload { tag: 1, causes: Vec::new() }),
                        |_, _| if allow { Ok(()) } else { Err("domain-reject") },
                    );
                    if accepted.contains(&id) {
                        prop_assert_eq!(res, Err(Refusal::RepeatedAcceptedId(id)));
                    } else if rejected.contains(&id) {
                        prop_assert_eq!(res, Err(Refusal::RepeatedRejectedId(id)));
                    } else if allow {
                        prop_assert!(res.is_ok());
                        let _ = accepted.insert(id);
                    } else {
                        prop_assert_eq!(res, Err(Refusal::DomainRejected("domain-reject")));
                        let _ = rejected.insert(id);
                    }
                    prop_assert_eq!(log.contains_rejected(id), rejected.contains(&id));
                }

                let probe = EventId::try_new(probe_prod, probe_seq)
                    .map_err(|err| TestCaseError::fail(format!("expected probe id: {err}")))?;
                prop_assert_eq!(log.contains_rejected(probe), rejected.contains(&probe));
                for &acc in &accepted {
                    prop_assert!(!log.contains_rejected(acc));
                }
                for &rej in &rejected {
                    prop_assert!(log.contains_rejected(rej));
                }
            }
        }
    }

    mod rejected_set {
        use super::*;

        proptest! {
            #[test]
            fn matches_exact_independent_set_of_rejected_ids(
                ops in prop::collection::vec((1u16..=4, 1u64..=8, any::<bool>()), 0..=16),
            ) {
                let mut log: EventLog<TestPayload> = EventLog::new();
                let mut accepted = BTreeSet::new();
                let mut expected_rejected = BTreeSet::new();

                prop_assert_eq!(log.rejected_set().as_btree_set(), &expected_rejected);

                for (prod, seq, allow) in ops {
                    let id = EventId::try_new(prod, seq)
                        .map_err(|err| TestCaseError::fail(format!("expected valid id: {err}")))?;
                    let res = log.admit(
                        Proposal::new(id, TestPayload { tag: 1, causes: Vec::new() }),
                        |_, _| if allow { Ok(()) } else { Err("domain-reject") },
                    );
                    if !accepted.contains(&id) && !expected_rejected.contains(&id) {
                        if allow {
                            prop_assert!(res.is_ok());
                            let _ = accepted.insert(id);
                        } else {
                            prop_assert_eq!(res, Err(Refusal::DomainRejected("domain-reject")));
                            let _ = expected_rejected.insert(id);
                        }
                    }
                    prop_assert_eq!(log.rejected_set().as_btree_set(), &expected_rejected);
                }
            }
        }
    }
}
