use proptest::prelude::*;
use symbiote_event_log::EventId;
use symbiote_runtime::EventLogStore;

use super::FaultyEventLogStore;
use crate::fault::Percent;
use crate::rng::SimSeed;

mod faulty_event_log_store {
    use super::*;

    fn sample_worker_succeeded(
        seq: u64,
        job: symbiote_kernel::JobId,
        outcome: symbiote_petri::GuardTag,
        with_expansion: bool,
    ) -> Option<symbiote_event_log::Accepted<symbiote_kernel::Fact>> {
        let wf =
            symbiote_atlas::sequence(vec![symbiote_kernel::CapabilityId::const_new::<1>()]).ok()?;
        let id = EventId::try_new(2, seq).ok()?;
        let mut log = symbiote_event_log::EventLog::<symbiote_kernel::Fact>::new();
        let fact = symbiote_kernel::Fact::JobSucceeded {
            job,
            outcome,
            output_context_id: symbiote_context::ContextId::const_new::<2>(),
            proposed_expansion: with_expansion.then_some(wf),
            causes: Vec::new(),
        };
        log.admit(
            symbiote_event_log::Proposal::<symbiote_kernel::Fact, ()>::new(id, fact),
            |_, _| Ok::<(), ()>(()),
        )
        .ok()
    }

    mod injected_cursor_faults {
        use super::*;

        proptest! {
            #[test]
            fn counts_standalone_cursor_faults_independently_of_rejected_faults(
                seed in any::<u64>(),
                raw_pct in 0u8..=100,
                cap in 0usize..=4,
            ) {
                if let Ok(pct) = Percent::try_new(raw_pct) {
                    let j1 = symbiote_kernel::JobId::const_new::<1>();
                    let c2 = symbiote_runtime::JobReportCursor::Next(
                        symbiote_runtime::JobReportSeq::const_new::<2>(),
                    );
                    let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                        .with_max_consecutive_faults(cap);
                    let mut faults = 0usize;
                    while store.persist_job_report_cursor(j1, c2).is_err() {
                        faults += 1;
                        prop_assert!(faults <= cap);
                    }
                    prop_assert_eq!(store.injected_cursor_faults(), faults);
                    prop_assert_eq!(store.injected_rejected_faults(), 0);
                    prop_assert_eq!(store.injected_accepted_faults(), 0);
                }
            }
        }
    }

    mod total_injected_faults {
        use super::*;

        proptest! {
            #[test]
            fn equals_sum_of_accepted_rejected_and_cursor_faults(
                seed in any::<u64>(),
                raw_pct in 0u8..=100,
                cap in 0usize..=3,
            ) {
                if let (Ok(pct), Ok(rej_id), Some(ev)) = (
                    Percent::try_new(raw_pct),
                    EventId::try_new(2, 2),
                    sample_worker_succeeded(
                        1,
                        symbiote_kernel::JobId::const_new::<1>(),
                        symbiote_petri::GuardTag::const_new::<1>(),
                        false,
                    ),
                ) {
                    let j1 = symbiote_kernel::JobId::const_new::<1>();
                    let c2 = symbiote_runtime::JobReportCursor::Next(
                        symbiote_runtime::JobReportSeq::const_new::<2>(),
                    );
                    let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                        .with_max_consecutive_faults(cap);
                    while store.persist_accepted(&ev).is_err() {}
                    while store.persist_rejected(rej_id, "refused").is_err() {}
                    while store.persist_job_report_cursor(j1, c2).is_err() {}
                    prop_assert_eq!(
                        store.total_injected_faults(),
                        store.injected_accepted_faults()
                            + store.injected_rejected_faults()
                            + store.injected_cursor_faults()
                    );
                }
            }
        }
    }

