use symbiote_event_log::{
    Accepted, CausalDepth, CausalRecord, EventCapacity, EventId, EventLog, Proposal, Refusal,
    RejectedIdSet, RejectedIdSetFull,
};

#[derive(Debug, Clone, PartialEq, Eq)]
struct SimpleRecord {
    causes: Vec<EventId>,
}

impl CausalRecord for SimpleRecord {
    fn causes(&self) -> &[EventId] {
        &self.causes
    }
}

fn admit_ok(
    log: &mut EventLog<SimpleRecord>,
    id: EventId,
    causes: Vec<EventId>,
) -> Result<Accepted<SimpleRecord>, Refusal<&'static str>> {
    log.admit(Proposal::new(id, SimpleRecord { causes }), |_, _| Ok(()))
}

mod rejected_id_set {
    use super::*;

    mod new {
        use super::*;

        #[test]
        fn starts_empty_with_configured_capacity() -> Result<(), Box<dyn std::error::Error>> {
            let cap = EventCapacity::const_new::<2>();
            let set = RejectedIdSet::new(cap);
            assert!(set.is_empty());
            assert_eq!(set.len(), 0);
            assert_eq!(set.capacity(), cap);
            assert!(!set.contains(EventId::try_new(1, 1)?));
            assert!(set.as_btree_set().is_empty());
            Ok(())
        }
    }

    mod try_insert {
        use super::*;

        #[test]
        fn enforces_capacity_and_idempotency() -> Result<(), Box<dyn std::error::Error>> {
            let cap = EventCapacity::const_new::<2>();
            let mut set = RejectedIdSet::new(cap);
            let id1 = EventId::try_new(1, 1)?;
            let id2 = EventId::try_new(1, 2)?;
            let id3 = EventId::try_new(1, 3)?;

            assert_eq!(set.try_insert(id1), Ok(true));
            assert_eq!(set.try_insert(id1), Ok(false));
            assert!(!set.is_empty());
            assert_eq!(set.len(), 1);
            assert!(set.contains(id1));

            assert_eq!(set.try_insert(id2), Ok(true));
            assert_eq!(set.len(), 2);
            assert_eq!(set.as_btree_set().len(), 2);

            // Existing id remains idempotent even at capacity; fresh id returns typed full error.
            assert_eq!(set.try_insert(id1), Ok(false));
            let full = set.try_insert(id3);
            assert!(matches!(full, Err(err) if err.capacity() == cap));
            if let Err(err) = full {
                let _: RejectedIdSetFull = err;
                assert!(err.to_string().contains("reached capacity 2"));
            }
            Ok(())
        }
    }

    mod try_reserve_fresh {
        use super::*;

        #[test]
        fn uncommitted_drop_rolls_back_and_commit_inserts_within_capacity()
        -> Result<(), Box<dyn std::error::Error>> {
            let cap = EventCapacity::const_new::<2>();
            let mut set = RejectedIdSet::new(cap);
            let id1 = EventId::try_new(1, 1)?;
            let id2 = EventId::try_new(1, 2)?;
            let id3 = EventId::try_new(1, 3)?;

            assert_eq!(set.try_insert(id1), Ok(true));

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

            // Full set rejects additional reservations.
            assert!(set.try_reserve_fresh(id3).is_err());
            Ok(())
        }
    }
}

mod event_log {
    use super::*;

    mod admit {
        use super::*;

