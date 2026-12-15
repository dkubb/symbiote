use std::collections::BTreeMap;

use proptest::prelude::*;
use symbiote_atlas::{PatternId, PatternVersion, sequence};
use symbiote_context::ContextId;
use symbiote_event_log::{Accepted, EventId, Proposal};
use symbiote_kernel::{CapabilityId, Command, ExecutionState, Fact, JobId, SessionId};
use symbiote_petri::GuardTag;

use super::{
    AcceptedReportMetadata, EventLogStore, ExpansionProposalIdentity, InMemoryEventLogStore,
    StoreError,
};
use crate::domain::{JobReportSeq, WorkerReportDigest};
use crate::worker::ExpansionProposal;

fn sample_accepted(seq: u64) -> Option<Accepted<Fact>> {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let id = EventId::try_new(1, seq).ok()?;
    let mut state = ExecutionState::new();
    state
        .apply(Proposal::new(
            id,
            Command::StartSession {
                session: SessionId::const_new::<1>(),
                workflow: wf,
                initial_context_id: ContextId::const_new::<1>(),
                entry_outcome: GuardTag::const_new::<1>(),
                run_salt: None,
            },
        ))
        .ok()
}

mod expansion_proposal_identity {
    use super::*;

    mod from_proposal {
        use super::*;

        proptest! {
            #[test]
            fn classifies_none_inline_and_any_pattern_ref_distinctly(
                suffix in "[a-z0-9]{1,8}",
                ver_raw in prop::option::of(1u16..=64),
            ) {
                if let (Ok(wf), Ok(pid)) = (
                    sequence(vec![CapabilityId::const_new::<1>()]),
                    PatternId::try_new(format!("pat/{suffix}")),
                ) {
                    let version = ver_raw.and_then(|v| PatternVersion::try_new(v).ok());
                    prop_assert_eq!(
                        ExpansionProposalIdentity::from_proposal(None),
                        ExpansionProposalIdentity::None
                    );
                    prop_assert_eq!(
                        ExpansionProposalIdentity::from_proposal(Some(
                            &ExpansionProposal::Inline(wf)
                        )),
                        ExpansionProposalIdentity::Inline
                    );
                    prop_assert_eq!(
                        ExpansionProposalIdentity::from_proposal(Some(
                            &ExpansionProposal::PatternRef { id: pid.clone(), version }
                        )),
                        ExpansionProposalIdentity::PatternRef { id: pid, version }
                    );
                }
            }
        }
    }
}

mod accepted_report_metadata {
    use super::*;

    mod is_empty {
        use super::*;

        proptest! {
            #[test]
            fn matches_all_fields_none(
                has_digest in any::<bool>(),
                has_exp in any::<bool>(),
                has_outcome in any::<bool>(),
                has_cursor in any::<bool>(),
            ) {
                let meta = AcceptedReportMetadata {
                    report_digest: has_digest.then(|| WorkerReportDigest::from_u128(1)),
                    expansion_identity: has_exp.then_some(ExpansionProposalIdentity::None),
                    succeeded_outcome: has_outcome.then_some(GuardTag::const_new::<1>()),
                    job_report_cursor: has_cursor
                        .then_some((JobId::const_new::<1>(), JobReportSeq::INITIAL)),
                };
                prop_assert_eq!(
                    meta.is_empty(),
                    !has_digest && !has_exp && !has_outcome && !has_cursor
                );
            }
        }
    }
}

mod in_memory_event_log_store {
    use super::*;

    mod event_log_store {
        use super::*;

        mod persist_accepted {
            use super::*;

            proptest! {
                #[test]
                fn persists_accepted_once_and_rejects_duplicate_event_id(seq in 1u64..=1_000) {
                    if let Some(ev) = sample_accepted(seq) {
                        let mut store = InMemoryEventLogStore::new();
                        prop_assert_eq!(store.persist_accepted(&ev), Ok(()));
                        prop_assert_eq!(store.accepted(), core::slice::from_ref(&ev));
                        prop_assert_eq!(
                            store.persist_accepted(&ev),
                            Err(StoreError::DuplicateEvent(ev.id()))
                        );
                    }
                }
            }
        }