    proptest! {
        #[test]
        fn retries_always_converge_within_consecutive_cap_and_are_deterministic(
            seed in any::<u64>(),
            raw_pct in 0u8..=100,
            cap in 0usize..=4,
        ) {
            if let Ok(pct) = Percent::try_new(raw_pct) {
                let mut a = FaultyEventLogStore::new(SimSeed(seed), pct)
                    .with_max_consecutive_faults(cap);
                let mut b = FaultyEventLogStore::new(SimSeed(seed), pct)
                    .with_max_consecutive_faults(cap);
                for seq in 1u64..=8 {
                    if let Ok(id) = EventId::try_new(2, seq) {
                        let mut attempts_a = 0usize;
                        while a.persist_rejected(id, "refused").is_err() {
                            attempts_a += 1;
                            prop_assert!(attempts_a <= cap);
                        }
                        let mut attempts_b = 0usize;
                        while b.persist_rejected(id, "refused").is_err() {
                            attempts_b += 1;
                            prop_assert!(attempts_b <= cap);
                        }
                        prop_assert_eq!(attempts_a, attempts_b);
                    }
                }
                prop_assert_eq!(a, b);
            }
        }
    }

    mod event_log_store {
        use super::*;

        mod persist_accepted_with_metadata {
            use super::*;

            proptest! {
                #[test]
                fn converges_and_preserves_metadata(
                    seed in any::<u64>(),
                    raw_pct in 0u8..=100,
                    cap in 0usize..=4,
                    raw_digest in any::<u128>(),
                ) {
                    let j1 = symbiote_kernel::JobId::const_new::<1>();
                    if let (Ok(pct), Some(ev)) = (
                        Percent::try_new(raw_pct),
                        sample_worker_succeeded(
                            1,
                            j1,
                            symbiote_petri::GuardTag::const_new::<1>(),
                            true,
                        ),
                    ) {
                        let c2 = symbiote_runtime::JobReportCursor::Next(
                            symbiote_runtime::JobReportSeq::const_new::<2>(),
                        );
                        let meta = symbiote_runtime::AcceptedReportMetadata {
                            report_digest: Some(symbiote_runtime::WorkerReportDigest::from_u128(
                                raw_digest,
                            )),
                            expansion_identity: Some(
                                symbiote_runtime::ExpansionProposalIdentity::Inline,
                            ),
                            resolved_pattern: None,
                            succeeded_outcome: Some(symbiote_petri::GuardTag::const_new::<1>()),
                            job_report_cursor: Some((j1, c2)),
                        };
                        let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                            .with_max_consecutive_faults(cap);
                        let mut attempts = 0usize;
                        while store.persist_accepted_with_metadata(&ev, &meta).is_err() {
                            prop_assert_eq!(store.accepted_report_metadata(ev.id()), None);
                            prop_assert!(store.job_report_cursors().is_empty());
                            attempts += 1;
                            prop_assert!(attempts <= cap);
                        }
                        prop_assert_eq!(store.accepted_report_metadata(ev.id()), Some(meta));
                        prop_assert_eq!(store.job_report_cursors().get(&j1).copied(), Some(c2));
                    }
                }
            }
        }

        mod accepted_report_metadata {
            use super::*;

            proptest! {
                #[test]
                fn returns_none_before_persist_and_exact_metadata_after(
                    raw_digest in any::<u128>(),
                ) {
                    let j1 = symbiote_kernel::JobId::const_new::<1>();
                    if let Some(ev) = sample_worker_succeeded(
                        1,
                        j1,
                        symbiote_petri::GuardTag::const_new::<1>(),
                        false,
                    ) {
                        let meta = symbiote_runtime::AcceptedReportMetadata {
                            report_digest: Some(symbiote_runtime::WorkerReportDigest::from_u128(
                                raw_digest,
                            )),
                            expansion_identity: Some(
                                symbiote_runtime::ExpansionProposalIdentity::None,
                            ),
                            resolved_pattern: None,
                            succeeded_outcome: Some(symbiote_petri::GuardTag::const_new::<1>()),
                            job_report_cursor: None,
                        };
                        let mut store = FaultyEventLogStore::new(SimSeed(1), Percent::ZERO);
                        prop_assert_eq!(store.accepted_report_metadata(ev.id()), None);
                        prop_assert_eq!(store.persist_accepted_with_metadata(&ev, &meta), Ok(()));
                        prop_assert_eq!(store.accepted_report_metadata(ev.id()), Some(meta));
                    }
                }
            }
        }