        #[test]
        fn every_declared_cause_contributes_its_clock_and_depth()
        -> Result<(), Box<dyn std::error::Error>> {
            let (a2, b2) = (EventId::try_new(1, 2)?, EventId::try_new(2, 2)?);
            let (c2, d2) = (EventId::try_new(3, 2)?, EventId::try_new(4, 2)?);
            let mut log = EventLog::new();

            assert_eq!(admit_ok(&mut log, a2, Vec::new())?.depth(), CausalDepth::ZERO);
            assert_eq!(admit_ok(&mut log, b2, vec![a2])?.depth(), CausalDepth::const_new::<1>());
            assert_eq!(admit_ok(&mut log, d2, Vec::new())?.depth(), CausalDepth::ZERO);
            assert_eq!(log.len(), 3);

            // The deepest cause counts in either order, and both separate histories survive.
            for causes in [vec![b2, d2], vec![d2, b2]] {
                let mut branch = log.clone();
                assert_eq!(branch, log);
                assert_eq!(
                    admit_ok(&mut branch, c2, causes)?.depth(),
                    CausalDepth::const_new::<2>()
                );
                let accepted_before = branch.len();
                for ancestor in [a2, b2, c2, d2] {
                    let proposed = EventId::try_new(*ancestor.producer(), 1)?;
                    let refused = admit_ok(&mut branch, proposed, vec![c2]);
                    assert_eq!(
                        refused,
                        Err(Refusal::NonMonotonicProducerCause { proposed, cause: ancestor })
                    );
                    assert!(branch.contains_rejected(proposed));
                    assert!(!branch.contains_accepted(proposed));
                    assert_eq!(branch.len(), accepted_before);
                }
                assert_eq!(
                    admit_ok(&mut branch, EventId::try_new(4, 3)?, vec![c2])?.depth(),
                    CausalDepth::const_new::<3>()
                );
            }
            Ok(())
        }

        #[test]
        fn first_bad_cause_decides_the_refusal() -> Result<(), Box<dyn std::error::Error>> {
            let (a1, a2) = (EventId::try_new(1, 1)?, EventId::try_new(1, 2)?);
            let missing = EventId::try_new(9, 9)?;
            let mut log = EventLog::new();
            assert_eq!(admit_ok(&mut log, a2, Vec::new())?.depth(), CausalDepth::ZERO);

            let mut nm_branch = log.clone();
            assert_eq!(
                admit_ok(&mut nm_branch, a1, vec![a2, missing]),
                Err(Refusal::NonMonotonicProducerCause { proposed: a1, cause: a2 })
            );
            assert_eq!(nm_branch.len(), 1);
            assert!(nm_branch.contains_accepted(a2));
            assert!(nm_branch.contains_rejected(a1));

            let mut missing_branch = log.clone();
            assert_eq!(
                admit_ok(&mut missing_branch, a1, vec![missing, a2]),
                Err(Refusal::MissingCause(missing))
            );
            assert_eq!(missing_branch.len(), 1);
            assert!(missing_branch.contains_accepted(a2));
            assert!(missing_branch.contains_rejected(a1));
            Ok(())
        }

        #[test]
        fn handles_empty_ordered_and_62_000_wide_fan_in_without_stack_overflow()
        -> Result<(), Box<dyn std::error::Error>> {
            // Ordered and reversed depth selection.
            let mut small = EventLog::new();
            let r0 = EventId::try_new(1, 1)?;
            let d1 = EventId::try_new(1, 2)?;
            let d2 = EventId::try_new(1, 3)?;
            assert_eq!(admit_ok(&mut small, r0, Vec::new())?.depth(), CausalDepth::ZERO);
            assert_eq!(admit_ok(&mut small, d1, vec![r0])?.depth(), CausalDepth::const_new::<1>());
            assert_eq!(admit_ok(&mut small, d2, vec![d1])?.depth(), CausalDepth::const_new::<2>());
            assert_eq!(
                admit_ok(&mut small, EventId::try_new(2, 1)?, vec![d1, d2])?.depth(),
                CausalDepth::const_new::<3>()
            );
            assert_eq!(
                admit_ok(&mut small, EventId::try_new(3, 1)?, vec![d2, d1])?.depth(),
                CausalDepth::const_new::<3>()
            );

            // Real 62,000-cause wide fan-in with a 42-deep chain at interior index 31,000.
            let mut wide_log = EventLog::new();
            let mut prev = EventId::try_new(3, 1)?;
            assert_eq!(admit_ok(&mut wide_log, prev, Vec::new())?.depth(), CausalDepth::ZERO);
            for seq in 2u64..=43u64 {
                let id = EventId::try_new(3, seq)?;
                let accepted = admit_ok(&mut wide_log, id, vec![prev])?;
                assert_eq!(accepted.depth().as_u16(), u16::try_from(seq - 1)?);
                prev = id;
            }
            let deep_tip = prev;
            assert_eq!(wide_log.causal_depth(deep_tip), Some(CausalDepth::const_new::<42>()));

            let mut wide_causes = Vec::with_capacity(62_000);
            for seq in 1u64..=62_000u64 {
                let root_id = EventId::try_new(1, seq)?;
                drop(admit_ok(&mut wide_log, root_id, Vec::new())?);
                wide_causes.push(root_id);
            }
            wide_causes[31_000] = deep_tip;

            let join = admit_ok(&mut wide_log, EventId::try_new(2, 1)?, wide_causes)?;
            assert_eq!(join.depth(), CausalDepth::const_new::<43>());
            Ok(())
        }

