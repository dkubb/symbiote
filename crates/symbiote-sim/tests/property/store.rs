use proptest::prelude::*;
use symbiote_event_log::EventId;
use symbiote_runtime::EventLogStore;

use super::FaultyEventLogStore;
use crate::fault::Percent;
use crate::rng::SimSeed;

mod faulty_event_log_store {
    use super::*;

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

        #[test]
        fn persist_accepted_with_metadata_converges_and_preserves_metadata(
            seed in any::<u64>(),
            raw_pct in 0u8..=100,
            cap in 0usize..=4,
            raw_digest in any::<u128>(),
        ) {
            if let (Ok(pct), Ok(wf), Ok(id)) = (
                Percent::try_new(raw_pct),
                symbiote_atlas::sequence(vec![symbiote_kernel::CapabilityId::const_new::<1>()]),
                EventId::try_new(1, 1),
            ) {
                let mut state = symbiote_kernel::ExecutionState::new();
                if let Ok(ev) = state.apply(symbiote_event_log::Proposal::new(
                    id,
                    symbiote_kernel::Command::StartSession {
                        session: symbiote_kernel::SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: symbiote_context::ContextId::const_new::<1>(),
                        entry_outcome: symbiote_petri::GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                )) {
                    let j1 = symbiote_kernel::JobId::const_new::<1>();
                    let s2 = symbiote_runtime::JobReportSeq::const_new::<2>();
                    let meta = symbiote_runtime::AcceptedReportMetadata {
                        report_digest: Some(symbiote_runtime::WorkerReportDigest::from_u128(
                            raw_digest,
                        )),
                        expansion_identity: Some(
                            symbiote_runtime::ExpansionProposalIdentity::Inline,
                        ),
                        succeeded_outcome: Some(symbiote_petri::GuardTag::const_new::<1>()),
                        job_report_cursor: Some((j1, s2)),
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
                    prop_assert_eq!(store.job_report_cursors().get(&j1).copied(), Some(s2));
                }
            }
        }
    }

    mod event_log_store {
        use super::*;

        mod persist_rejected_with_cursor {
            use super::*;

            proptest! {
                #[test]
                fn converges_and_advances_cursor_after_faults_clear(
                    seed in any::<u64>(),
                    raw_pct in 0u8..=100,
                    cap in 0usize..=4,
                    seq_raw in 1u64..=32,
                ) {
                    if let (Ok(pct), Ok(id), Ok(seq)) = (
                        Percent::try_new(raw_pct),
                        EventId::try_new(2, 1),
                        symbiote_runtime::JobReportSeq::try_new(seq_raw),
                    ) {
                        let j1 = symbiote_kernel::JobId::const_new::<1>();
                        let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                            .with_max_consecutive_faults(cap);
                        let mut attempts = 0usize;
                        while store
                            .persist_rejected_with_cursor(id, "refused", Some((j1, seq)))
                            .is_err()
                        {
                            prop_assert!(store.job_report_cursors().is_empty());
                            attempts += 1;
                            prop_assert!(attempts <= cap);
                        }
                        prop_assert_eq!(store.job_report_cursors().get(&j1).copied(), Some(seq));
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
                    seq_raw in 1u64..=32,
                ) {
                    if let (Ok(pct), Ok(seq)) = (
                        Percent::try_new(raw_pct),
                        symbiote_runtime::JobReportSeq::try_new(seq_raw),
                    ) {
                        let j1 = symbiote_kernel::JobId::const_new::<1>();
                        let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                            .with_max_consecutive_faults(cap);
                        let mut attempts = 0usize;
                        while store.persist_job_report_cursor(j1, seq).is_err() {
                            prop_assert!(store.job_report_cursors().is_empty());
                            attempts += 1;
                            prop_assert!(attempts <= cap);
                        }
                        prop_assert_eq!(store.job_report_cursors().get(&j1).copied(), Some(seq));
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
                    seqs in prop::collection::vec(1u64..=32, 1..=6),
                ) {
                    if let Ok(pct) = Percent::try_new(raw_pct) {
                        let j1 = symbiote_kernel::JobId::const_new::<1>();
                        let mut store = FaultyEventLogStore::new(SimSeed(seed), pct)
                            .with_max_consecutive_faults(cap);
                        let mut max_seq = None::<symbiote_runtime::JobReportSeq>;
                        for seq_raw in seqs {
                            if let Ok(seq) = symbiote_runtime::JobReportSeq::try_new(seq_raw) {
                                while store.persist_job_report_cursor(j1, seq).is_err() {}
                                max_seq = Some(match max_seq {
                                    Some(prev) => prev.max(seq),
                                    None => seq,
                                });
                            }
                        }
                        if let Some(expected) = max_seq {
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