        mod persist_rejected_with_cursor {
            use super::*;

            proptest! {
                #[test]
                fn converges_and_advances_cursor_after_faults_clear(
                    seed in any::<u64>(),
                    raw_pct in 0u8..=100,
                    cap in 0usize..=4,
                    seq_raw in prop::option::of(1u64..=32),
                ) {
                    let cursor = match seq_raw {
                        Some(raw) => symbiote_runtime::JobReportSeq::try_new(raw)
                            .ok()
                            .map(symbiote_runtime::JobReportCursor::Next),
                        None => Some(symbiote_runtime::JobReportCursor::Exhausted),
                    };
                    if let (Ok(pct), Ok(id), Some(cursor)) =
                        (Percent::try_new(raw_pct), EventId::try_new(2, 1), cursor)
                    {
                        let j1 = symbiote_kernel::JobId::const_new::<1>();
                        let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                            .with_max_consecutive_faults(cap);
                        let mut attempts = 0usize;
                        while store
                            .persist_rejected_with_cursor(id, "refused", Some((j1, cursor)))
                            .is_err()
                        {
                            prop_assert!(store.job_report_cursors().is_empty());
                            attempts += 1;
                            prop_assert!(attempts <= cap);
                        }
                        prop_assert_eq!(store.job_report_cursors().get(&j1).copied(), Some(cursor));
                    }
                }
            }
        }

        mod persist_job_report_cursor {
            use super::*;

            proptest! {
                #[test]
                fn converges_and_persists_cursor_after_faults_clear(
                    seed in any::<u64>(),
                    raw_pct in 0u8..=100,
                    cap in 0usize..=4,
                    seq_raw in prop::option::of(1u64..=32),
                ) {
                    let cursor = match seq_raw {
                        Some(raw) => symbiote_runtime::JobReportSeq::try_new(raw)
                            .ok()
                            .map(symbiote_runtime::JobReportCursor::Next),
                        None => Some(symbiote_runtime::JobReportCursor::Exhausted),
                    };
                    if let (Ok(pct), Some(cursor)) = (Percent::try_new(raw_pct), cursor) {
                        let j1 = symbiote_kernel::JobId::const_new::<1>();
                        let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                            .with_max_consecutive_faults(cap);
                        let mut attempts = 0usize;
                        while store.persist_job_report_cursor(j1, cursor).is_err() {
                            prop_assert!(store.job_report_cursors().is_empty());
                            attempts += 1;
                            prop_assert!(attempts <= cap);
                        }
                        prop_assert_eq!(store.job_report_cursors().get(&j1).copied(), Some(cursor));
                    }
                }
            }
        }

        mod job_report_cursors {
            use super::*;

            proptest! {
                #[test]
                fn returns_maximum_cursor_persisted_across_faulty_retries(
                    seed in any::<u64>(),
                    raw_pct in 0u8..=100,
                    cap in 0usize..=3,
                    seqs in prop::collection::vec(prop::option::of(1u64..=32), 1..=6),
                ) {
                    if let Ok(pct) = Percent::try_new(raw_pct) {
                        let j1 = symbiote_kernel::JobId::const_new::<1>();
                        let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                            .with_max_consecutive_faults(cap);
                        let mut max_cursor = None::<symbiote_runtime::JobReportCursor>;
                        for seq_raw in seqs {
                            let cursor = match seq_raw {
                                Some(raw) => symbiote_runtime::JobReportSeq::try_new(raw)
                                    .ok()
                                    .map(symbiote_runtime::JobReportCursor::Next),
                                None => Some(symbiote_runtime::JobReportCursor::Exhausted),
                            };
                            if let Some(cursor) = cursor {
                                while store.persist_job_report_cursor(j1, cursor).is_err() {}
                                max_cursor = Some(match max_cursor {
                                    Some(prev) => prev.max_cursor(cursor),
                                    None => cursor,
                                });
                            }
                        }
                        if let Some(expected) = max_cursor {
                            prop_assert_eq!(
                                store.job_report_cursors().get(&j1).copied(),
                                Some(expected)
                            );
                        }
                    }
                }
            }
        }
    }
}