        #[test]
        fn merges_causal_clocks_symmetrically_across_all_producer_ordering_branches()
        -> Result<(), Box<dyn std::error::Error>> {
            // Exercise out-of-order clock insertion (trailing, middle, leading, replace)
            // and symmetric two-way merge covering lhs < rhs, rhs < lhs, lhs == rhs
            // (both seq branches), and trailing tails on both sides.
            let mut base = EventLog::new();
            let p1_s1 = EventId::try_new(1, 1)?;
            let p1_s3 = EventId::try_new(1, 3)?;
            let p2_s2 = EventId::try_new(2, 2)?;
            let p2_s5 = EventId::try_new(2, 5)?;
            let p3_s4 = EventId::try_new(3, 4)?;
            let p4_s2 = EventId::try_new(4, 2)?;
            let p5_s2 = EventId::try_new(5, 2)?;
            let p6_s2 = EventId::try_new(6, 2)?;

            // Chain exercising trailing append (2->4), leading insert (1), middle insert (3), replace (2).
            drop(admit_ok(&mut base, p2_s2, Vec::new())?);
            let c_p4 = EventId::try_new(4, 1)?;
            drop(admit_ok(&mut base, c_p4, vec![p2_s2])?);
            drop(admit_ok(&mut base, p1_s1, vec![c_p4])?);
            drop(admit_ok(&mut base, p3_s4, vec![p1_s1])?);
            drop(admit_ok(&mut base, p2_s5, vec![p3_s4])?);

            // Build clean lhs = {1:3, 2:2, 5:2} and rhs = {1:1, 2:5, 3:4, 6:2} on a fresh log.
            let mut log = EventLog::new();
            drop(admit_ok(&mut log, p1_s1, Vec::new())?);
            drop(admit_ok(&mut log, p1_s3, Vec::new())?);
            let lhs_mid = EventId::try_new(2, 2)?;
            drop(admit_ok(&mut log, lhs_mid, vec![p1_s3])?);
            let lhs_ev = p5_s2;
            drop(admit_ok(&mut log, lhs_ev, vec![lhs_mid])?);

            let rhs_mid = EventId::try_new(2, 5)?;
            drop(admit_ok(&mut log, rhs_mid, vec![p1_s1])?);
            let rhs_b = p3_s4;
            drop(admit_ok(&mut log, rhs_b, vec![rhs_mid])?);
            let rhs_ev = p6_s2;
            drop(admit_ok(&mut log, rhs_ev, vec![rhs_b])?);

            let expected_clock = [
                (1u16, p1_s3),
                (2u16, rhs_mid),
                (3u16, rhs_b),
                (4u16, p4_s2),
                (5u16, lhs_ev),
                (6u16, rhs_ev),
            ];

            for causes in [vec![lhs_ev, rhs_ev], vec![rhs_ev, lhs_ev]] {
                let mut merged = log.clone();
                drop(admit_ok(&mut merged, p4_s2, causes)?);
                for (prod, anc) in expected_clock {
                    let mut probe_low = merged.clone();
                    let lower = EventId::try_new(prod, *anc.seq() - 1)?;
                    assert!(!probe_low.contains_accepted(lower));
                    assert_eq!(
                        admit_ok(&mut probe_low, lower, vec![p4_s2]),
                        Err(Refusal::NonMonotonicProducerCause { proposed: lower, cause: anc })
                    );
                    let mut probe_high = merged.clone();
                    let higher = EventId::try_new(prod, *anc.seq() + 1)?;
                    assert!(admit_ok(&mut probe_high, higher, vec![p4_s2]).is_ok());
                }
                let mut probe_absent = merged.clone();
                assert!(admit_ok(&mut probe_absent, EventId::try_new(9, 1)?, vec![p4_s2]).is_ok());
            }
            Ok(())
        }
    }

