use std::collections::BTreeMap;

use proptest::prelude::*;
use symbiote_atlas::{PatternId, PatternVersion, sequence};
use symbiote_context::ContextId;
use symbiote_event_log::{Accepted, EventId, Proposal};
use symbiote_kernel::{CapabilityId, Command, ExecutionState, Fact, JobId, SessionId};
use symbiote_petri::GuardTag;

use super::{
    AcceptedReportMetadata, EventLogSnapshot, EventLogStore, ExpansionProposalIdentity,
    InMemoryEventLogStore, StoreError,
};
use crate::domain::{JobReportCursor, JobReportSeq, WorkerReportDigest};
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

fn sample_worker_succeeded(
    seq: u64,
    job: JobId,
    outcome: GuardTag,
    with_expansion: bool,
) -> Option<Accepted<Fact>> {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let id = EventId::try_new(2, seq).ok()?;
    let mut log = symbiote_event_log::EventLog::<Fact>::new();
    let fact = Fact::JobSucceeded {
        job,
        outcome,
        output_context_id: ContextId::const_new::<2>(),
        proposed_expansion: with_expansion.then_some(wf),
        causes: Vec::new(),
    };
    log.admit(Proposal::<Fact, ()>::new(id, fact), |_, _| Ok::<(), ()>(())).ok()
}

mod event_log_store {
    use super::*;

    struct MinimalStore;

    impl EventLogStore for MinimalStore {
        fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
            Ok(EventLogSnapshot::new())
        }

        fn persist_accepted(&mut self, _event: &Accepted<Fact>) -> Result<(), StoreError> {
            Ok(())
        }

        fn persist_rejected(&mut self, _id: EventId, _reason: &str) -> Result<(), StoreError> {
            Ok(())
        }
    }

    mod persist_accepted_with_metadata {
        use super::*;

        proptest! {
            #[test]
            fn rejects_non_empty_metadata_and_accepts_empty(
                seq in 1u64..=100,
                digest in any::<u128>(),
            ) {
                if let Some(ev) = sample_worker_succeeded(seq, JobId::const_new::<1>(), GuardTag::const_new::<1>(), false) {
                    let mut store = MinimalStore;
                    prop_assert_eq!(
                        store.persist_accepted_with_metadata(&ev, &AcceptedReportMetadata::default()),
                        Ok(())
                    );
                    let meta = AcceptedReportMetadata {
                        report_digest: Some(WorkerReportDigest::from_u128(digest)),
                        ..AcceptedReportMetadata::default()
                    };
                    prop_assert_eq!(
                        store.persist_accepted_with_metadata(&ev, &meta),
                        Err(StoreError::UnsupportedOperation(
                            crate::StoreUnsupportedOperation::AcceptedReportMetadata
                        ))
                    );
                }
            }
        }
    }

    mod accepted_report_metadata {
        use super::*;

        proptest! {
            #[test]
            fn returns_none_for_any_event_id(seq in 1u64..=1_000) {
                if let Ok(id) = EventId::try_new(2, seq) {
                    prop_assert_eq!(MinimalStore.accepted_report_metadata(id), None);
                }
            }
        }
    }

    mod persist_rejected_with_cursor {
        use super::*;

        proptest! {
            #[test]
            fn rejects_non_none_cursor_and_accepts_none(
                seq in 1u64..=100,
                cursor_raw in prop::option::of(1u64..=64),
            ) {
                if let Ok(id) = EventId::try_new(2, seq) {
                    let mut store = MinimalStore;
                    prop_assert_eq!(store.persist_rejected_with_cursor(id, "r", None), Ok(()));
                    let cursor = cursor_raw
                        .and_then(JobReportSeq::try_from_u64)
                        .map_or(JobReportCursor::Exhausted, JobReportCursor::Next);
                    prop_assert_eq!(
                        store.persist_rejected_with_cursor(id, "r", Some((JobId::const_new::<1>(), cursor))),
                        Err(StoreError::UnsupportedOperation(
                            crate::StoreUnsupportedOperation::RejectedReportCursor
                        ))
                    );
                }
            }
        }
    }

    mod persist_job_report_cursor {
        use super::*;

        proptest! {
            #[test]
            fn fails_closed_for_any_job_and_cursor(
                job_raw in 1u64..=16,
                cursor_raw in prop::option::of(1u64..=64),
            ) {
                if let Some(job) = JobId::try_from_u64(job_raw) {
                    let cursor = cursor_raw
                        .and_then(JobReportSeq::try_from_u64)
                        .map_or(JobReportCursor::Exhausted, JobReportCursor::Next);
                    let mut store = MinimalStore;
                    prop_assert_eq!(
                        store.persist_job_report_cursor(job, cursor),
                        Err(StoreError::UnsupportedOperation(
                            crate::StoreUnsupportedOperation::JobReportCursor
                        ))
                    );
                }
            }
        }
    }

    mod job_report_cursors {
        use super::*;

        proptest! {
            #[test]
            fn always_returns_empty_map(_dummy in 0u8..=4) {
                prop_assert!(MinimalStore.job_report_cursors().is_empty());
            }
        }
    }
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
                    let version = ver_raw.and_then(PatternVersion::try_from_u16);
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
                has_resolved in any::<bool>(),
                has_outcome in any::<bool>(),
                has_cursor in any::<bool>(),
            ) {
                if let Ok(pid) = symbiote_atlas::PatternId::try_new("pat/p".to_owned()) {
                    let meta = AcceptedReportMetadata {
                        report_digest: has_digest.then(|| WorkerReportDigest::from_u128(1)),
                        expansion_identity: has_exp.then_some(ExpansionProposalIdentity::None),
                        resolved_pattern: has_resolved
                            .then_some((pid, symbiote_atlas::PatternVersion::const_new::<1>())),
                        succeeded_outcome: has_outcome.then_some(GuardTag::const_new::<1>()),
                        job_report_cursor: has_cursor
                            .then_some((JobId::const_new::<1>(), JobReportCursor::INITIAL)),
                    };
                    prop_assert_eq!(
                        meta.is_empty(),
                        !has_digest && !has_exp && !has_resolved && !has_outcome && !has_cursor
                    );
                }
            }
        }
    }
}