        mod persist_accepted_with_metadata {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_any_non_empty_metadata_atomically(
                    seq in 1u64..=1_000,
                    high in any::<u64>(),
                    low in any::<u64>(),
                    outcome_raw in 1u16..=16,
                    cursor_raw in 1u64..=100,
                ) {
                    if let (Some(ev), Ok(outcome), Ok(cursor_seq)) = (
                        sample_accepted(seq),
                        GuardTag::try_new(outcome_raw),
                        JobReportSeq::try_new(cursor_raw),
                    ) {
                        let j1 = JobId::const_new::<1>();
                        let meta = AcceptedReportMetadata {
                            report_digest: Some(WorkerReportDigest::from_parts(high, low)),
                            expansion_identity: Some(ExpansionProposalIdentity::Inline),
                            succeeded_outcome: Some(outcome),
                            job_report_cursor: Some((j1, cursor_seq)),
                        };
                        let mut store = InMemoryEventLogStore::new();
                        prop_assert_eq!(store.persist_accepted_with_metadata(&ev, &meta), Ok(()));
                        prop_assert_eq!(store.accepted_report_metadata(ev.id()), Some(meta.clone()));
                        prop_assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, cursor_seq)]));
                        prop_assert_eq!(
                            store.persist_accepted_with_metadata(&ev, &meta),
                            Err(StoreError::DuplicateEvent(ev.id()))
                        );
                    }
                }
            }
        }

        mod accepted_report_metadata {
            use super::*;

            proptest! {
                #[test]
                fn returns_only_metadata_for_persisted_events(
                    seq_a in 1u64..=500,
                    seq_b in 501u64..=1_000,
                    raw_digest in any::<u128>(),
                ) {
                    if let (Some(ev_a), Ok(id_b)) =
                        (sample_accepted(seq_a), EventId::try_new(1, seq_b))
                    {
                        let meta = AcceptedReportMetadata {
                            report_digest: Some(WorkerReportDigest::from_u128(raw_digest)),
                            expansion_identity: Some(ExpansionProposalIdentity::None),
                            succeeded_outcome: Some(GuardTag::const_new::<1>()),
                            job_report_cursor: None,
                        };
                        let mut store = InMemoryEventLogStore::new();
                        prop_assert_eq!(store.accepted_report_metadata(ev_a.id()), None);
                        prop_assert_eq!(
                            store.persist_accepted_with_metadata(&ev_a, &meta),
                            Ok(())
                        );
                        prop_assert_eq!(store.accepted_report_metadata(ev_a.id()), Some(meta));
                        prop_assert_eq!(store.accepted_report_metadata(id_b), None);
                    }
                }
            }
        }

        mod persist_rejected_with_cursor {
            use super::*;

            proptest! {
                #[test]
                fn advances_cursor_to_maximum_across_rejected_events(
                    seqs in prop::collection::vec((1u64..=16, 1u64..=64), 1..=16)
                ) {
                    let j1 = JobId::const_new::<1>();
                    let mut store = InMemoryEventLogStore::new();
                    let mut max_cursor = None::<JobReportSeq>;
                    for (ev_seq, cursor_raw) in seqs {
                        if let (Ok(id), Ok(cursor_seq)) =
                            (EventId::try_new(2, ev_seq), JobReportSeq::try_new(cursor_raw))
                        {
                            prop_assert_eq!(
                                store.persist_rejected_with_cursor(
                                    id,
                                    "refused",
                                    Some((j1, cursor_seq)),
                                ),
                                Ok(())
                            );
                            max_cursor = Some(match max_cursor {
                                Some(prev) => prev.max(cursor_seq),
                                None => cursor_seq,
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

        mod persist_job_report_cursor {
            use super::*;

            proptest! {
                #[test]
                fn monotonic_maximum_per_job(
                    updates in prop::collection::vec((1u64..=4, 1u64..=64), 1..=20)
                ) {
                    let mut store = InMemoryEventLogStore::new();
                    let mut expected: BTreeMap<JobId, JobReportSeq> = BTreeMap::new();
                    for (job_raw, seq_raw) in updates {
                        if let (Ok(job), Ok(seq)) =
                            (JobId::try_new(job_raw), JobReportSeq::try_new(seq_raw))
                        {
                            prop_assert_eq!(store.persist_job_report_cursor(job, seq), Ok(()));
                            let _ = expected
                                .entry(job)
                                .and_modify(|cur| *cur = (*cur).max(seq))
                                .or_insert(seq);
                        }
                    }
                    prop_assert_eq!(store.job_report_cursors(), expected);
                }
            }
        }

        mod job_report_cursors {
            use super::*;

            proptest! {
                #[test]
                fn returns_exact_persisted_cursor_map(
                    pairs in prop::collection::vec((1u64..=4, 1u64..=64), 0..=16)
                ) {
                    let mut store = InMemoryEventLogStore::new();
                    let mut expected: BTreeMap<JobId, JobReportSeq> = BTreeMap::new();
                    for (job_raw, seq_raw) in pairs {
                        if let (Ok(job), Ok(seq)) =
                            (JobId::try_new(job_raw), JobReportSeq::try_new(seq_raw))
                        {
                            prop_assert_eq!(store.persist_job_report_cursor(job, seq), Ok(()));
                            let _ = expected
                                .entry(job)
                                .and_modify(|cur| *cur = (*cur).max(seq))
                                .or_insert(seq);
                        }
                    }
                    prop_assert_eq!(store.job_report_cursors(), expected);
                }
            }
        }
    }

    proptest! {
        #[test]
        fn persists_distinct_rejected_ids_idempotently_in_first_seen_order(
            seqs in prop::collection::vec(1u64..=32, 0..=24)
        ) {
            let mut store = InMemoryEventLogStore::new();
            let mut expected = Vec::new();
            for seq in seqs {
                if let Ok(id) = EventId::try_new(1, seq) {
                    prop_assert_eq!(store.persist_rejected(id, "refused"), Ok(()));
                    if !expected.contains(&id) {
                        expected.push(id);
                    }
                }
            }
            let snap = store.load_snapshot();
            prop_assert!(snap.is_ok());
            if let Ok(snapshot) = snap {
                prop_assert_eq!(snapshot.rejected, expected);
                prop_assert!(snapshot.accepted.is_empty());
            }
        }

        #[test]
        fn never_exceeds_configured_rejected_count_or_reason_byte_limits(
            max_events in 0usize..=8,
            max_bytes in 0usize..=32,
            ops in prop::collection::vec((1u64..=20, 0usize..=10), 0..=30),
        ) {
            let mut store = InMemoryEventLogStore::with_rejected_limits(max_events, max_bytes);
            for (seq, reason_len) in ops {
                if let Ok(id) = EventId::try_new(4, seq) {
                    let reason = "x".repeat(reason_len);
                    drop(store.persist_rejected(id, &reason));
                    let total_bytes: usize =
                        store.rejected_reasons().iter().map(|(_, r)| r.len()).sum();
                    prop_assert!(store.rejected_reasons().len() <= max_events);
                    prop_assert!(total_bytes <= max_bytes);
                }
            }
        }
    }
}