    mod admit_with_persist {
        use super::*;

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
                EventCapacity::const_new::<4>(),
                EventCapacity::const_new::<2>(),
            );
            assert_eq!(log.rejected_set().capacity(), EventCapacity::const_new::<2>());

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
                EventCapacity::const_new::<2>(),
                EventCapacity::const_new::<1>(),
            );
            let slot = reserve_log.try_reserve_rejected(id1)?;
            slot.commit();
            assert!(reserve_log.contains_rejected(id1));

            Ok(())
        }
    }

    mod contains_rejected {
        use super::*;

        #[test]
        fn returns_true_only_for_permanently_rejected_ids() -> Result<(), Box<dyn std::error::Error>>
        {
            let mut log: EventLog<SimpleRecord> = EventLog::new();
            let accepted_id = EventId::try_new(1, 1)?;
            let rejected_id = EventId::try_new(2, 1)?;
            let unseen_id = EventId::try_new(3, 1)?;

            assert!(!log.contains_rejected(accepted_id));
            assert!(!log.contains_rejected(rejected_id));
            assert!(!log.contains_rejected(unseen_id));

            drop(admit_ok(&mut log, accepted_id, Vec::new())?);
            let err = log
                .admit(Proposal::new(rejected_id, SimpleRecord { causes: Vec::new() }), |_, _| {
                    Err("rejected")
                });
            assert_eq!(err, Err(Refusal::DomainRejected("rejected")));

            assert!(!log.contains_rejected(accepted_id));
            assert!(log.contains_rejected(rejected_id));
            assert!(!log.contains_rejected(unseen_id));
            Ok(())
        }
    }

    mod rejected_set {
        use std::collections::BTreeSet;

        use super::*;

        #[test]
        fn exposes_exact_set_of_rejected_ids() -> Result<(), Box<dyn std::error::Error>> {
            let mut log: EventLog<SimpleRecord> = EventLog::new();
            let accepted_id = EventId::try_new(1, 1)?;
            let rej_a = EventId::try_new(2, 1)?;
            let rej_b = EventId::try_new(3, 2)?;

            assert!(log.rejected_set().is_empty());

            drop(admit_ok(&mut log, accepted_id, Vec::new())?);
            assert!(log.rejected_set().is_empty());

            assert_eq!(
                log.admit(Proposal::new(rej_a, SimpleRecord { causes: Vec::new() }), |_, _| {
                    Err("a")
                }),
                Err(Refusal::DomainRejected("a"))
            );
            assert_eq!(
                log.admit(Proposal::new(rej_b, SimpleRecord { causes: Vec::new() }), |_, _| {
                    Err("b")
                }),
                Err(Refusal::DomainRejected("b"))
            );

            let expected = BTreeSet::from([rej_a, rej_b]);
            assert_eq!(log.rejected_set().as_btree_set(), &expected);
            Ok(())
        }
    }
}

#[cfg(feature = "serde")]
mod event_log_id_snapshot {
    mod serde {
        mod deserialize {
            use symbiote_event_log::{
                DEFAULT_MAX_EVENTS, DEFAULT_MAX_REJECTED, EventId, EventLogIdSnapshot,
            };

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