mod in_memory_event_log_store {
    use super::*;

    mod with_report_cursor_limit {
        use super::*;

        proptest! {
            #[test]
            fn caps_advancing_standalone_cursor_records_at_configured_limit(
                limit in 0usize..=8,
                updates in 1usize..=16,
            ) {
                let mut store = InMemoryEventLogStore::new().with_report_cursor_limit(limit);
                let j1 = JobId::const_new::<1>();
                let mut accepted_advances = 0usize;
                for idx in 1..=updates {
                    if let Some(seq) = JobReportSeq::try_from_u64(idx as u64 + 1) {
                        let res = store.persist_job_report_cursor(j1, JobReportCursor::Next(seq));
                        if accepted_advances < limit {
                            prop_assert_eq!(res, Ok(()));
                            accepted_advances += 1;
                        } else {
                            prop_assert_eq!(
                                res,
                                Err(StoreError::CapacityExceeded {
                                    resource: crate::StoreCapacityResource::ReportCursorRecords,
                                    limit,
                                })
                            );
                        }
                    }
                }
            }
        }
    }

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
                    cursor_raw in prop::option::of(1u64..=100),
                ) {
                    let j1 = JobId::const_new::<1>();
                    if let (Some(outcome), Some(cursor)) = (
                        GuardTag::try_from_u16(outcome_raw),
                        match cursor_raw {
                            Some(raw) => JobReportSeq::try_from_u64(raw).map(JobReportCursor::Next),
                            None => Some(JobReportCursor::Exhausted),
                        },
                    )
                        && let Some(ev) = sample_worker_succeeded(seq, j1, outcome, true)
                    {
                        let meta = AcceptedReportMetadata {
                            report_digest: Some(WorkerReportDigest::from_parts(high, low)),
                            expansion_identity: Some(ExpansionProposalIdentity::Inline),
                            resolved_pattern: None,
                            succeeded_outcome: Some(outcome),
                            job_report_cursor: Some((j1, cursor)),
                        };
                        let mut store = InMemoryEventLogStore::new();
                        prop_assert_eq!(store.persist_accepted_with_metadata(&ev, &meta), Ok(()));
                        prop_assert_eq!(store.accepted_report_metadata(ev.id()), Some(meta.clone()));
                        prop_assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, cursor)]));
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
                    let j1 = JobId::const_new::<1>();
                    if let (Some(ev_a), Ok(id_b)) = (
                        sample_worker_succeeded(seq_a, j1, GuardTag::const_new::<1>(), false),
                        EventId::try_new(2, seq_b),
                    ) {
                        let meta = AcceptedReportMetadata {
                            report_digest: Some(WorkerReportDigest::from_u128(raw_digest)),
                            expansion_identity: Some(ExpansionProposalIdentity::None),
                            resolved_pattern: None,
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
                    seqs in prop::collection::vec((1u64..=16, prop::option::of(1u64..=64)), 1..=16)
                ) {
                    let j1 = JobId::const_new::<1>();
                    let mut store = InMemoryEventLogStore::new();
                    let mut max_cursor = None::<JobReportCursor>;
                    for (ev_seq, cursor_raw) in seqs {
                        let cursor = match cursor_raw {
                            Some(raw) => JobReportSeq::try_from_u64(raw).map(JobReportCursor::Next),
                            None => Some(JobReportCursor::Exhausted),
                        };
                        if let (Ok(id), Some(cursor)) = (EventId::try_new(2, ev_seq), cursor) {
                            prop_assert_eq!(
                                store.persist_rejected_with_cursor(
                                    id,
                                    "refused",
                                    Some((j1, cursor)),
                                ),
                                Ok(())
                            );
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

        mod persist_job_report_cursor {
            use super::*;

            proptest! {
                #[test]
                fn monotonic_maximum_per_job(
                    updates in prop::collection::vec((1u64..=4, prop::option::of(1u64..=64)), 1..=20)
                ) {
                    let mut store = InMemoryEventLogStore::new();
                    let mut expected: BTreeMap<JobId, JobReportCursor> = BTreeMap::new();
                    for (job_raw, seq_raw) in updates {
                        let cursor = match seq_raw {
                            Some(raw) => JobReportSeq::try_from_u64(raw).map(JobReportCursor::Next),
                            None => Some(JobReportCursor::Exhausted),
                        };
                        if let (Some(job), Some(cursor)) = (JobId::try_from_u64(job_raw), cursor) {
                            prop_assert_eq!(store.persist_job_report_cursor(job, cursor), Ok(()));
                            let _ = expected
                                .entry(job)
                                .and_modify(|cur| *cur = cur.max_cursor(cursor))
                                .or_insert(cursor);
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
                    pairs in prop::collection::vec((1u64..=4, prop::option::of(1u64..=64)), 0..=16)
                ) {
                    let mut store = InMemoryEventLogStore::new();
                    let mut expected: BTreeMap<JobId, JobReportCursor> = BTreeMap::new();
                    for (job_raw, seq_raw) in pairs {
                        let cursor = match seq_raw {
                            Some(raw) => JobReportSeq::try_from_u64(raw).map(JobReportCursor::Next),
                            None => Some(JobReportCursor::Exhausted),
                        };
                        if let (Some(job), Some(cursor)) = (JobId::try_from_u64(job_raw), cursor) {
                            prop_assert_eq!(store.persist_job_report_cursor(job, cursor), Ok(()));
                            let _ = expected
                                .entry(job)
                                .and_modify(|cur| *cur = cur.max_cursor(cursor))
                                .or_insert(cursor);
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
            max_events in 1usize..=8,
            max_bytes in 0usize..=32,
            ops in prop::collection::vec((1u64..=20, 0usize..=10), 0..=30),
        ) {
            let Some(max_events_cap) = symbiote_event_log::EventCapacity::try_from_usize(max_events) else {
                return Ok(());
            };
            let mut store = InMemoryEventLogStore::with_rejected_limits(max_events_cap, max_bytes);
            for (seq, reason_len) in ops {
                if let Ok(id) = EventId::try_new(4, seq) {
                    let reason = "x".repeat(reason_len);
                    let _ = store.persist_rejected(id, &reason);
                    let total_bytes: usize =
                        store.rejected_reasons().iter().map(|(_, r)| r.len()).sum();
                    prop_assert!(store.rejected_reasons().len() <= max_events);
                    prop_assert!(total_bytes <= max_bytes);
                }
            }
        }
    }
}

mod store_error_and_metadata_validation {
    use super::super::{
        ContextStoreSink as _, MAX_REJECTED_REASON_BYTES, NoopContextSink, StoreCausalViolation,
        StoreContextIntegrityError, bound_rejected_reason, validate_accepted_report_metadata,
        validate_rejected_cursor,
    };
    use super::*;
    use crate::domain::{
        CorruptLogReason, InvalidRecordReason, PersistedArtifactKind, StoreCapacityResource,
        StoreCausalRefusalKind, StoreErrorKind, StoreFailureClass, StoreIdentityTarget,
        StoreIoErrorKind, StoreIoOp, StoreKind, StorePathError, StoreRollbackPhase,
        StoreUnsupportedOperation,
    };

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn bound_rejected_reason_and_error_classification_enforce_contracts(seed in any::<u8>()) {
            // EventLogSnapshot::new & is_empty, InMemoryEventLogStore::default & is_empty,
            // MinimalStore default job_report_cursor, NoopContextSink.
            let snap = EventLogSnapshot::new();
            {
                struct MinStore;
                impl EventLogStore for MinStore {
                    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                        Ok(EventLogSnapshot::new())
                    }
                    fn persist_accepted(&mut self, _: &Accepted<Fact>) -> Result<(), StoreError> {
                        Ok(())
                    }
                    fn persist_rejected(&mut self, _: EventId, _: &str) -> Result<(), StoreError> {
                        Ok(())
                    }
                }
                prop_assert_eq!(MinStore.job_report_cursor(JobId::const_new::<1>()), None);
            }

            prop_assert!(snap.is_empty());
            let mut mem = InMemoryEventLogStore::default();
            prop_assert!(mem.is_empty());
            let mut noop = NoopContextSink;
            let ctx = symbiote_context::Context::<String>::empty();
            prop_assert_eq!(noop.persist_context(ContextId::const_new::<1>(), &ctx), Ok(()));
            prop_assert_eq!(noop.ensure_persisted(ContextId::const_new::<1>(), &ctx), Ok(()));

            // bound_rejected_reason: short, > 1 MiB raw cap, > 699 KiB ASCII within JSON budget,
            // and 700 KiB control chars hitting the 4 MiB JSON-escaped truncation cap.
            prop_assert_eq!(bound_rejected_reason("ok"), "ok");
            let ascii_700k = format!("\"{}\"", "a".repeat(700_000));
            prop_assert_eq!(bound_rejected_reason(&ascii_700k).len(), ascii_700k.len());
            let raw_over = "a".repeat(MAX_REJECTED_REASON_BYTES + 16);
            prop_assert_eq!(bound_rejected_reason(&raw_over).len(), MAX_REJECTED_REASON_BYTES);
            let ctrl_700k = "\u{01}".repeat(700_000);
            let bounded_ctrl = bound_rejected_reason(&ctrl_700k);
            prop_assert!(bounded_ctrl.len() < ctrl_700k.len());

            // StoreError Display, kind, failure_class, is_transient, is_permanent, is_permanent_record_error, is_refusals_full.
            if let Ok(eid) = EventId::try_new(1, u64::from(seed) + 1) {
                let mut errors = vec![
                    StoreError::DuplicateEvent(eid),
                    StoreError::RecordTooLarge { actual: 10, limit: 5 },
                    StoreError::InvalidRecord(InvalidRecordReason::OutcomeMismatch),
                    StoreError::CapacityExceeded {
                        resource: StoreCapacityResource::RejectedEvents,
                        limit: 10,
                    },
                    StoreError::CapacityExceeded {
                        resource: StoreCapacityResource::RejectedReasonBytes,
                        limit: 10,
                    },
                    StoreError::CapacityExceeded {
                        resource: StoreCapacityResource::ReportCursorRecords,
                        limit: 10,
                    },
                    StoreError::UnsupportedOperation(StoreUnsupportedOperation::JobReportCursor),
                    StoreError::CausalViolation(StoreCausalViolation::InvalidCausalEvent {
                        id: eid,
                        kind: StoreCausalRefusalKind::MissingCause,
                    }),
                    StoreError::ContextIntegrity(StoreContextIntegrityError::DuplicateContextId(
                        ContextId::const_new::<1>(),
                    )),
                    StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::EventLog,
                        reason: CorruptLogReason::MalformedJson,
                        line: Some(3),
                    },
                    StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::EventLog,
                        reason: CorruptLogReason::MalformedJson,
                        line: None,
                    },
                    StoreError::InvalidPath(StorePathError::EmptyPath),
                    StoreError::Poisoned(StoreKind::EventLog),
                    StoreError::IdentityLost(StoreIdentityTarget::LogFile),
                    StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::LogRollback,
                    },
                    StoreError::RollbackFailed {
                        primary: None,
                        phase: StoreRollbackPhase::DirectorySync,
                    },
                    StoreError::LockHeld,
                    StoreError::Io { op: StoreIoOp::WriteFile, kind: StoreIoErrorKind::StorageFull },
                ];
                if let Err(unsup) = crate::FormatVersion::decode_optional(
                    PersistedArtifactKind::EventLog,
                    Some(99),
                ) {
                    errors.push(StoreError::UnsupportedFormatVersion(unsup));
                }
                for err in errors {
                    prop_assert!(!err.to_string().is_empty());
                    prop_assert_eq!(err.is_transient(), err.failure_class() == StoreFailureClass::Transient);
                    prop_assert_eq!(err.is_permanent(), err.failure_class() == StoreFailureClass::Permanent);
                    let _ = err.is_permanent_record_error();
                    let _ = err.is_refusals_full();
                }

                // persist_rejected_with_cursor on AlreadyAccepted -> DuplicateEvent, and AlreadyRejected with None & Some cursor.
                if let Some(acc) = sample_accepted(u64::from(seed) + 1) {
                    prop_assert_eq!(mem.persist_accepted(&acc), Ok(()));
                    prop_assert!(!mem.is_empty());
                    prop_assert_eq!(
                        mem.persist_rejected_with_cursor(acc.id(), "dup", None),
                        Err(StoreError::DuplicateEvent(acc.id()))
                    );
                }
                if let Ok(w_id) = EventId::try_new(2, u64::from(seed) + 50) {
                    prop_assert_eq!(mem.persist_rejected_with_cursor(w_id, "r1", None), Ok(()));
                    prop_assert_eq!(mem.persist_rejected_with_cursor(w_id, "r2", None), Ok(()));
                    let c2 = JobReportCursor::Next(JobReportSeq::const_new::<2>());
                    prop_assert_eq!(
                        mem.persist_rejected_with_cursor(w_id, "r3", Some((JobId::const_new::<1>(), c2))),
                        Ok(())
                    );
                    prop_assert_eq!(mem.job_report_cursor(JobId::const_new::<1>()), Some(c2));
                }
            }

            // validate_rejected_cursor rejects non-worker producer with cursor.
            if let Ok(coord_id) = EventId::try_new(1, 1) {
                prop_assert_eq!(
                    validate_rejected_cursor(
                        coord_id,
                        Some((JobId::const_new::<1>(), JobReportCursor::INITIAL)),
                    ),
                    Err(InvalidRecordReason::RejectedCursorRequiresWorkerProducer)
                );
            }

            // Exhaustive validate_accepted_report_metadata negative & positive controls.
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let g1 = GuardTag::const_new::<1>();
            let g2 = GuardTag::const_new::<2>();
            if let (Ok(pat_a), Ok(pat_b), Some(coord_ev), Some(succ_no_exp), Some(succ_exp)) = (
                PatternId::try_new("pat/a".to_owned()),
                PatternId::try_new("pat/b".to_owned()),
                sample_accepted(1),
                sample_worker_succeeded(1, j1, g1, false),
                sample_worker_succeeded(2, j1, g1, true),
            ) {
                let v1 = PatternVersion::const_new::<1>();
                let v2 = PatternVersion::const_new::<2>();
                let digest_only = AcceptedReportMetadata {
                    report_digest: Some(WorkerReportDigest::from_u128(1)),
                    ..AcceptedReportMetadata::default()
                };
                // Non-worker producer with non-empty metadata.
                prop_assert_eq!(
                    validate_accepted_report_metadata(&coord_ev, &digest_only),
                    Err(InvalidRecordReason::MetadataRequiresWorkerProducer)
                );
                // Non-worker fact emitted by worker producer.
                let mut log = symbiote_event_log::EventLog::<Fact>::new();
                if let (Ok(wid), Ok(wf)) =
                    (EventId::try_new(2, 10), sequence(vec![CapabilityId::const_new::<1>()]))
                    && let Ok(non_worker_fact) = log.admit(
                        Proposal::<Fact, ()>::new(
                            wid,
                            Fact::SessionStarted {
                                session: SessionId::const_new::<1>(),
                                workflow: wf,
                                initial_context_id: ContextId::const_new::<1>(),
                                entry_outcome: g1,
                                run_salt: None,
                                causes: Vec::new(),
                            },
                        ),
                        |_, _| Ok::<(), ()>(()),
                    )
                {
                    prop_assert_eq!(
                        validate_accepted_report_metadata(&non_worker_fact, &digest_only),
                        Err(InvalidRecordReason::MetadataOnNonWorkerFact)
                    );
                }
                // Cursor job mismatch.
                prop_assert_eq!(
                    validate_accepted_report_metadata(
                        &succ_no_exp,
                        &AcceptedReportMetadata {
                            job_report_cursor: Some((j2, JobReportCursor::INITIAL)),
                            ..AcceptedReportMetadata::default()
                        },
                    ),
                    Err(InvalidRecordReason::CursorJobMismatch)
                );
                // JobSucceeded checks: outcome mismatch, expansion presence mismatch,
                // resolved_pattern without expansion, resolved_pattern contradicting identity, and valid PatternRef.
                prop_assert_eq!(
                    validate_accepted_report_metadata(
                        &succ_no_exp,
                        &AcceptedReportMetadata {
                            succeeded_outcome: Some(g2),
                            ..AcceptedReportMetadata::default()
                        },
                    ),
                    Err(InvalidRecordReason::OutcomeMismatch)
                );
                prop_assert_eq!(
                    validate_accepted_report_metadata(
                        &succ_no_exp,
                        &AcceptedReportMetadata {
                            expansion_identity: Some(ExpansionProposalIdentity::Inline),
                            ..AcceptedReportMetadata::default()
                        },
                    ),
                    Err(InvalidRecordReason::ExpansionPresenceMismatch)
                );
                prop_assert_eq!(
                    validate_accepted_report_metadata(
                        &succ_no_exp,
                        &AcceptedReportMetadata {
                            resolved_pattern: Some((pat_a.clone(), v1)),
                            ..AcceptedReportMetadata::default()
                        },
                    ),
                    Err(InvalidRecordReason::ResolvedPatternWithoutExpansion)
                );
                prop_assert_eq!(
                    validate_accepted_report_metadata(
                        &succ_exp,
                        &AcceptedReportMetadata {
                            expansion_identity: Some(ExpansionProposalIdentity::Inline),
                            resolved_pattern: Some((pat_a.clone(), v1)),
                            ..AcceptedReportMetadata::default()
                        },
                    ),
                    Err(InvalidRecordReason::ResolvedPatternContradictsIdentity)
                );
                prop_assert_eq!(
                    validate_accepted_report_metadata(
                        &succ_exp,
                        &AcceptedReportMetadata {
                            expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
                                id: pat_a.clone(),
                                version: Some(v1),
                            }),
                            resolved_pattern: Some((pat_a.clone(), v2)),
                            ..AcceptedReportMetadata::default()
                        },
                    ),
                    Err(InvalidRecordReason::ResolvedPatternContradictsIdentity)
                );
                prop_assert_eq!(
                    validate_accepted_report_metadata(
                        &succ_exp,
                        &AcceptedReportMetadata {
                            expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
                                id: pat_b,
                                version: None,
                            }),
                            resolved_pattern: Some((pat_a.clone(), v1)),
                            ..AcceptedReportMetadata::default()
                        },
                    ),
                    Err(InvalidRecordReason::ResolvedPatternContradictsIdentity)
                );
                prop_assert_eq!(
                    validate_accepted_report_metadata(
                        &succ_exp,
                        &AcceptedReportMetadata {
                            expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
                                id: pat_a.clone(),
                                version: None,
                            }),
                            resolved_pattern: Some((pat_a.clone(), v1)),
                            succeeded_outcome: Some(g1),
                            ..AcceptedReportMetadata::default()
                        },
                    ),
                    Ok(())
                );
                prop_assert_eq!(
                    validate_accepted_report_metadata(
                        &succ_exp,
                        &AcceptedReportMetadata {
                            resolved_pattern: Some((pat_a.clone(), v1)),
                            ..AcceptedReportMetadata::default()
                        },
                    ),
                    Ok(())
                );

                // JobFailed(ValidationRejected) metadata rules.
                let mut log2 = symbiote_event_log::EventLog::<Fact>::new();
                if let Ok(vid) = EventId::try_new(2, 20)
                    && let Ok(val_ev) = log2.admit(
                        Proposal::<Fact, ()>::new(
                            vid,
                            Fact::JobFailed {
                                job: j1,
                                reason: symbiote_kernel::FailureKind::ValidationRejected,
                                causes: Vec::new(),
                            },
                        ),
                        |_, _| Ok::<(), ()>(()),
                    )
                {
                    prop_assert_eq!(
                        validate_accepted_report_metadata(
                            &val_ev,
                            &AcceptedReportMetadata {
                                expansion_identity: Some(ExpansionProposalIdentity::None),
                                ..AcceptedReportMetadata::default()
                            },
                        ),
                        Err(InvalidRecordReason::UnpairedValidationRejectedMetadata)
                    );
                    prop_assert_eq!(
                        validate_accepted_report_metadata(
                            &val_ev,
                            &AcceptedReportMetadata {
                                resolved_pattern: Some((pat_a.clone(), v1)),
                                ..AcceptedReportMetadata::default()
                            },
                        ),
                        Err(InvalidRecordReason::ResolvedPatternWithoutExpansion)
                    );
                    prop_assert_eq!(
                        validate_accepted_report_metadata(
                            &val_ev,
                            &AcceptedReportMetadata {
                                expansion_identity: Some(ExpansionProposalIdentity::Inline),
                                succeeded_outcome: Some(g1),
                                resolved_pattern: Some((pat_a.clone(), v1)),
                                ..AcceptedReportMetadata::default()
                            },
                        ),
                        Err(InvalidRecordReason::ResolvedPatternContradictsIdentity)
                    );
                    prop_assert_eq!(
                        validate_accepted_report_metadata(
                            &val_ev,
                            &AcceptedReportMetadata {
                                expansion_identity: Some(ExpansionProposalIdentity::None),
                                succeeded_outcome: Some(g1),
                                ..AcceptedReportMetadata::default()
                            },
                        ),
                        Ok(())
                    );
                }

                // Other worker fact (JobRunning) forbids expansion/resolved/outcome metadata.
                let mut log3 = symbiote_event_log::EventLog::<Fact>::new();
                if let Ok(rid) = EventId::try_new(2, 30)
                    && let Ok(run_ev) = log3.admit(
                        Proposal::<Fact, ()>::new(rid, Fact::JobRunning { job: j1, causes: Vec::new() }),
                        |_, _| Ok::<(), ()>(()),
                    )
                {
                    for bad in [
                        AcceptedReportMetadata {
                            expansion_identity: Some(ExpansionProposalIdentity::None),
                            ..AcceptedReportMetadata::default()
                        },
                        AcceptedReportMetadata {
                            resolved_pattern: Some((pat_a, v1)),
                            ..AcceptedReportMetadata::default()
                        },
                        AcceptedReportMetadata {
                            succeeded_outcome: Some(g1),
                            ..AcceptedReportMetadata::default()
                        },
                    ] {
                        prop_assert_eq!(
                            validate_accepted_report_metadata(&run_ev, &bad),
                            Err(InvalidRecordReason::SuccessMetadataOnOtherFact)
                        );
                    }
                    prop_assert_eq!(validate_accepted_report_metadata(&run_ev, &digest_only), Ok(()));
                    // InMemoryEventLogStore validates metadata, causal admission, and rejected cursors.
                    let mut mem = InMemoryEventLogStore::new();
                    let bad_meta_on_run = AcceptedReportMetadata {
                        expansion_identity: Some(ExpansionProposalIdentity::None),
                        ..AcceptedReportMetadata::default()
                    };
                    prop_assert_eq!(
                        mem.persist_accepted_with_metadata(&run_ev, &bad_meta_on_run),
                        Err(StoreError::InvalidRecord(InvalidRecordReason::SuccessMetadataOnOtherFact))
                    );
                    if let Ok(bad_rej_id) = EventId::try_new(1, 99) {
                        prop_assert_eq!(
                            mem.persist_rejected_with_cursor(
                                bad_rej_id,
                                "bad",
                                Some((j1, JobReportCursor::INITIAL)),
                            ),
                            Err(StoreError::InvalidRecord(
                                InvalidRecordReason::RejectedCursorRequiresWorkerProducer
                            ))
                        );
                    }
                    // Missing cause on InMemoryEventLogStore exercises admit()? error propagation.
                    let mut src_log = symbiote_event_log::EventLog::<Fact>::new();
                    if let Ok(c0_id) = EventId::try_new(1, 1)
                        && let Ok(c1_id) = EventId::try_new(1, 2)
                        && src_log
                            .admit(
                                Proposal::<Fact, ()>::new(
                                    c0_id,
                                    Fact::JobRunning { job: j1, causes: Vec::new() },
                                ),
                                |_, _| Ok::<(), ()>(()),
                            )
                            .is_ok()
                        && let Ok(c1_ev) = src_log.admit(
                            Proposal::<Fact, ()>::new(
                                c1_id,
                                Fact::JobRunning { job: j1, causes: vec![c0_id] },
                            ),
                            |_, _| Ok::<(), ()>(()),
                        )
                    {
                        prop_assert!(matches!(
                            mem.persist_accepted(&c1_ev),
                            Err(StoreError::CausalViolation(_))
                        ));
                    }
                    // Verify total mapping of EventLog Refusal variants into StoreCausalRefusalKind.
                    let dummy_id = EventId::try_new(1, 1);
                    if let Ok(did) = dummy_id {
                        let mappings = [
                            (
                                symbiote_event_log::Refusal::<core::convert::Infallible>::RepeatedAcceptedId(did),
                                StoreCausalRefusalKind::RepeatedAcceptedId,
                            ),
                            (
                                symbiote_event_log::Refusal::<core::convert::Infallible>::RepeatedRejectedId(did),
                                StoreCausalRefusalKind::RepeatedRejectedId,
                            ),
                            (
                                symbiote_event_log::Refusal::<core::convert::Infallible>::MissingCause(did),
                                StoreCausalRefusalKind::MissingCause,
                            ),
                            (
                                symbiote_event_log::Refusal::<core::convert::Infallible>::NonMonotonicProducerCause {
                                    proposed: did,
                                    cause: did,
                                },
                                StoreCausalRefusalKind::NonMonotonicProducerCause,
                            ),
                            (
                                symbiote_event_log::Refusal::<core::convert::Infallible>::CapacityExceeded,
                                StoreCausalRefusalKind::CapacityExceeded,
                            ),
                        ];
                        for (refusal, expected) in mappings {
                            prop_assert_eq!(crate::event_store::causal_refusal_kind(&refusal), expected);
                        }
                    }
                }
            }
        }
    }
}
