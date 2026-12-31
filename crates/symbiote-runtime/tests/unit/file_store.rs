#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use std::fs::{self, File};
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_context::{Context, ContextId, ContextStore};
use symbiote_event_log::{Accepted, EventId, Proposal};
use symbiote_kernel::{
    CapabilityId, Command, ExecutionState, Fact, JobId, ROOT_SCOPE_ID, SessionId,
};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};

use super::{
    CONTEXT_LOG_FILE_NAME, CONTEXTS_FILE_NAME, DurableContextStore, EVENT_LOG_FILE_NAME,
    EventLogReplayLimits, FileContextLog, FileEventLogStore, LockedFile, SessionPersistence,
    encode_context_snapshot, encode_jsonl_line, load_context_store, load_context_store_with_limit,
    parse_context_log_reader, parse_event_log_reader, resolve_context_target, save_context_store,
    sync_dir, write_sync_and_rename, write_temp_and_rename,
};
use crate::domain::{
    CorruptLogReason, InvalidRecordReason, LogTailHealth, PersistedArtifactKind,
    StoreCapacityResource, StoreCausalRefusalKind, StoreErrorKind, StoreIdentityTarget,
    StoreIoErrorKind, StoreIoOp, StoreKind, StorePathError, StoreRollbackPhase,
};
use crate::event_ledger::EventLedger;
use crate::event_store::{
    ContextStoreSink, EventLogSnapshot, EventLogStore, StoreCausalViolation,
    StoreContextIntegrityError, StoreError,
};
use crate::report_cursors::ReportCursors;

const fn io_err(op: StoreIoOp, kind: StoreIoErrorKind) -> StoreError {
    StoreError::Io { op, kind }
}

fn map_io(op: StoreIoOp) -> impl Fn(io::Error) -> StoreError {
    move |err| StoreError::Io { op, kind: StoreIoErrorKind::from_io_error_kind(err.kind()) }
}

static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_TEMP_DIR_ATTEMPTS: usize = 64;

struct TempSessionDir {
    owned_parent: PathBuf,
    session_path: PathBuf,
}

impl TempSessionDir {
    fn new(label: &str) -> io::Result<Self> {
        Self::create_in(&std::env::temp_dir(), label, &TEMP_DIR_COUNTER, MAX_TEMP_DIR_ATTEMPTS)
    }

    fn create_in(
        base: &Path,
        label: &str,
        counter: &AtomicU64,
        max_attempts: usize,
    ) -> io::Result<Self> {
        let pid = std::process::id();
        for _ in 0..max_attempts {
            let seq = counter.fetch_add(1, Ordering::Relaxed);
            let owned_parent = base.join(format!("symbiote-runtime-{label}-{pid}-{seq}"));
            match fs::create_dir(&owned_parent) {
                Ok(()) => {
                    let session_path = owned_parent.join("session");
                    return Ok(Self { owned_parent, session_path });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "failed to create exclusive temp session dir under `{}` after {max_attempts} attempts",
                base.display()
            ),
        ))
    }

    fn path(&self) -> &Path {
        &self.session_path
    }

    fn parent_path(&self) -> &Path {
        &self.owned_parent
    }
}

impl Drop for TempSessionDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.owned_parent));
    }
}

fn sample_two_accepted() -> Option<(Accepted<Fact>, Accepted<Fact>)> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let t1 = TransitionId::const_new::<1>();
    let tr = Transition::try_atomic(
        t1,
        vec![InputPort::dependency(p1, None)],
        vec![p2],
        CapabilityId::const_new::<1>(),
    )
    .ok()?;
    let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
    let workflow = WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()?;
    let e1 = EventId::try_new(1, 1).ok()?;
    let e2 = EventId::try_new(1, 2).ok()?;
    let mut state = ExecutionState::new();
    let a1 = state
        .apply(Proposal::new(
            e1,
            Command::StartSession {
                session: SessionId::const_new::<1>(),
                workflow,
                initial_context_id: ContextId::const_new::<1>(),
                entry_outcome: GuardTag::const_new::<1>(),
                run_salt: None,
            },
        ))
        .ok()?;
    let a2 = state
        .apply(Proposal::new(
            e2,
            Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job: JobId::const_new::<1>(),
                transition: t1,
                selected_indices: vec![0],
            },
        ))
        .ok()?;
    Some((a1, a2))
}

fn sample_worker_succeeded(
    seq: u64,
    job: JobId,
    outcome: GuardTag,
    with_expansion: bool,
) -> Option<Accepted<Fact>> {
    let wf = symbiote_atlas::sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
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

const fn test_limits(line_bytes: usize) -> EventLogReplayLimits {
    EventLogReplayLimits {
        line_bytes,
        rejected_events: symbiote_event_log::EventCapacity::const_new::<1024>(),
        rejected_reason_bytes: 64 * 1024,
        report_cursor_records: crate::MAX_REPORT_CURSOR_RECORDS,
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct FailingSerialize;

impl symbiote_context::ContextItemBytes for FailingSerialize {
    fn context_item_bytes(&self) -> usize {
        1
    }

    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        sink(&[0u8]);
    }
}

impl serde::Serialize for FailingSerialize {
    fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom("cannot serialize"))
    }
}

struct FailingReader;

impl std::io::Read for FailingReader {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("simulated read failure"))
    }
}

mod file_event_log_store {
    use super::*;

    mod event_log_store {
        use std::collections::BTreeMap;

        use symbiote_atlas::{PatternId, PatternVersion};
        use symbiote_kernel::JobId;
        use symbiote_petri::GuardTag;

        use super::*;
        use crate::{
            AcceptedReportMetadata, ExpansionProposalIdentity, JobReportCursor, JobReportSeq,
            WorkerReportDigest,
        };

        mod persist_accepted_with_metadata {
            use super::*;

            #[test]
            fn persists_report_identity_atomically_across_reopen() {
                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("event-metadata-roundtrip").ok()?;
                    let (ev1, _) = sample_two_accepted()?;
                    let j1 = JobId::const_new::<1>();
                    let ev2 = sample_worker_succeeded(1, j1, GuardTag::const_new::<1>(), true)?;
                    let pid = PatternId::try_new("pat/a".to_owned()).ok()?;
                    let c2 = JobReportCursor::Next(JobReportSeq::const_new::<2>());
                    let meta = AcceptedReportMetadata {
                        report_digest: Some(WorkerReportDigest::from_parts(11, 22)),
                        expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
                            id: pid.clone(),
                            version: Some(PatternVersion::const_new::<3>()),
                        }),
                        resolved_pattern: Some((pid, PatternVersion::const_new::<3>())),
                        succeeded_outcome: Some(GuardTag::const_new::<1>()),
                        job_report_cursor: Some((j1, c2)),
                    };
                    {
                        let mut store = FileEventLogStore::open(dir.path()).ok()?;
                        assert_eq!(store.persist_accepted(&ev1), Ok(()));
                        assert_eq!(store.persist_accepted_with_metadata(&ev2, &meta), Ok(()));
                        assert_eq!(store.accepted_report_metadata(ev1.id()), None);
                        assert_eq!(store.accepted_report_metadata(ev2.id()), Some(meta.clone()));
                        assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, c2)]));
                    }
                    let reopened = FileEventLogStore::open(dir.path()).ok()?;
                    assert_eq!(reopened.accepted_report_metadata(ev1.id()), None);
                    assert_eq!(reopened.accepted_report_metadata(ev2.id()), Some(meta));
                    assert_eq!(reopened.job_report_cursors(), BTreeMap::from([(j1, c2)]));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_mismatched_metadata_on_persist_and_replay() {
                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("event-metadata-invalid").ok()?;
                    let (ev1, _) = sample_two_accepted()?;
                    let j1 = JobId::const_new::<1>();
                    let j2 = JobId::const_new::<2>();
                    let ev_worker =
                        sample_worker_succeeded(1, j1, GuardTag::const_new::<1>(), false)?;
                    let mut store = FileEventLogStore::open(dir.path()).ok()?;

                    // Non-worker event with non-empty metadata fails closed.
                    let non_worker_meta = AcceptedReportMetadata {
                        report_digest: Some(WorkerReportDigest::from_u128(1)),
                        ..AcceptedReportMetadata::default()
                    };
                    assert!(matches!(
                        store.persist_accepted_with_metadata(&ev1, &non_worker_meta),
                        Err(StoreError::InvalidRecord(_))
                    ));

                    // Wrong job cursor fails closed.
                    let wrong_job_meta = AcceptedReportMetadata {
                        job_report_cursor: Some((j2, JobReportCursor::INITIAL)),
                        ..AcceptedReportMetadata::default()
                    };
                    assert!(matches!(
                        store.persist_accepted_with_metadata(&ev_worker, &wrong_job_meta),
                        Err(StoreError::InvalidRecord(_))
                    ));

                    // Mismatched expansion identity fails closed.
                    let wrong_exp_meta = AcceptedReportMetadata {
                        expansion_identity: Some(ExpansionProposalIdentity::Inline),
                        ..AcceptedReportMetadata::default()
                    };
                    assert!(matches!(
                        store.persist_accepted_with_metadata(&ev_worker, &wrong_exp_meta),
                        Err(StoreError::InvalidRecord(_))
                    ));
                    assert_eq!(store.accepted(), []);
                    drop(store);

                    // Crafted corrupt replay line with metadata on non-worker producer fails closed.
                    let corrupt_dir = TempSessionDir::new("event-metadata-replay-invalid").ok()?;
                    fs::create_dir_all(corrupt_dir.path()).ok()?;
                    let bad_line = encode_jsonl_line(
                        &super::super::super::super::EventLogLineRef::Accepted {
                            format_version: crate::FormatVersion::CURRENT,
                            event: &ev1,
                            report_digest: Some(WorkerReportDigest::from_u128(7).into()),
                            expansion_identity: None,
                            resolved_pattern: None,
                            succeeded_outcome: None,
                            job_report_cursor: None,
                        },
                        4096,
                    )
                    .ok()?;
                    fs::write(corrupt_dir.path().join(EVENT_LOG_FILE_NAME), bad_line).ok()?;
                    assert_eq!(
                        FileEventLogStore::open(corrupt_dir.path()).err(),
                        Some(StoreError::CorruptLog {
                            artifact: PersistedArtifactKind::EventLog,
                            reason: CorruptLogReason::InvalidMetadata,
                            line: Some(1),
                        })
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod accepted_report_metadata {
            use super::*;

            #[test]
            fn returns_none_for_missing_and_exact_persisted_metadata_after_reopen() {
                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("event-metadata-lookup").ok()?;
                    let j1 = JobId::const_new::<1>();
                    let ev1 = sample_worker_succeeded(1, j1, GuardTag::const_new::<2>(), true)?;
                    let meta = AcceptedReportMetadata {
                        report_digest: Some(WorkerReportDigest::from_u128(0xdead_beef)),
                        expansion_identity: Some(ExpansionProposalIdentity::Inline),
                        resolved_pattern: None,
                        succeeded_outcome: Some(GuardTag::const_new::<2>()),
                        job_report_cursor: None,
                    };
                    {
                        let mut store = FileEventLogStore::open(dir.path()).ok()?;
                        assert_eq!(store.accepted_report_metadata(ev1.id()), None);
                        assert_eq!(store.persist_accepted_with_metadata(&ev1, &meta), Ok(()));
                    }
                    let reopened = FileEventLogStore::open(dir.path()).ok()?;
                    assert_eq!(reopened.accepted_report_metadata(ev1.id()), Some(meta));
                    assert_eq!(
                        reopened.accepted_report_metadata(EventId::try_new(9, 9).ok()?),
                        None
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod persist_rejected_with_cursor {
            use super::*;

            #[test]
            fn persists_rejected_cursor_atomically_across_reopen() {
                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("event-rejected-cursor").ok()?;
                    let j1 = JobId::const_new::<1>();
                    let c2 = JobReportCursor::Next(JobReportSeq::const_new::<2>());
                    let c4 = JobReportCursor::Next(JobReportSeq::const_new::<4>());
                    let rej = EventId::try_new(2, 1).ok()?;
                    let non_worker = EventId::try_new(1, 1).ok()?;
                    {
                        let mut store = FileEventLogStore::open(dir.path()).ok()?;
                        // Non-worker producer with rejected cursor fails closed.
                        assert!(matches!(
                            store.persist_rejected_with_cursor(non_worker, "bad", Some((j1, c2))),
                            Err(StoreError::InvalidRecord(_))
                        ));
                        assert_eq!(
                            store.persist_rejected_with_cursor(rej, "stale", Some((j1, c2))),
                            Ok(())
                        );
                        // Duplicate rejected ID with higher cursor still persists cursor advancement.
                        assert_eq!(
                            store.persist_rejected_with_cursor(rej, "stale", Some((j1, c4))),
                            Ok(())
                        );
                        assert_eq!(store.job_report_cursors(), BTreeMap::from([(j1, c4)]));
                    }
                    let reopened = FileEventLogStore::open(dir.path()).ok()?;
                    assert_eq!(reopened.job_report_cursors(), BTreeMap::from([(j1, c4)]));

                    // Tampered rejected line with non-worker producer and job_report_cursor fails replay.
                    let tampered_dir =
                        TempSessionDir::new("event-rejected-cursor-tampered").ok()?;
                    fs::create_dir_all(tampered_dir.path()).ok()?;
                    let bad_line = crate::file_store::encode_jsonl_line(
                        &crate::file_store::EventLogLineRef::Rejected {
                            format_version: crate::FormatVersion::CURRENT,
                            id: non_worker,
                            reason: "tampered",
                            job_report_cursor: Some((j1, c2)),
                        },
                        1024,
                    )
                    .ok()?;
                    fs::write(tampered_dir.path().join("event_log.jsonl"), &bad_line).ok()?;
                    assert_eq!(
                        FileEventLogStore::open(tampered_dir.path()).err(),
                        Some(StoreError::CorruptLog {
                            artifact: PersistedArtifactKind::EventLog,
                            reason: CorruptLogReason::InvalidMetadata,
                            line: Some(1),
                        })
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod persist_job_report_cursor {
            use super::*;

            #[test]
            fn persists_standalone_cursor_and_exhausted_monotonically_across_reopen() {
                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("event-standalone-cursor").ok()?;
                    let j1 = JobId::const_new::<1>();
                    let j2 = JobId::const_new::<2>();
                    let c3 = JobReportCursor::Next(JobReportSeq::const_new::<3>());
                    let c5 = JobReportCursor::Next(JobReportSeq::const_new::<5>());
                    {
                        let mut store = FileEventLogStore::open(dir.path()).ok()?;
                        assert_eq!(store.persist_job_report_cursor(j1, c5), Ok(()));
                        // Non-advancing cursor is an idempotent no-op.
                        assert_eq!(store.persist_job_report_cursor(j1, c3), Ok(()));
                        // Sequence exhaustion persists and dominates finite cursors.
                        assert_eq!(
                            store.persist_job_report_cursor(j2, JobReportCursor::Exhausted),
                            Ok(())
                        );
                        assert_eq!(store.persist_job_report_cursor(j2, c5), Ok(()));
                        assert_eq!(
                            store.job_report_cursors(),
                            BTreeMap::from([(j1, c5), (j2, JobReportCursor::Exhausted)])
                        );
                    }
                    let reopened = FileEventLogStore::open(dir.path()).ok()?;
                    assert_eq!(
                        reopened.job_report_cursors(),
                        BTreeMap::from([(j1, c5), (j2, JobReportCursor::Exhausted)])
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn a_cursor_that_cannot_be_written_moves_nothing() {
                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("cursor-unwritten").ok()?;
                    let mut store = FileEventLogStore::open(dir.path()).ok()?;
                    let job = JobId::const_new::<1>();
                    let first = JobReportCursor::Next(JobReportSeq::INITIAL);
                    assert_eq!(store.persist_job_report_cursor(job, first), Ok(()));
                    let path = dir.path().join(EVENT_LOG_FILE_NAME);
                    store.log.replace_file(LockedFile::unchecked(File::open(&path).ok()?));
                    let before = store.report_cursors.clone();

                    let moved = store.persist_job_report_cursor(job, JobReportCursor::Exhausted);
                    assert!(moved.is_err());
                    assert_eq!(store.report_cursors, before);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn enforces_standalone_cursor_record_limit_on_persist_and_replay() {
                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("event-cursor-cap").ok()?;
                    let j1 = JobId::const_new::<1>();
                    let c2 = JobReportCursor::Next(JobReportSeq::const_new::<2>());
                    let c3 = JobReportCursor::Next(JobReportSeq::const_new::<3>());
                    let c4 = JobReportCursor::Next(JobReportSeq::const_new::<4>());
                    {
                        let mut store = FileEventLogStore::open(dir.path()).ok()?;
                        store.report_cursors = ReportCursors::with_max_records(2);
                        assert_eq!(store.persist_job_report_cursor(j1, c2), Ok(()));
                        assert_eq!(store.persist_job_report_cursor(j1, c3), Ok(()));
                        // Idempotent non-advancing call does not consume budget.
                        assert_eq!(store.persist_job_report_cursor(j1, c2), Ok(()));
                        assert_eq!(
                            store.persist_job_report_cursor(j1, c4),
                            Err(StoreError::CapacityExceeded {
                                resource: StoreCapacityResource::ReportCursorRecords,
                                limit: 2,
                            })
                        );
                    }
                    // Replay fails closed when ReportCursor records exceed replay cap.
                    let raw = fs::read(dir.path().join(EVENT_LOG_FILE_NAME)).ok()?;
                    assert_eq!(
                        parse_event_log_reader(
                            Cursor::new(raw),
                            Path::new("event_log.jsonl"),
                            EventLogReplayLimits {
                                line_bytes: 1024,
                                rejected_events: symbiote_event_log::EventCapacity::const_new::<16>(
                                ),
                                rejected_reason_bytes: 1024,
                                report_cursor_records: 1,
                            },
                        )
                        .err(),
                        Some(StoreError::CapacityExceeded {
                            resource: StoreCapacityResource::ReportCursorRecords,
                            limit: 1,
                        })
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn fails_closed_when_poisoned_or_exceeding_max_line_bytes() {
                use super::super::super::super::locking::LockedFile;

                let checked = (|| -> Option<()> {
                    let base = TempSessionDir::new("event-cursor-edges").ok()?;
                    let poison_dir = base.path().join("poison-event");
                    let mut ev_store = FileEventLogStore::open(&poison_dir).ok()?;
                    let ro_ev = File::open(poison_dir.join(EVENT_LOG_FILE_NAME)).ok()?;
                    ev_store.log.replace_file(LockedFile::unchecked(ro_ev));
                    assert!(
                        ev_store
                            .log
                            .append_by(4, |f| {
                                crate::sync_probe::write_and_sync_file(f, b"fail")
                            })
                            .is_err()
                    );
                    assert!(ev_store.is_poisoned());
                    assert!(
                        ev_store
                            .persist_job_report_cursor(
                                JobId::const_new::<1>(),
                                JobReportCursor::Next(JobReportSeq::const_new::<2>()),
                            )
                            .is_err()
                    );

                    let tiny_dir = base.path().join("tiny-cursor");
                    let mut tiny_ev = FileEventLogStore::open(&tiny_dir).ok()?;
                    tiny_ev.max_line_bytes = 8;
                    assert!(matches!(
                        tiny_ev.persist_job_report_cursor(
                            JobId::const_new::<1>(),
                            JobReportCursor::Next(JobReportSeq::const_new::<2>()),
                        ),
                        Err(StoreError::RecordTooLarge { limit: 8, .. })
                    ));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod job_report_cursors {
            use super::*;

            #[test]
            fn merges_accepted_rejected_and_standalone_cursors_across_reopen() {
                let checked = (|| -> Option<()> {
                    let dir = TempSessionDir::new("event-merged-cursors").ok()?;
                    let j1 = JobId::const_new::<1>();
                    let j2 = JobId::const_new::<2>();
                    let ev1 = sample_worker_succeeded(1, j1, GuardTag::const_new::<1>(), false)?;
                    let rej = EventId::try_new(2, 2).ok()?;
                    let c2 = JobReportCursor::Next(JobReportSeq::const_new::<2>());
                    let c3 = JobReportCursor::Next(JobReportSeq::const_new::<3>());
                    let c6 = JobReportCursor::Next(JobReportSeq::const_new::<6>());
                    {
                        let mut store = FileEventLogStore::open(dir.path()).ok()?;
                        assert!(store.job_report_cursors().is_empty());
                        let meta = AcceptedReportMetadata {
                            job_report_cursor: Some((j1, c2)),
                            ..AcceptedReportMetadata::default()
                        };
                        assert_eq!(store.persist_accepted_with_metadata(&ev1, &meta), Ok(()));
                        assert_eq!(
                            store.persist_rejected_with_cursor(rej, "refused", Some((j1, c3))),
                            Ok(())
                        );
                        assert_eq!(store.persist_job_report_cursor(j2, c6), Ok(()));
                    }
                    let reopened = FileEventLogStore::open(dir.path()).ok()?;
                    assert_eq!(reopened.job_report_cursors(), BTreeMap::from([(j1, c3), (j2, c6)]));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod persist_rejected {
            use super::super::super::super::wire::{LineChainTip, encode_rejected_line_bounded};
            use super::*;

            #[test]
            fn handles_empty_reason_overflow_and_multibyte_utf8_truncation_boundary() {
                let checked = EventId::try_new(1, 1).ok().map(|id| {
                    assert!(matches!(
                        encode_rejected_line_bounded(id, "", None, LineChainTip::GENESIS, 10),
                        Err(StoreError::RecordTooLarge { limit: 10, .. })
                    ));

                    let (_, empty_line) =
                        encode_rejected_line_bounded(id, "", None, LineChainTip::GENESIS, 1024)
                            .ok()
                            .map_or_default(|(r, l)| (r, l.into_bytes()));
                    let tight_limit = empty_line.len() + 2;
                    let res = encode_rejected_line_bounded(
                        id,
                        "🦀🦀🦀",
                        None,
                        LineChainTip::GENESIS,
                        tight_limit,
                    );
                    assert!(matches!(res, Ok((ref reason, _)) if reason.is_empty()));
                });
                assert_eq!(checked, Some(()));
            }
        }
    }

    mod open {
        use std::io::Write as _;

        use super::*;

        #[test]
        fn opens_replays_truncates_torn_tail_and_rejects_lock_contention() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("event-open-isolated").ok()?;
                assert_eq!(
                    FileEventLogStore::open("").err(),
                    Some(StoreError::InvalidPath(StorePathError::EmptyPath))
                );

                let blocker = TempSessionDir::new("event-open-dir-blocker").ok()?;
                fs::create_dir_all(blocker.path().join(EVENT_LOG_FILE_NAME)).ok()?;
                assert!(matches!(
                    FileEventLogStore::open(blocker.path()),
                    Err(StoreError::Io { .. } | StoreError::InvalidPath(_))
                ));

                let (ev1, _) = sample_two_accepted()?;
                let mut store = FileEventLogStore::open(dir.path()).ok()?;
                assert_eq!(FileEventLogStore::open(dir.path()).err(), Some(StoreError::LockHeld));
                assert_eq!(store.persist_accepted(&ev1), Ok(()));
                let log_path = store.path().to_path_buf();
                drop(store);

                let clean_bytes = fs::read(&log_path).ok()?;
                let mut f = fs::OpenOptions::new().append(true).open(&log_path).ok()?;
                f.write_all(b"{\"kind\":\"accepted\",\"torn").ok()?;
                drop(f);
                assert!(fs::read(&log_path).ok()?.len() > clean_bytes.len());

                let reopened = FileEventLogStore::open(dir.path()).ok()?;
                assert_eq!(reopened.accepted(), &[ev1]);
                drop(reopened);
                assert_eq!(fs::read(&log_path).ok()?, clean_bytes);

                let corrupt_dir = TempSessionDir::new("event-open-corrupt").ok()?;
                fs::create_dir_all(corrupt_dir.path()).ok()?;
                fs::write(corrupt_dir.path().join(EVENT_LOG_FILE_NAME), b"{corrupt\n").ok()?;
                assert_eq!(
                    FileEventLogStore::open(corrupt_dir.path()).err(),
                    Some(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::EventLog,
                        reason: CorruptLogReason::MalformedJson,
                        line: Some(1),
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn detects_unlinked_inode_before_lock_and_never_writes_to_unlinked_file() {
            use std::io::Read as _;

            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("unlinked-inode-race").ok()?;
                fs::create_dir_all(dir.path()).ok()?;
                let path = dir.path().join(EVENT_LOG_FILE_NAME);
                let (ev1, _) = sample_two_accepted()?;

                // Writer A creates and locks event_log.jsonl; Writer B opens it before
                // locking; Writer A unlinks it during rollback and drops its lock.
                // Writer B detects the unlinked inode, publishes a fresh linked file,
                // and never writes to Writer A's unreachable unlinked inode.
                let mut writer_a = Some(LockedFile::create_new_locked(&path).ok()?);
                let mut unlinked_probe = File::open(&path).ok()?;
                let mut hook_ran = false;
                let locked_b = LockedFile::open_or_create_locked_with_hooks(
                    &path,
                    || {
                        if !hook_ran {
                            hook_ran = true;
                            drop(fs::remove_file(&path));
                            drop(writer_a.take());
                        }
                    },
                    |_| {},
                )
                .ok()?;
                assert!(hook_ran);
                let mut store_b = FileEventLogStore::from_locked_replayed(
                    dir.path().to_path_buf(),
                    path,
                    locked_b,
                    super::super::super::ReplayedLog::empty(),
                );
                assert_eq!(store_b.persist_accepted(&ev1), Ok(()));
                drop(store_b);

                let mut unlinked_bytes = Vec::new();
                unlinked_probe.read_to_end(&mut unlinked_bytes).ok()?;
                assert_eq!(unlinked_bytes, Vec::<u8>::new());

                let recovered = FileEventLogStore::open(dir.path()).ok()?;
                assert_eq!(recovered.accepted(), &[ev1]);
                drop(recovered);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn fails_closed_when_inode_replaced_or_metadata_check_errors() {
            use std::io::Write as _;

            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("replaced-inode-race").ok()?;
                fs::create_dir_all(dir.path()).ok()?;

                let replaced_path = dir.path().join("replaced.jsonl");
                let mut holder_a = Some(LockedFile::create_new_locked(&replaced_path).ok()?);
                let mut holder_c: Option<LockedFile> = None;
                let mut swapped = false;
                let res_replaced =
                    LockedFile::try_open_existing_locked_with_hook(&replaced_path, || {
                        if !swapped {
                            swapped = true;
                            drop(fs::remove_file(&replaced_path));
                            drop(holder_a.take());
                            holder_c = LockedFile::create_new_locked(&replaced_path).ok();
                        }
                    });
                assert!(swapped);
                assert_eq!(res_replaced.err(), Some(StoreError::LockHeld));
                drop(holder_c);

                let churn_path = dir.path().join("churn.jsonl");
                fs::write(&churn_path, b"").ok()?;
                let res_churn = LockedFile::try_open_existing_locked_with_hook(&churn_path, || {
                    drop(fs::remove_file(&churn_path));
                    if let Ok(mut f) = File::create(&churn_path) {
                        drop(f.write_all(b""));
                    }
                });
                assert_eq!(
                    res_churn.err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile))
                );

                let existing_meta = fs::metadata(&churn_path).ok()?;
                assert_eq!(
                    super::super::super::locked_file_identity_check(
                        Err(io::Error::other("fd stat fail")),
                        Ok(existing_meta),
                        &churn_path,
                    ),
                    Err(StoreError::Io {
                        op: StoreIoOp::InspectFile,
                        kind: StoreIoErrorKind::Other
                    })
                );
                let existing_meta2 = fs::metadata(&churn_path).ok()?;
                assert_eq!(
                    super::super::super::locked_file_identity_check(
                        Ok(existing_meta2),
                        Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
                        &churn_path,
                    ),
                    Err(StoreError::Io {
                        op: StoreIoOp::InspectFile,
                        kind: StoreIoErrorKind::PermissionDenied,
                    })
                );

                let probe_path = dir.path().join("verify_helper.jsonl");
                assert_eq!(
                    super::super::super::remove_owned_locked_file_for_check(
                        Ok(super::super::super::PathIdentityCheck::Missing),
                        &probe_path,
                        &mut super::super::super::remove_path,
                    ),
                    Ok(false)
                );
                let check_err = StoreError::Io {
                    op: StoreIoOp::InspectFile,
                    kind: StoreIoErrorKind::Interrupted,
                };
                assert_eq!(
                    super::super::super::remove_owned_locked_file_for_check(
                        Err(check_err),
                        &probe_path,
                        &mut super::super::super::remove_path,
                    ),
                    Err(check_err)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn finalize_published_locked_file_recovers_on_metadata_errors() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("finalize-pub-meta-err").ok()?;
                fs::create_dir_all(dir.path()).ok()?;
                let probe_anchor = super::super::super::DirAnchor::open(dir.path()).ok()?;
                let mut probe_rm = super::super::super::remove_path;
                let mut probe_sync = super::super::super::DirAnchor::sync_all;
                let probe_path = dir.path().join("verify_helper.jsonl");
                let probe_locked = LockedFile::create_new_locked(&probe_path).ok()?;
                let stat_err = StoreError::Io {
                    op: StoreIoOp::InspectFile,
                    kind: StoreIoErrorKind::Interrupted,
                };
                assert_eq!(
                    super::super::super::finalize_published_locked_file_with(
                        &probe_anchor,
                        dir.path(),
                        probe_locked,
                        Ok(super::super::super::PathIdentityCheck::Matches),
                        Err(stat_err),
                        &probe_path,
                        &mut probe_rm,
                        &mut probe_sync,
                    )
                    .err(),
                    Some(stat_err)
                );
                assert!(!probe_path.exists());

                let probe_dir_path = dir.path().join("verify_dir_helper.jsonl");
                let probe_dir_locked = LockedFile::create_new_locked(&probe_dir_path).ok()?;
                let dir_stat_err = StoreError::Io {
                    op: StoreIoOp::InspectDirectory,
                    kind: StoreIoErrorKind::TimedOut,
                };
                assert_eq!(
                    super::super::super::finalize_published_locked_file_with(
                        &probe_anchor,
                        dir.path(),
                        probe_dir_locked,
                        Err(dir_stat_err),
                        Ok(super::super::super::PathIdentityCheck::Matches),
                        &probe_dir_path,
                        &mut probe_rm,
                        &mut probe_sync,
                    )
                    .err(),
                    Some(dir_stat_err)
                );
                assert!(!probe_dir_path.exists());

                let probe_fail_path = dir.path().join("verify_cleanup_fail.jsonl");
                let probe_fail_locked = LockedFile::create_new_locked(&probe_fail_path).ok()?;
                assert_eq!(
                    super::super::super::finalize_published_locked_file_with(
                        &probe_anchor,
                        dir.path(),
                        probe_fail_locked,
                        Ok(super::super::super::PathIdentityCheck::Matches),
                        Err(stat_err),
                        &probe_fail_path,
                        &mut |_: &Path| Err(io::Error::other("rollback unlink denied")),
                        &mut probe_sync,
                    )
                    .err(),
                    Some(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::LogRollback,
                    })
                );
                assert!(probe_fail_path.is_file());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn pre_and_post_link_metadata_errors_clean_up_temp_files() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("pre-post-meta-err").ok()?;
                fs::create_dir_all(dir.path()).ok()?;
                let probe_anchor = super::super::super::DirAnchor::open(dir.path()).ok()?;
                let mut probe_rm = super::super::super::remove_path;

                // Pre-link and post-link metadata errors clean up owned temp files cleanly.
                let pre_tmp_path = dir.path().join("pre_meta_tmp.jsonl");
                let pre_tmp_file = File::create(&pre_tmp_path).ok()?;
                let pre_dir_err = StoreError::Io {
                    op: StoreIoOp::InspectDirectory,
                    kind: StoreIoErrorKind::Interrupted,
                };
                assert_eq!(
                    super::super::super::verify_temp_locked_file_with_recovery(
                        &probe_anchor,
                        dir.path(),
                        &pre_tmp_file,
                        Err(pre_dir_err),
                        Ok(super::super::super::PathIdentityCheck::Matches),
                        &pre_tmp_path,
                        &mut probe_rm,
                    ),
                    Err(pre_dir_err)
                );
                assert!(!pre_tmp_path.exists());

                let pre_tmp_fail_path = dir.path().join("pre_meta_fail_tmp.jsonl");
                let pre_tmp_fail_file = File::create(&pre_tmp_fail_path).ok()?;
                let pre_file_err =
                    StoreError::Io { op: StoreIoOp::InspectFile, kind: StoreIoErrorKind::TimedOut };
                assert_eq!(
                    super::super::super::verify_temp_locked_file_with_recovery(
                        &probe_anchor,
                        dir.path(),
                        &pre_tmp_fail_file,
                        Ok(super::super::super::PathIdentityCheck::Matches),
                        Err(pre_file_err),
                        &pre_tmp_fail_path,
                        &mut |_: &Path| Err(io::Error::other("pre unlink denied")),
                    ),
                    Err(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::TempFileCleanup,
                    })
                );
                assert!(pre_tmp_fail_path.is_file());
                probe_anchor.arm_lock_error();
                assert_eq!(
                    super::super::super::verify_temp_locked_file_with_recovery(
                        &probe_anchor,
                        dir.path(),
                        &pre_tmp_fail_file,
                        Ok(super::super::super::PathIdentityCheck::Matches),
                        Ok(super::super::super::PathIdentityCheck::Matches),
                        &pre_tmp_fail_path,
                        &mut probe_rm,
                    ),
                    Err(StoreError::Io {
                        op: StoreIoOp::LockDirectory,
                        kind: StoreIoErrorKind::Other,
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn post_link_metadata_errors_clean_up_temp_files() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("post-link-meta-err").ok()?;
                fs::create_dir_all(dir.path()).ok()?;
                let probe_anchor = super::super::super::DirAnchor::open(dir.path()).ok()?;
                let mut probe_rm = super::super::super::remove_path;

                // Post-link temp removal metadata error cleans up owned temp file and reports error.
                let post_tmp_path = dir.path().join("post_meta_tmp.jsonl");
                let post_tmp_file = File::create(&post_tmp_path).ok()?;
                let post_dir_err = StoreError::Io {
                    op: StoreIoOp::InspectDirectory,
                    kind: StoreIoErrorKind::Interrupted,
                };
                assert_eq!(
                    super::super::super::remove_temp_after_link_with_checks(
                        &probe_anchor,
                        dir.path(),
                        &post_tmp_file,
                        Err(post_dir_err),
                        Ok(super::super::super::PathIdentityCheck::Matches),
                        &post_tmp_path,
                        &mut probe_rm,
                    ),
                    Err(post_dir_err)
                );
                assert!(!post_tmp_path.exists());

                let post_tmp_fail_path = dir.path().join("post_meta_fail_tmp.jsonl");
                let post_tmp_fail_file = File::create(&post_tmp_fail_path).ok()?;
                let post_file_err =
                    StoreError::Io { op: StoreIoOp::InspectFile, kind: StoreIoErrorKind::TimedOut };
                assert_eq!(
                    super::super::super::remove_temp_after_link_with_checks(
                        &probe_anchor,
                        dir.path(),
                        &post_tmp_fail_file,
                        Ok(super::super::super::PathIdentityCheck::Matches),
                        Err(post_file_err),
                        &post_tmp_fail_path,
                        &mut |_: &Path| Err(io::Error::other("post unlink denied")),
                    ),
                    Err(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::TempFileCleanup,
                    })
                );
                assert!(post_tmp_fail_path.is_file());
                assert_eq!(
                    super::super::super::remove_temp_after_link_with_checks(
                        &probe_anchor,
                        dir.path(),
                        &post_tmp_fail_file,
                        Ok(super::super::super::PathIdentityCheck::Mismatch),
                        Ok(super::super::super::PathIdentityCheck::Matches),
                        &post_tmp_fail_path,
                        &mut probe_rm,
                    ),
                    Err(StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory))
                );
                assert!(post_tmp_fail_path.is_file());
                probe_anchor.arm_lock_error();
                assert_eq!(
                    super::super::super::remove_temp_after_link_with_checks(
                        &probe_anchor,
                        dir.path(),
                        &post_tmp_fail_file,
                        Ok(super::super::super::PathIdentityCheck::Matches),
                        Ok(super::super::super::PathIdentityCheck::Matches),
                        &post_tmp_fail_path,
                        &mut probe_rm,
                    ),
                    Err(StoreError::Io {
                        op: StoreIoOp::LockDirectory,
                        kind: StoreIoErrorKind::Other,
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn open_or_create_locked_rejects_parent_swap_with_existing_log() {
            let checked = (|| -> Option<()> {
                // Pass 54 P1 #3 sibling counterexample: when the replacement directory ALSO
                // has an existing event_log.jsonl, open_or_create_locked MUST NOT treat it
                // as clean AlreadyExists contention, delete the replacement temp file, or
                // reopen the other session's event log!
                let d3 = TempSessionDir::new("create-parent-swap-existing").ok()?;
                let swap_state2 = d3.parent_path().join("create-swap-state-2");
                let swap_old2 = d3.parent_path().join("create-swap-old-2");
                let swap_other2 = d3.parent_path().join("create-swap-other-2");
                fs::create_dir_all(&swap_state2).ok()?;
                fs::create_dir_all(&swap_other2).ok()?;
                let other_existing = b"{\"other\":\"existing\"}\n";
                fs::write(swap_other2.join(EVENT_LOG_FILE_NAME), other_existing).ok()?;
                let swap_target2 = swap_state2.join(EVENT_LOG_FILE_NAME);
                let mut captured_tmp_name2: Option<std::ffi::OsString> = None;
                let res_swap2 =
                    LockedFile::open_or_create_locked_with_hook(&swap_target2, |tmp_path| {
                        if let Some(name) = tmp_path.file_name() {
                            captured_tmp_name2 = Some(name.to_os_string());
                            drop(fs::write(swap_other2.join(name), b"other-tmp-2"));
                        }
                        drop(fs::rename(&swap_state2, &swap_old2));
                        drop(fs::rename(&swap_other2, &swap_state2));
                    });
                assert_eq!(
                    res_swap2.err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory))
                );
                assert_eq!(fs::read(&swap_target2).ok().as_deref(), Some(&other_existing[..]));
                let swap_tmp_name2 = captured_tmp_name2?;
                assert_eq!(
                    fs::read(swap_state2.join(&swap_tmp_name2)).ok().as_deref(),
                    Some(&b"other-tmp-2"[..])
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn open_retains_dir_anchor_for_sync_and_final_verification() {
            use std::io::Write as _;

            let checked = (|| -> Option<()> {
                // 1. Retained DirAnchor sync error fails closed cleanly.
                let dir_sync = TempSessionDir::new("ev-standalone-sync-err").ok()?;
                let sync_err = StoreError::Io {
                    op: StoreIoOp::SyncDirectory,
                    kind: StoreIoErrorKind::Interrupted,
                };
                assert_eq!(
                    FileEventLogStore::open_with_ops(
                        dir_sync.path(),
                        |_, _| Err(sync_err),
                        |_| {},
                    )
                    .err(),
                    Some(sync_err)
                );

                // 2. Replacing event_log.jsonl before torn-tail truncation fails closed without
                //    truncating the replacement file.
                let dir_torn = TempSessionDir::new("ev-standalone-torn-replace").ok()?;
                let log = FileEventLogStore::open(dir_torn.path()).ok()?;
                drop(log);
                let ev_path = dir_torn.path().join(EVENT_LOG_FILE_NAME);
                let mut f = fs::OpenOptions::new().append(true).open(&ev_path).ok()?;
                f.write_all(b"{\"kind\":\"rejected\",\"torn").ok()?;
                drop(f);
                let replacement = b"replacement-event-bytes";
                let res_torn = FileEventLogStore::open_with_ops(
                    dir_torn.path(),
                    super::super::super::DirAnchor::sync_all,
                    |canonical_dir| {
                        let p = canonical_dir.join(EVENT_LOG_FILE_NAME);
                        drop(fs::remove_file(&p));
                        drop(fs::write(&p, replacement));
                    },
                );
                assert_eq!(
                    res_torn.err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile))
                );
                assert_eq!(fs::read(&ev_path).ok().as_deref(), Some(&replacement[..]));

                // 3. Swapping the session directory before final return fails closed.
                let dir_swap = TempSessionDir::new("ev-standalone-final-swap").ok()?;
                let state = dir_swap.parent_path().join("ev-swap-state");
                let old = dir_swap.parent_path().join("ev-swap-old");
                let other = dir_swap.parent_path().join("ev-swap-other");
                fs::create_dir_all(&state).ok()?;
                fs::create_dir_all(&other).ok()?;
                let res_swap = FileEventLogStore::open_with_ops(
                    &state,
                    super::super::super::DirAnchor::sync_all,
                    |canonical_dir| {
                        drop(fs::rename(canonical_dir, &old));
                        drop(fs::rename(&other, canonical_dir));
                    },
                );
                assert_eq!(
                    res_swap.err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn create_new_locked_rejects_replaced_temp_inode_and_preserves_destination() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("publish-replaced-tmp").ok()?;
                fs::create_dir_all(dir.path()).ok()?;

                // 1. Pass 54 P1 #3: before_publish removes tmp_path and recreates a
                //    replacement file there. create_new_locked MUST fail closed BEFORE
                //    hard_link, leaving target absent and replacement temp bytes untouched!
                let target = dir.path().join("replaced_publish.jsonl");
                let replacement_bytes = b"{\"kind\":\"replacement\"}\n";
                let mut captured_tmp: Option<PathBuf> = None;
                let res = LockedFile::create_new_locked_with_hook(&target, |tmp_path| {
                    captured_tmp = Some(tmp_path.to_path_buf());
                    drop(fs::remove_file(tmp_path));
                    drop(fs::write(tmp_path, replacement_bytes));
                });
                assert_eq!(
                    res.err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::TempFile))
                );
                assert!(!target.exists());
                let replaced_tmp = captured_tmp?;
                assert_eq!(fs::read(&replaced_tmp).ok().as_deref(), Some(&replacement_bytes[..]));

                // 2. Post-link replacement (during temp unlink after hard_link) MUST fail
                //    closed on destination identity verification and preserve target untouched!
                let target_post = dir.path().join("replaced_post_link.jsonl");
                let res_post = LockedFile::create_new_locked_with_ops(
                    &target_post,
                    |_| {},
                    LockedFile::lock_ref,
                    |tmp_path: &Path| {
                        fs::remove_file(tmp_path)?;
                        fs::remove_file(&target_post)?;
                        fs::write(&target_post, replacement_bytes)
                    },
                );
                assert_eq!(
                    res_post.err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile))
                );
                assert_eq!(fs::read(&target_post).ok().as_deref(), Some(&replacement_bytes[..]));

                // A second writer can acquire the exclusive lock on the preserved destination.
                let second = File::open(&target_post).ok()?;
                assert!(second.try_lock().is_ok());
                drop(second.unlock());
                drop(second);

                // 3. If temp removal fails AND target was replaced after hard_link, rollback
                //    MUST refuse to unlink the replacement destination!
                let target_rb = dir.path().join("replaced_publish_rollback.jsonl");
                let res_rb = LockedFile::create_new_locked_with_ops(
                    &target_rb,
                    |_| {},
                    LockedFile::lock_ref,
                    |_: &Path| {
                        drop(fs::remove_file(&target_rb));
                        drop(fs::write(&target_rb, replacement_bytes));
                        Err(io::Error::other("tmp unlink failed"))
                    },
                );
                assert_eq!(
                    res_rb.err(),
                    Some(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::LogRollback,
                    })
                );
                assert_eq!(fs::read(&target_rb).ok().as_deref(), Some(&replacement_bytes[..]));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    #[test]
    fn opens_creates_persists_detects_duplicates_and_replays_across_reopen() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("event-log-roundtrip").ok()?;
            let (ev1, ev2) = sample_two_accepted()?;
            let rej_id = EventId::try_new(2, 1).ok()?;

            let mut store = FileEventLogStore::open(dir.path()).ok()?;
            assert_ne!(format!("{store:?}"), "");
            assert_eq!(store.dir(), dir.path());
            assert_eq!(store.path(), dir.path().join(EVENT_LOG_FILE_NAME));
            assert!(store.is_empty());
            assert_eq!(store.accepted(), []);
            assert_eq!(store.rejected_reasons(), []);
            assert_eq!(store.load_snapshot(), Ok(EventLogSnapshot::new()));

            // Persist accepted and rejected events, enforcing duplicate/disjoint rules.
            assert_eq!(store.persist_accepted(&ev1), Ok(()));
            assert!(!store.is_empty());
            assert_eq!(store.persist_accepted(&ev1), Err(StoreError::DuplicateEvent(ev1.id())));
            assert_eq!(
                store.persist_rejected(ev1.id(), "conflict"),
                Err(StoreError::DuplicateEvent(ev1.id()))
            );

            assert_eq!(store.persist_rejected(rej_id, "stale worker report"), Ok(()));
            // Idempotent duplicate rejection does not append a duplicate line.
            assert_eq!(store.persist_rejected(rej_id, "ignored duplicate"), Ok(()));
            assert_eq!(store.rejected_reasons(), &[(rej_id, "stale worker report".to_owned())]);

            assert_eq!(store.persist_accepted(&ev2), Ok(()));
            assert_eq!(store.accepted(), &[ev1.clone(), ev2.clone()]);

            let expected_snapshot = EventLogSnapshot {
                accepted: vec![ev1.clone(), ev2.clone()],
                rejected: vec![rej_id],
            };
            assert_eq!(store.load_snapshot(), Ok(expected_snapshot.clone()));
            drop(store);

            // Re-open fresh instance from disk and confirm exact snapshot parity.
            let mut reopened = FileEventLogStore::open(dir.path()).ok()?;
            assert_eq!(reopened.load_snapshot(), Ok(expected_snapshot));
            assert_eq!(reopened.accepted(), &[ev1, ev2]);
            assert_eq!(reopened.rejected_reasons(), &[(rej_id, "stale worker report".to_owned())]);

            // Rejecting an already-rejected ID on a separate store rejects subsequent accepted ID.
            let dir2 = TempSessionDir::new("event-log-rej-first").ok()?;
            let mut conflict_store = FileEventLogStore::open(dir2.path()).ok()?;
            let ev_conflict = sample_two_accepted()?.0;
            assert_eq!(conflict_store.persist_rejected(ev_conflict.id(), "rejected first"), Ok(()));
            assert!(!conflict_store.is_empty());
            assert_eq!(
                conflict_store.persist_accepted(&ev_conflict),
                Err(StoreError::DuplicateEvent(ev_conflict.id()))
            );
            // Reopened store retains the rejected-before-accepted conflict guard.
            assert_eq!(
                reopened.persist_accepted(&ev_conflict),
                Err(StoreError::DuplicateEvent(ev_conflict.id()))
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn rejects_missing_cause_child_without_writing() {
        let checked = (|| -> Option<()> {
            let (ev1, ev2) = sample_two_accepted()?;
            let dir = TempSessionDir::new("event-log-foreign-causal").ok()?;
            let mut store = FileEventLogStore::open(dir.path()).ok()?;

            assert_eq!(
                store.persist_accepted(&ev2),
                Err(StoreError::CausalViolation(StoreCausalViolation::InvalidCausalEvent {
                    id: ev2.id(),
                    kind: StoreCausalRefusalKind::MissingCause,
                }))
            );
            assert!(store.is_empty());
            assert_eq!(fs::metadata(store.path()).ok()?.len(), 0);

            assert_eq!(store.persist_accepted(&ev1), Ok(()));
            assert_eq!(store.persist_accepted(&ev2), Ok(()));
            drop(store);
            let reopened = FileEventLogStore::open(dir.path()).ok()?;
            assert_eq!(reopened.accepted(), &[ev1, ev2]);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    fn mint_root_and_child(
        root_id: EventId,
        child_id: EventId,
    ) -> Option<(Accepted<Fact>, Accepted<Fact>)> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let t1 = TransitionId::const_new::<1>();
        let wf = WorkflowNet::try_new(
            PetriNet::try_new(
                vec![p1, p2],
                vec![
                    Transition::try_atomic(
                        t1,
                        vec![InputPort::dependency(p1, None)],
                        vec![p2],
                        CapabilityId::const_new::<1>(),
                    )
                    .ok()?,
                ],
            )
            .ok()?,
            p1,
            p2,
            Vec::new(),
        )
        .ok()?;

        let mut state = ExecutionState::new();
        let root = state
            .apply(Proposal::new(
                root_id,
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: ContextId::const_new::<1>(),
                    entry_outcome: GuardTag::const_new::<1>(),
                    run_salt: None,
                },
            ))
            .ok()?;
        let child = state
            .apply(Proposal::new(
                child_id,
                Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: JobId::const_new::<1>(),
                    transition: t1,
                    selected_indices: vec![0],
                },
            ))
            .ok()?;
        Some((root, child))
    }

    #[test]
    fn rejects_depth_mismatch_and_non_monotonic_clock_without_writing() {
        let checked = (|| -> Option<()> {
            let (dest_root, dest_child) =
                mint_root_and_child(EventId::try_new(1, 5).ok()?, EventId::try_new(2, 1).ok()?)?;
            let (_, foreign_depth_child) =
                mint_root_and_child(EventId::try_new(2, 1).ok()?, EventId::try_new(2, 2).ok()?)?;
            let (_, foreign_clock_child) =
                mint_root_and_child(EventId::try_new(2, 1).ok()?, EventId::try_new(1, 4).ok()?)?;

            let dir = TempSessionDir::new("event-log-depth-clock").ok()?;
            let mut store = FileEventLogStore::open(dir.path()).ok()?;
            assert_eq!(store.persist_accepted(&dest_root), Ok(()));
            assert_eq!(store.persist_accepted(&dest_child), Ok(()));
            let committed_bytes = fs::metadata(store.path()).ok()?.len();

            assert!(matches!(
                store.persist_accepted(&foreign_depth_child),
                Err(StoreError::CausalViolation(StoreCausalViolation::CausalDepthMismatch { .. }))
            ));
            assert!(matches!(
                store.persist_accepted(&foreign_clock_child),
                Err(StoreError::CausalViolation(StoreCausalViolation::InvalidCausalEvent { .. }))
            ));
            assert_eq!(store.accepted(), &[dest_root.clone(), dest_child.clone()]);
            assert_eq!(fs::metadata(store.path()).ok()?.len(), committed_bytes);
            drop(store);

            let reopened = FileEventLogStore::open(dir.path()).ok()?;
            assert_eq!(reopened.accepted(), &[dest_root, dest_child]);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fails_closed_on_invalid_paths_and_io_errors() {
        let checked = (|| -> Option<()> {
            // Empty directory path fails closed.
            assert_eq!(
                FileEventLogStore::open("").err(),
                Some(StoreError::InvalidPath(StorePathError::EmptyPath))
            );

            // Non-directory session path fails closed.
            let file_as_dir = TempSessionDir::new("file-as-dir").ok()?;
            fs::create_dir_all(file_as_dir.path()).ok()?;
            let blocker = file_as_dir.path().join("not_a_dir");
            fs::write(&blocker, b"file").ok()?;
            assert!(matches!(FileEventLogStore::open(&blocker), Err(StoreError::Io { .. })));

            // Directory in place of event_log.jsonl fails open/read.
            let dir_as_log = TempSessionDir::new("dir-as-log").ok()?;
            fs::create_dir_all(dir_as_log.path().join(EVENT_LOG_FILE_NAME)).ok()?;
            assert!(matches!(
                FileEventLogStore::open(dir_as_log.path()),
                Err(StoreError::Io { .. })
            ));

            // Second concurrent writer on the same session directory fails closed on OS lock.
            let lock_dir = TempSessionDir::new("exclusive-lock").ok()?;
            let locked = FileEventLogStore::open(lock_dir.path()).ok()?;
            assert_eq!(FileEventLogStore::open(lock_dir.path()).err(), Some(StoreError::LockHeld));
            drop(locked);
            assert!(FileEventLogStore::open(lock_dir.path()).is_ok());

            // Containing directory sync succeeds on existing dir and fails closed on missing dir (Unix).
            assert_eq!(sync_dir(lock_dir.path()), Ok(()));
            #[cfg(unix)]
            assert_eq!(
                sync_dir(&lock_dir.path().join("nonexistent-subdir")),
                Err(io_err(StoreIoOp::SyncDirectory, StoreIoErrorKind::NotFound))
            );

            // Read error during replay fails closed.
            assert_eq!(
                parse_event_log_reader(
                    std::io::BufReader::new(FailingReader),
                    Path::new("event_log.jsonl"),
                    test_limits(1024),
                )
                .err(),
                Some(io_err(StoreIoOp::ReadFile, StoreIoErrorKind::Other))
            );

            // Encoder errors (failing Serialize + size cap).
            assert_eq!(
                encode_jsonl_line(&FailingSerialize, 1024),
                Err(StoreError::InvalidRecord(InvalidRecordReason::SerializationFailed))
            );
            assert_eq!(
                encode_jsonl_line(&"0123456789", 4),
                Err(StoreError::RecordTooLarge { actual: 13, limit: 4 })
            );

            let ro_dir = TempSessionDir::new("ro-append").ok()?;
            fs::create_dir_all(ro_dir.path()).ok()?;
            let ro_path = ro_dir.path().join(EVENT_LOG_FILE_NAME);
            fs::write(&ro_path, b"").ok()?;

            // Read-only event_log.jsonl fails open for append.
            let orig_perms = fs::metadata(&ro_path).ok()?.permissions();
            let mut perms = orig_perms.clone();
            perms.set_readonly(true);
            fs::set_permissions(&ro_path, perms).ok()?;
            let open_res = FileEventLogStore::open(ro_dir.path());
            fs::set_permissions(&ro_path, orig_perms).ok()?;
            assert!(matches!(open_res, Err(StoreError::Io { .. })));

            // Write/size failure leaves in-memory mirror unchanged and store healthy.
            let (ev1, ev2) = sample_two_accepted()?;
            let rej_id = EventId::try_new(2, 9).ok()?;
            let mut fail_store = FileEventLogStore::open(ro_dir.path()).ok()?;
            assert!(!fail_store.is_poisoned());
            fail_store.max_line_bytes = 8;
            let cap_err = fail_store.persist_rejected(rej_id, "too-long-for-cap");
            assert!(matches!(cap_err, Err(StoreError::RecordTooLarge { limit: 8, .. })));
            assert_eq!(fail_store.rejected_reasons(), []);
            assert!(!fail_store.is_poisoned());

            // Partial write followed by simulated sync failure rolls back torn bytes cleanly
            // so the store stays healthy and subsequent persist + reopen succeeds.
            fail_store.max_line_bytes = super::super::MAX_EVENT_LOG_LINE_BYTES;
            assert_eq!(fail_store.persist_accepted(&ev1), Ok(()));
            let len_after_ev1 = fs::metadata(&ro_path).ok()?.len();
            let partial_res = fail_store.log.append_by(16, |file| {
                use std::io::Write as _;
                file.write_all(b"{\"partial\":true")?;
                Err(std::io::Error::other("simulated sync_data failure"))
            });
            assert_eq!(partial_res, Err(io_err(StoreIoOp::WriteFile, StoreIoErrorKind::Other)));
            assert!(!fail_store.is_poisoned());
            assert_eq!(fs::metadata(&ro_path).ok()?.len(), len_after_ev1);
            assert_eq!(fail_store.persist_accepted(&ev2), Ok(()));
            drop(fail_store);
            assert_eq!(
                FileEventLogStore::open(ro_dir.path()).ok()?.accepted(),
                &[ev1.clone(), ev2]
            );

            assert_poisoned_event_log_store(&ev1, rej_id)?;
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    fn assert_poisoned_event_log_store(ev1: &Accepted<Fact>, rej_id: EventId) -> Option<()> {
        let poison_dir = TempSessionDir::new("poison-store").ok()?;
        let mut poison_store = FileEventLogStore::open(poison_dir.path()).ok()?;
        poison_store.log.replace_file(LockedFile::unchecked(
            File::open(poison_dir.path().join(EVENT_LOG_FILE_NAME)).ok()?,
        ));
        let poisoned = Err(StoreError::Poisoned(StoreKind::EventLog));
        assert_eq!(poison_store.persist_accepted(ev1), poisoned);
        assert!(poison_store.is_poisoned());
        assert_eq!(poison_store.accepted(), []);
        assert_eq!(poison_store.persist_accepted(ev1), poisoned);
        assert_eq!(poison_store.persist_rejected(rej_id, "after poison"), poisoned);
        let dummy = crate::file_store::encode_jsonl_line_chained(
            &"line",
            crate::file_store::LineChainTip::GENESIS,
            1024,
        )
        .ok()?;
        assert_eq!(poison_store.log.append_sealed(&dummy), poisoned);
        Some(())
    }

    #[test]
    fn every_failed_write_is_cut_back_to_the_same_durable_end() {
        let checked = (|| -> Option<()> {
            let (event, _) = sample_two_accepted()?;
            let dir = TempSessionDir::new("cut-back").ok()?;
            let mut store = FileEventLogStore::open(dir.path()).ok()?;
            assert_eq!(store.persist_accepted(&event), Ok(()));
            let path = dir.path().join(EVENT_LOG_FILE_NAME);
            let durable = fs::read(&path).ok()?;
            for _ in 0..2 {
                let failed = store.log.append_by(16, |file| {
                    use std::io::Write as _;
                    file.write_all(b"{\"partial\":true")?;
                    Err(std::io::Error::other("simulated sync_data failure"))
                });
                assert_eq!(failed, Err(io_err(StoreIoOp::WriteFile, StoreIoErrorKind::Other)));
                assert!(!store.is_poisoned());
                assert_eq!(fs::read(&path).ok()?, durable);
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn poisoned_event_log_store_refuses_already_stored_idempotent_requests() {
        let checked = (|| -> Option<()> {
            let (event, _) = sample_two_accepted()?;
            let rejected = EventId::try_new(2, 9).ok()?;
            let cursor = (JobId::const_new::<1>(), crate::JobReportCursor::Exhausted);
            let dir = TempSessionDir::new("poison-repeat").ok()?;
            let mut store = FileEventLogStore::open(dir.path()).ok()?;
            assert_eq!(store.persist_rejected(rejected, "refused"), Ok(()));
            assert_eq!(store.persist_job_report_cursor(cursor.0, cursor.1), Ok(()));

            let path = dir.path().join(EVENT_LOG_FILE_NAME);
            store.log.replace_file(LockedFile::unchecked(File::open(&path).ok()?));
            let poisoned = Err(StoreError::Poisoned(StoreKind::EventLog));
            assert_eq!(store.persist_accepted(&event), poisoned);
            assert!(store.is_poisoned());
            assert_eq!(store.persist_rejected(rejected, "refused"), poisoned);
            assert_eq!(store.persist_job_report_cursor(cursor.0, cursor.1), poisoned);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fails_closed_on_corrupt_truncated_duplicate_and_causal_mismatch_lines() {
        let checked = (|| -> Option<()> {
            let (ev1, ev2) = sample_two_accepted()?;
            let rej_id = EventId::try_new(2, 1).ok()?;

            // Corrupt JSON, unknown fields, truncated trailing line, and oversized line.
            let p = Path::new("event_log.jsonl");
            for (raw, cap) in [
                (&b"{not-json\n"[..], 1024),
                (
                    br#"{"kind":"rejected","id":{"producer":1,"seq":1},"reason":"x","extra":1}
"#,
                    1024,
                ),
                (br#"{"kind":"rejected","id":{"producer":1,"seq":1},"reason":"x"}"#, 1024),
                (
                    br#"{"kind":"rejected","id":{"producer":1,"seq":1},"reason":"too-long"}
"#,
                    16,
                ),
            ] {
                assert!(matches!(
                    parse_event_log_reader(Cursor::new(raw), p, test_limits(cap)),
                    Err(StoreError::CorruptLog { .. })
                ));
            }

            // Duplicate accepted ID, duplicate rejected ID, accepted-vs-rejected conflict.
            let enc_acc = |event: &Accepted<Fact>, tip: crate::file_store::LineChainTip| {
                crate::file_store::encode_jsonl_line_chained(
                    &super::super::EventLogLineRef::Accepted {
                        format_version: crate::FormatVersion::CURRENT,
                        event,
                        report_digest: None,
                        expansion_identity: None,
                        resolved_pattern: None,
                        succeeded_outcome: None,
                        job_report_cursor: None,
                    },
                    tip,
                    1024 * 1024,
                )
                .ok()
            };
            let enc_rej = |id: EventId, reason: &str, tip: crate::file_store::LineChainTip| {
                crate::file_store::encode_jsonl_line_chained(
                    &super::super::EventLogLineRef::Rejected {
                        format_version: crate::FormatVersion::CURRENT,
                        id,
                        reason,
                        job_report_cursor: None,
                    },
                    tip,
                    1024,
                )
                .ok()
            };
            let gen_tip = crate::file_store::LineChainTip::GENESIS;
            let ev1_first = enc_acc(&ev1, gen_tip)?;
            let ev1_dup_chained = enc_acc(&ev1, ev1_first.next_tip())?;
            let ev2_first = enc_acc(&ev2, gen_tip)?;
            let rej_first = enc_rej(rej_id, "bad", gen_tip)?;
            let rej_dup_chained = enc_rej(rej_id, "bad", rej_first.next_tip())?;
            let rej_ev1_after_ev1 = enc_rej(ev1.id(), "dup", ev1_first.next_tip())?;
            let rej_ev1_first = enc_rej(ev1.id(), "dup", gen_tip)?;
            let ev1_after_rej_ev1 = enc_acc(&ev1, rej_ev1_first.next_tip())?;
            let check_corrupt = |bytes: Vec<u8>, expected: CorruptLogReason| {
                let err = parse_event_log_reader(Cursor::new(bytes), p, test_limits(1024 * 1024));
                assert!(
                    matches!(err, Err(StoreError::CorruptLog { reason, .. }) if reason == expected)
                );
            };
            for (bytes, expected) in [
                (
                    [ev1_first.bytes(), ev1_first.bytes()].concat(),
                    CorruptLogReason::LineDigestMismatch,
                ),
                (
                    [ev1_first.bytes(), ev1_dup_chained.bytes()].concat(),
                    CorruptLogReason::DuplicateEventId,
                ),
                (
                    [rej_first.bytes(), rej_dup_chained.bytes()].concat(),
                    CorruptLogReason::DuplicateRejectedEventId,
                ),
                (
                    [ev1_first.bytes(), rej_ev1_after_ev1.bytes()].concat(),
                    CorruptLogReason::DuplicateRejectedEventId,
                ),
                (
                    [rej_ev1_first.bytes(), ev1_after_rej_ev1.bytes()].concat(),
                    CorruptLogReason::DuplicateEventId,
                ),
                (ev2_first.into_bytes(), CorruptLogReason::InvalidCausalEvent),
            ] {
                check_corrupt(bytes, expected);
            }

            // Tampered causal depth fails closed (raw V3 tamper -> LineDigestMismatch; resealed -> CausalDepthMismatch).
            assert_tampered_causal_depth_corrupt(ev1_first.into_bytes(), p)?;
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    fn assert_tampered_causal_depth_corrupt(ev1_bytes: Vec<u8>, path: &Path) -> Option<()> {
        let check = |bytes: Vec<u8>, expected: CorruptLogReason| {
            let err = parse_event_log_reader(Cursor::new(bytes), path, test_limits(1024 * 1024));
            assert!(
                matches!(err, Err(StoreError::CorruptLog { reason, .. }) if reason == expected)
            );
        };
        let ev1_str = String::from_utf8(ev1_bytes).ok()?;
        let tampered = ev1_str.replacen(r#""depth":0"#, r#""depth":1"#, 1);
        assert_ne!(tampered, ev1_str);
        check(tampered.as_bytes().to_vec(), CorruptLogReason::LineDigestMismatch);
        let resealed_prefix = &tampered[..tampered.find(",\"line_digest\":\"")?];
        let resealed_tip =
            crate::file_store::LineChainTip::GENESIS.advance(resealed_prefix.as_bytes());
        let resealed_hex = core::str::from_utf8(resealed_tip.as_bytes()).ok()?;
        check(
            format!("{resealed_prefix},\"line_digest\":\"sha256:{resealed_hex}\"}}\n").into_bytes(),
            CorruptLogReason::CausalDepthMismatch,
        );
        Some(())
    }

    #[test]
    fn fails_closed_when_rejected_count_or_reason_bytes_exceed_caps() {
        let checked = (|| -> Option<()> {
            let p = Path::new("event_log.jsonl");
            let r1 = EventId::try_new(2, 1).ok()?;
            let r2 = EventId::try_new(2, 2).ok()?;
            let first = crate::file_store::encode_jsonl_line_chained(
                &super::super::EventLogLineRef::Rejected {
                    format_version: crate::FormatVersion::CURRENT,
                    id: r1,
                    reason: "abcd",
                    job_report_cursor: None,
                },
                crate::file_store::LineChainTip::GENESIS,
                1024,
            )
            .ok()?;
            let second = crate::file_store::encode_jsonl_line_chained(
                &super::super::EventLogLineRef::Rejected {
                    format_version: crate::FormatVersion::CURRENT,
                    id: r2,
                    reason: "efgh",
                    job_report_cursor: None,
                },
                first.next_tip(),
                1024,
            )
            .ok()?;
            let mut two_lines = first.into_bytes();
            two_lines.extend_from_slice(second.bytes());

            // Replay fails closed when rejected record count exceeds max_rejected_events.
            assert_eq!(
                parse_event_log_reader(
                    Cursor::new(two_lines.clone()),
                    p,
                    EventLogReplayLimits {
                        line_bytes: 1024,
                        rejected_events: symbiote_event_log::EventCapacity::const_new::<1>(),
                        rejected_reason_bytes: 1024,
                        report_cursor_records: crate::MAX_REPORT_CURSOR_RECORDS,
                    },
                )
                .err(),
                Some(StoreError::CapacityExceeded {
                    resource: StoreCapacityResource::RejectedEvents,
                    limit: 1,
                })
            );

            // Replay fails closed when cumulative rejected reason bytes exceed cap.
            assert_eq!(
                parse_event_log_reader(
                    Cursor::new(two_lines),
                    p,
                    EventLogReplayLimits {
                        line_bytes: 1024,
                        rejected_events: symbiote_event_log::EventCapacity::const_new::<10>(),
                        rejected_reason_bytes: 6,
                        report_cursor_records: crate::MAX_REPORT_CURSOR_RECORDS,
                    },
                )
                .err(),
                Some(StoreError::CapacityExceeded {
                    resource: StoreCapacityResource::RejectedReasonBytes,
                    limit: 6,
                })
            );

            // Live persist_rejected enforces both caps before writing to disk.
            let dir = TempSessionDir::new("rejected-caps").ok()?;
            let mut store = FileEventLogStore::open(dir.path()).ok()?;
            store.events =
                EventLedger::with_limits(symbiote_event_log::EventCapacity::const_new::<1>(), 1024);
            assert_eq!(store.persist_rejected(r1, "abcd"), Ok(()));
            assert_eq!(
                store.persist_rejected(r2, "x"),
                Err(StoreError::CapacityExceeded {
                    resource: StoreCapacityResource::RejectedEvents,
                    limit: 1,
                })
            );
            assert_eq!(store.rejected_reasons().len(), 1);

            let bytes_dir = TempSessionDir::new("rejected-byte-cap").ok()?;
            let mut store = FileEventLogStore::open(bytes_dir.path()).ok()?;
            store.events =
                EventLedger::with_limits(symbiote_event_log::EventCapacity::const_new::<10>(), 6);
            assert_eq!(store.persist_rejected(r1, "abcd"), Ok(()));
            assert_eq!(
                store.persist_rejected(r2, "efgh"),
                Err(StoreError::CapacityExceeded {
                    resource: StoreCapacityResource::RejectedReasonBytes,
                    limit: 6,
                })
            );
            assert_eq!(store.rejected_reasons().len(), 1);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn enforces_json_nesting_depth_and_rejects_misspelled_fact_fields_on_reopen() {
        let checked = (|| -> Option<()> {
            // Deeply nested JSON values (past MAX_JSON_NESTING_DEPTH) fail before disk write.
            let mut deep = serde_json::Value::Null;
            for _ in 0..=super::super::MAX_JSON_NESTING_DEPTH {
                deep = serde_json::Value::Array(vec![deep]);
            }
            assert_eq!(
                encode_jsonl_line(&deep, 64 * 1024),
                Err(StoreError::InvalidRecord(InvalidRecordReason::JsonNestingDepthExceeded))
            );
            assert_eq!(
                encode_context_snapshot(&deep, 64 * 1024),
                Err(StoreError::InvalidRecord(InvalidRecordReason::JsonNestingDepthExceeded))
            );
            // Escaped braces inside strings do not count toward JSON container nesting depth.
            let escaped_braces = format!("\"\\{{{}}}\"", "[".repeat(120));
            assert!(encode_jsonl_line(&escaped_braces, 1024).is_ok());

            // MAX_COMPOSITE_DEPTH-deep WorkflowNet persists and reopens cleanly.
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let t1 = TransitionId::const_new::<1>();
            let mut wf = WorkflowNet::try_new(
                PetriNet::try_new(
                    vec![p1, p2],
                    vec![
                        Transition::try_atomic(
                            t1,
                            vec![InputPort::dependency(p1, None)],
                            vec![p2],
                            CapabilityId::const_new::<1>(),
                        )
                        .ok()?,
                    ],
                )
                .ok()?,
                p1,
                p2,
                Vec::new(),
            )
            .ok()?;
            for _ in 0..symbiote_petri::MAX_COMPOSITE_DEPTH {
                let tr = Transition::try_composite(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    wf,
                )
                .ok()?;
                wf = WorkflowNet::try_new(
                    PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?,
                    p1,
                    p2,
                    Vec::new(),
                )
                .ok()?;
            }
            let mut state = ExecutionState::new();
            let accepted = state
                .apply(Proposal::new(
                    EventId::try_new(1, 1).ok()?,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: ContextId::const_new::<1>(),
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                ))
                .ok()?;
            let deep_dir = TempSessionDir::new("max-composite-depth").ok()?;
            let mut store = FileEventLogStore::open(deep_dir.path()).ok()?;
            assert_eq!(store.persist_accepted(&accepted), Ok(()));
            drop(store);
            let reopened = FileEventLogStore::open(deep_dir.path()).ok()?;
            assert_eq!(reopened.accepted(), &[accepted]);
            drop(reopened);

            // Misspelling optional `proposed_expansion` in event_log.jsonl fails closed on reopen.
            let typo_dir = TempSessionDir::new("misspelled-fact-field").ok()?;
            fs::create_dir_all(typo_dir.path()).ok()?;
            fs::write(
                typo_dir.path().join(EVENT_LOG_FILE_NAME),
                concat!(
                    r#"{"kind":"accepted","event":{"id":{"producer":1,"seq":1},"payload":{"JobSucceeded":{"job":1,"outcome":1,"output_context_id":1,"proposed_expansoin":null,"causes":[]}},"depth":0}}"#,
                    "\n"
                ),
            )
            .ok()?;
            assert_eq!(
                FileEventLogStore::open(typo_dir.path()).err(),
                Some(StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::EventLog,
                    reason: CorruptLogReason::MalformedJson,
                    line: Some(1),
                })
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn releases_exclusive_lock_on_drop_even_with_duplicated_descriptor() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("event-log-dup-fd-unlock").ok()?;
            let store = FileEventLogStore::open(dir.path()).ok()?;
            let dup_fd = store.log.as_file().try_clone().ok()?;
            drop(store);
            let reopened = FileEventLogStore::open(dir.path());
            assert!(reopened.is_ok(), "reopen failed while dup fd lived: {reopened:?}");
            drop(reopened);
            drop(dup_fd);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn reopens_without_ewouldblock_under_concurrent_fork_spawns() {
        use std::process::{Command, Stdio};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::thread;

        struct StopOnDrop(Arc<AtomicBool>);

        impl Drop for StopOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("flock-fork-reopen").ok()?;
            let corrupt_dir = TempSessionDir::new("flock-fork-corrupt").ok()?;
            let spawn_dir = TempSessionDir::new("flock-fork-cwd").ok()?;
            fs::create_dir_all(dir.path()).ok()?;
            fs::create_dir_all(corrupt_dir.path()).ok()?;
            fs::create_dir_all(spawn_dir.path()).ok()?;

            let stop = Arc::new(AtomicBool::new(false));
            let worker_stop = Arc::clone(&stop);
            let worker_cwd = spawn_dir.path().to_path_buf();
            let spawner = thread::spawn(move || {
                while !worker_stop.load(Ordering::Acquire) {
                    let mut cmd = Command::new("/bin/sh");
                    let _ = cmd
                        .arg("-c")
                        .arg("exit 0")
                        .current_dir(&worker_cwd)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    drop(cmd.status());
                }
            });
            let stop_guard = StopOnDrop(stop);

            for _ in 0..200usize {
                assert_eq!(FileEventLogStore::open(dir.path()).map(|_| ()), Ok(()));
                assert_eq!(FileContextLog::<String>::open(dir.path()).map(|_| ()), Ok(()));
            }

            let corrupt_event_path = corrupt_dir.path().join(EVENT_LOG_FILE_NAME);
            let corrupt_ctx_path = corrupt_dir.path().join(CONTEXT_LOG_FILE_NAME);
            for _ in 0..32usize {
                fs::write(&corrupt_event_path, b"{corrupt\n").ok()?;
                fs::write(&corrupt_ctx_path, b"{corrupt\n").ok()?;
                assert_eq!(
                    FileEventLogStore::open(corrupt_dir.path()).err(),
                    Some(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::EventLog,
                        reason: CorruptLogReason::MalformedJson,
                        line: Some(1),
                    })
                );
                assert_eq!(
                    FileContextLog::<String>::open(corrupt_dir.path()).err(),
                    Some(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::ContextLog,
                        reason: CorruptLogReason::MalformedJson,
                        line: Some(1),
                    })
                );
                fs::write(&corrupt_event_path, b"").ok()?;
                fs::write(&corrupt_ctx_path, b"").ok()?;
                assert_eq!(FileEventLogStore::open(corrupt_dir.path()).map(|_| ()), Ok(()));
                assert_eq!(FileContextLog::<String>::open(corrupt_dir.path()).map(|_| ()), Ok(()));
            }

            drop(stop_guard);
            assert!(spawner.join().is_ok());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn persist_accepted_fails_closed_on_missing_cause_at_rejected_cap() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("event-log-rejected-cap-accepted").ok()?;
            let (_ev1, ev2_missing_cause) = sample_two_accepted()?;
            let rej_id = EventId::try_new(9, 1).ok()?;

            let mut store = FileEventLogStore::open(dir.path()).ok()?;
            let cap1 = symbiote_event_log::EventCapacity::const_new::<1>();
            store.events = EventLedger::with_limits(cap1, 1024);
            assert_eq!(store.persist_rejected(rej_id, "at cap"), Ok(()));

            let res = store.persist_accepted(&ev2_missing_cause);
            assert!(
                matches!(
                    res,
                    Err(StoreError::CausalViolation(
                        StoreCausalViolation::InvalidCausalEvent { .. }
                    ))
                ),
                "expected fail-closed CausalViolation error at rejected cap, got {res:?}"
            );
            assert_eq!(store.accepted(), []);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn parse_event_log_fail_closed_rejects_trailing_line_without_newline() {
        let truncated = b"{\"kind\":\"rejected\"}";
        let res = super::super::parse_event_log_reader_with_policy(
            std::io::Cursor::new(&truncated[..]),
            Path::new("event_log.jsonl"),
            super::super::EventLogReplayLimits {
                line_bytes: 1024,
                rejected_events: symbiote_event_log::EventCapacity::const_new::<16>(),
                rejected_reason_bytes: 1024,
                report_cursor_records: crate::MAX_REPORT_CURSOR_RECORDS,
            },
            super::super::TrailingLinePolicy::FailClosed,
        );
        assert_eq!(
            res.err(),
            Some(StoreError::CorruptLog {
                artifact: PersistedArtifactKind::EventLog,
                reason: CorruptLogReason::TruncatedLine,
                line: Some(1),
            })
        );
    }

    mod load_snapshot_readonly_with_health {
        use super::*;

        #[test]
        fn fails_closed_when_session_directory_does_not_exist() {
            let checked = (|| -> Option<()> {
                let base = TempSessionDir::new("event-ro-absent").ok()?;
                let absent = base.path().join("absent-dir");
                assert!(FileEventLogStore::load_snapshot_readonly_with_health(&absent).is_err());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn fails_closed_when_event_log_path_is_a_dangling_symlink() {
            let checked = (|| -> Option<()> {
                let base = TempSessionDir::new("event-ro-dangling").ok()?;
                fs::create_dir_all(base.path()).ok()?;
                std::os::unix::fs::symlink(
                    base.path().join("missing-target.jsonl"),
                    base.path().join("event_log.jsonl"),
                )
                .ok()?;
                assert!(matches!(
                    FileEventLogStore::load_snapshot_readonly_with_health(base.path()),
                    Err(StoreError::Io { op: StoreIoOp::OpenFile, .. })
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod load_snapshot_readonly_with_integrity {
        use super::*;
        use crate::{CorruptLogReason, LogDigestStatus, LogIntegrity, PersistedArtifactKind};

        fn assert_event_log_corrupt(
            dir: &std::path::Path,
            ev_path: &std::path::Path,
            contents: &str,
            reason: CorruptLogReason,
        ) -> Option<()> {
            fs::write(ev_path, contents).ok()?;
            assert_eq!(
                FileEventLogStore::load_snapshot_readonly_with_integrity(dir),
                Err(StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::EventLog,
                    reason,
                    line: Some(1),
                })
            );
            Some(())
        }

        #[test]
        fn classifies_v3_verified_legacy_unchecked_torn_tail_and_digest_failures() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("event-ro-integrity").ok()?;
                let mut store = FileEventLogStore::open(dir.path()).ok()?;
                assert_eq!(store.digest_status(), LogDigestStatus::Verified);
                let (ev1, _) = sample_two_accepted()?;
                store.persist_accepted(&ev1).ok()?;
                drop(store);

                let (snap, integrity) =
                    FileEventLogStore::load_snapshot_readonly_with_integrity(dir.path()).ok()?;
                assert_eq!(snap.accepted.len(), 1);
                assert_eq!(
                    integrity,
                    LogIntegrity {
                        tail_health: LogTailHealth::Clean,
                        digest_status: LogDigestStatus::Verified,
                    }
                );

                let ev_path = dir.path().join(EVENT_LOG_FILE_NAME);
                let orig = fs::read_to_string(&ev_path).ok()?;
                let check = |body: &str, expected: CorruptLogReason| {
                    assert_event_log_corrupt(dir.path(), &ev_path, body, expected)
                };
                let tampered_payload = orig.replace("\"session\":1", "\"session\":2");
                assert_ne!(tampered_payload, orig);
                check(&tampered_payload, CorruptLogReason::LineDigestMismatch)?;
                check(
                    &orig.replace("\"format_version\":3", "\"format_version\":2"),
                    CorruptLogReason::LineDigestMismatch,
                )?;
                let idx = orig.find(",\"line_digest\":\"")?;
                check(&format!("{}}}\n", &orig[..idx]), CorruptLogReason::LineDigestMissing)?;
                // Closing brace corrupted to `]` (same length): LHS of digest slot matches, RHS fails -> MalformedJson.
                if let Some(trimmed) = orig.strip_suffix("}\n") {
                    check(&format!("{trimmed}]\n"), CorruptLogReason::MalformedJson)?;
                }
                let legacy_prefix =
                    orig[..idx].replace("\"format_version\":3", "\"format_version\":2");
                let forged_tip =
                    crate::file_store::LineChainTip::GENESIS.advance(legacy_prefix.as_bytes());
                let forged_hex = core::str::from_utf8(forged_tip.as_bytes()).ok()?;
                check(
                    &format!("{legacy_prefix},\"line_digest\":\"sha256:{forged_hex}\"}}\n"),
                    CorruptLogReason::LineDigestMismatch,
                )?;

                // Future V4 line carrying an unrecognized 71-byte line_digest returns UnsupportedFormatVersion.
                let v4_prefix = orig[..idx].replace("\"format_version\":3", "\"format_version\":4");
                fs::write(
                    &ev_path,
                    format!("{v4_prefix},\"line_digest\":\"blake3:{forged_hex}\"}}\n"),
                )
                .ok()?;
                assert!(matches!(
                    FileEventLogStore::load_snapshot_readonly_with_integrity(dir.path()),
                    Err(StoreError::UnsupportedFormatVersion(err)) if err.found() == 4
                ));

                fs::write(&ev_path, format!("{legacy_prefix}}}\n")).ok()?;
                let (_, legacy_integrity) =
                    FileEventLogStore::load_snapshot_readonly_with_integrity(dir.path()).ok()?;
                assert_eq!(
                    legacy_integrity,
                    LogIntegrity {
                        tail_health: LogTailHealth::Clean,
                        digest_status: LogDigestStatus::LegacyUnchecked,
                    }
                );

                fs::write(&ev_path, format!("{orig}{{\"kind\":\"rejected\"")).ok()?;
                let (torn_snap, torn_integrity) =
                    FileEventLogStore::load_snapshot_readonly_with_integrity(dir.path()).ok()?;
                assert_eq!(torn_snap.accepted.len(), 1);
                assert_eq!(
                    torn_integrity,
                    LogIntegrity {
                        tail_health: LogTailHealth::TornTrailingLine,
                        digest_status: LogDigestStatus::Verified,
                    }
                );

                let absent = dir.path().join("absent");
                assert!(FileEventLogStore::load_snapshot_readonly_with_integrity(&absent).is_err());
                fs::remove_file(&ev_path).ok()?;
                assert_eq!(
                    FileEventLogStore::load_snapshot_readonly_with_integrity(dir.path()),
                    Err(StoreError::Io {
                        op: StoreIoOp::OpenFile,
                        kind: StoreIoErrorKind::NotFound,
                    })
                );
                fs::create_dir(&ev_path).ok()?;
                assert_eq!(
                    FileEventLogStore::load_snapshot_readonly_with_integrity(dir.path()),
                    Err(StoreError::InvalidPath(StorePathError::NotARegularFile))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod digest_status {
        use super::*;
        use crate::LogDigestStatus;

        #[test]
        fn line_chain_tip_advances_and_matches_across_reopen() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("event-chain-tip").ok()?;
                let mut store = FileEventLogStore::open(dir.path()).ok()?;
                let genesis = crate::file_store::LineChainTip::GENESIS;
                assert_eq!(store.log.chain_tip(), Ok(genesis));
                assert_ne!(format!("{genesis:?}"), "");
                let (ev1, ev2) = sample_two_accepted()?;
                store.persist_accepted(&ev1).ok()?;
                let tip1 = store.log.chain_tip().ok()?;
                assert_ne!(tip1, genesis);
                store.persist_accepted(&ev2).ok()?;
                let tip2 = store.log.chain_tip().ok()?;
                assert_ne!(tip2, tip1);
                drop(store);

                let reopened = FileEventLogStore::open(dir.path()).ok()?;
                assert_eq!(reopened.log.chain_tip(), Ok(tip2));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reports_verified_for_v3_and_legacy_unchecked_for_v2() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("event-digest-status").ok()?;
                let mut store = FileEventLogStore::open(dir.path()).ok()?;
                assert_eq!(store.digest_status(), LogDigestStatus::Verified);
                store.persist_rejected(EventId::try_new(2, 1).ok()?, "v3").ok()?;
                drop(store);

                let reopened_v3 = FileEventLogStore::open(dir.path()).ok()?;
                assert_eq!(reopened_v3.digest_status(), LogDigestStatus::Verified);
                drop(reopened_v3);

                fs::write(
                    dir.path().join(EVENT_LOG_FILE_NAME),
                    "{\"kind\":\"rejected\",\"format_version\":2,\"id\":{\"producer\":2,\"seq\":1},\"reason\":\"v2\"}\n",
                )
                .ok()?;
                let reopened_v2 = FileEventLogStore::open(dir.path()).ok()?;
                assert_eq!(reopened_v2.digest_status(), LogDigestStatus::LegacyUnchecked);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    #[test]
    fn locking_and_torn_tail_helpers_fail_closed_on_missing_stale_and_readonly_targets() {
        use super::super::locking::{
            CreateLockedError, LockedFile, collect_missing_dir_chain, ensure_dir_durable_with,
            hard_link_path, remove_path,
        };
        use super::super::platform::DirAnchor;
        use super::super::truncate_torn_log_tail;

        let checked = (|| -> Option<()> {
            let base = TempSessionDir::new("locking-edges").ok()?;
            fs::create_dir_all(base.path()).ok()?;

            // truncate_torn_log_tail fails on a read-only File handle.
            let ro_path = base.path().join("ro.jsonl");
            fs::write(&ro_path, b"partial").ok()?;
            let mut ro_file = File::open(&ro_path).ok()?;
            assert!(truncate_torn_log_tail(&mut ro_file, 0).is_err());

            // Single relative nonexistent component falls back to "." existing parent.
            let rel = PathBuf::from(format!("symbiote-nonexistent-rel-dir-{}", std::process::id()));
            let (missing, parent) = collect_missing_dir_chain(&rel);
            assert_eq!(missing, vec![rel]);
            assert_eq!(parent, PathBuf::from("."));

            // ensure_dir_durable_with propagates sync failure on newly created child dir.
            let child = base.path().join("sub");
            let child_sync_err = StoreError::Io {
                op: StoreIoOp::SyncDirectory,
                kind: StoreIoErrorKind::Interrupted,
            };
            let err = ensure_dir_durable_with(&child, |p| {
                if p == child {
                    return Err(child_sync_err);
                }
                Ok(())
            });
            assert_eq!(err, Err(child_sync_err));

            // Missing parent directory fails DirAnchor::open across locking entry points.
            let missing_dir = base.path().join("no-such-dir");
            let missing_file = missing_dir.join("event_log.jsonl");
            assert!(LockedFile::try_open_existing_locked_with_hook(&missing_file, || {}).is_err());
            assert!(
                LockedFile::create_new_locked_result_with_ops(
                    &missing_file,
                    |_| {},
                    LockedFile::lock_ref,
                    hard_link_path,
                    remove_path,
                )
                .is_err()
            );
            assert!(LockedFile::open_or_create_locked_with_hook(&missing_file, |_| {}).is_err());

            // Pre-open stale DirAnchor fails ensure_matches inside try_open_existing_locked_in_dir.
            let stale_dir = base.path().join("stale-dir");
            let stale_moved = base.path().join("stale-moved");
            fs::create_dir_all(&stale_dir).ok()?;
            let stale_anchor = DirAnchor::open(&stale_dir).ok()?;
            fs::rename(&stale_dir, &stale_moved).ok()?;
            fs::create_dir_all(&stale_dir).ok()?;
            assert!(
                LockedFile::try_open_existing_locked_in_dir_with_hook(
                    &stale_anchor,
                    &stale_dir,
                    &stale_dir.join("event_log.jsonl"),
                    &mut || {},
                )
                .is_err()
            );

            // Directory replaced during before_lock fails post-lock dir_anchor.ensure_matches.
            let raced_dir = base.path().join("raced-dir");
            let raced_moved = base.path().join("raced-moved");
            fs::create_dir_all(&raced_dir).ok()?;
            let raced_file = raced_dir.join("event_log.jsonl");
            fs::write(&raced_file, b"").ok()?;
            assert!(
                LockedFile::try_open_existing_locked_with_hook(&raced_file, || {
                    drop(fs::rename(&raced_dir, &raced_moved));
                    drop(fs::create_dir_all(&raced_dir));
                })
                .is_err()
            );

            // Directory replaced when hard_link returns AlreadyExists fails closed as Fatal.
            let link_dir = base.path().join("link-dir");
            let link_moved = base.path().join("link-moved");
            fs::create_dir_all(&link_dir).ok()?;
            let link_file = link_dir.join("event_log.jsonl");
            let link_err = LockedFile::create_new_locked_result_with_ops(
                &link_file,
                |_| {},
                LockedFile::lock_ref,
                |_src, _dst| {
                    drop(fs::rename(&link_dir, &link_moved));
                    drop(fs::create_dir_all(&link_dir));
                    Err(io::Error::new(io::ErrorKind::AlreadyExists, "raced"))
                },
                remove_path,
            );
            assert!(matches!(link_err, Err(CreateLockedError::Fatal(_))));

            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn readonly_directory_fails_closed_on_create_and_guarded_session_open() {
        use std::os::unix::fs::PermissionsExt as _;

        use super::super::locking::LockedFile;

        let checked = (|| -> Option<()> {
            let base = TempSessionDir::new("locking-ro-dir").ok()?;
            let ro_dir = base.path().join("readonly-dir");
            fs::create_dir_all(&ro_dir).ok()?;
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o500)).ok()?;
            let create_res = LockedFile::create_new_locked(&ro_dir.join("event_log.jsonl"));
            let pair_res = SessionPersistence::open_readonly(&ro_dir)
                .ok()?
                .open_session_logs_with_guard::<String, StoreError, _>(|_, _| Ok(()));
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o700)).ok()?;
            assert!(create_res.is_err());
            assert!(pair_res.is_err());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod save_context_store {
    use super::*;

    #[test]
    fn validates_encoding_before_creating_parent_directory_and_saves_valid_snapshots() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("save-ctx-preencode").ok()?;
            let never_dir = dir.path().join("never-created-dir");
            let never_path = never_dir.join(CONTEXTS_FILE_NAME);

            // Non-serializable snapshot fails before creating missing parent dir.
            let mut failing_store = ContextStore::<FailingSerialize>::new();
            let fail_ctx = Context::try_new(vec![FailingSerialize]).ok()?;
            let _ = failing_store.intern(fail_ctx).ok()?;
            assert!(matches!(
                save_context_store(&never_path, &failing_store),
                Err(StoreError::InvalidRecord(_))
            ));
            assert!(!never_dir.exists());

            // Oversized snapshot fails with RecordTooLarge before creating missing parent dir.
            let mut large_store = ContextStore::<String>::new();
            let ctx = Context::try_new(vec!["payload-exceeding-small-limit".to_owned()]).ok()?;
            let _ = large_store.intern(ctx).ok()?;
            assert!(matches!(
                super::super::save_context_store_with_limit(&never_path, &large_store, 16),
                Err(StoreError::RecordTooLarge { limit: 16, .. })
            ));
            assert!(!never_dir.exists());

            // Valid snapshot creates parent dir and round-trips cleanly.
            let valid_path = dir.path().join("created-dir").join(CONTEXTS_FILE_NAME);
            assert_eq!(save_context_store(&valid_path, &large_store), Ok(()));
            let loaded: ContextStore<String> = load_context_store(&valid_path).ok()?;
            assert_eq!(loaded, large_store);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod context_store_persistence {
    use super::*;

    #[test]
    fn saves_atomically_overwrites_cleanly_and_preserves_exact_ids_and_watermark() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("contexts-roundtrip").ok()?;
            let path = dir.path().join(CONTEXTS_FILE_NAME);
            // Missing snapshot loads cleanly as empty ContextStore.
            let missing: ContextStore<String> = load_context_store(&path).ok()?;
            assert!(missing.is_empty());

            // Empty store with custom start_id preserves its allocation watermark across save/load.
            let empty_custom = ContextStore::<String>::with_start_id(ContextId::const_new::<7>());
            assert_eq!(save_context_store(&path, &empty_custom), Ok(()));
            let mut loaded_custom: ContextStore<String> = load_context_store(&path).ok()?;
            assert!(loaded_custom.is_empty());
            assert_eq!(loaded_custom.next_id(), Some(ContextId::const_new::<7>()));
            let first_ctx = Context::try_new(vec!["first".to_owned()]).ok()?;
            assert_eq!(loaded_custom.intern(first_ctx), Ok(ContextId::const_new::<7>()));

            // Save and reload non-contiguous IDs.
            let c1 = Context::try_new(vec!["goal".to_owned()]).ok()?;
            let c2 = Context::try_new(vec!["goal".to_owned(), "plan".to_owned()]).ok()?;
            let id2 = ContextId::const_new::<2>();
            let id5 = ContextId::const_new::<5>();
            let original =
                ContextStore::from_entries(vec![(id2, c1.clone()), (id5, c2.clone())]).ok()?;
            assert_eq!(save_context_store(&path, &original), Ok(()));

            let mut loaded: ContextStore<String> = load_context_store(&path).ok()?;
            assert_eq!(loaded.entries(), vec![(id2, c1.clone()), (id5, c2)]);
            let c3 = Context::try_new(vec!["done".to_owned()]).ok()?;
            assert_eq!(loaded.intern(c3), Ok(ContextId::const_new::<6>()));

            // Overwriting replaces atomically with zero leftover temporary files.
            assert_eq!(save_context_store(&path, &loaded), Ok(()));
            let reloaded: ContextStore<String> = load_context_store(&path).ok()?;
            assert_eq!(reloaded.entries(), loaded.entries());
            let file_names: Vec<String> = fs::read_dir(dir.path())
                .ok()?
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect();
            assert_eq!(file_names, vec![CONTEXTS_FILE_NAME.to_owned()]);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fails_closed_on_invalid_paths_corrupt_truncated_duplicate_and_oversized_snapshots() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("contexts-errors").ok()?;
            fs::create_dir_all(dir.path()).ok()?;
            let empty_store = ContextStore::<String>::new();

            // Bare filename resolves parent directory to current directory.
            assert_eq!(
                resolve_context_target(Path::new(CONTEXTS_FILE_NAME)),
                Ok((Path::new("."), CONTEXTS_FILE_NAME))
            );

            // Invalid path with no file name and non-directory parent fail closed.
            assert_eq!(
                save_context_store("", &empty_store),
                Err(StoreError::InvalidPath(StorePathError::InvalidFileName))
            );
            let blocker = dir.path().join("blocker");
            fs::write(&blocker, b"x").ok()?;
            assert!(matches!(
                save_context_store(blocker.join(CONTEXTS_FILE_NAME), &empty_store),
                Err(StoreError::Io { .. })
            ));

            // Encoder errors: failing Serialize and byte limit.
            assert!(matches!(
                encode_context_snapshot(&FailingSerialize, 1024),
                Err(StoreError::InvalidRecord(_))
            ));
            assert!(matches!(
                encode_context_snapshot(&"0123456789", 4),
                Err(StoreError::RecordTooLarge { actual: 12, limit: 4 })
            ));

            // Temp creation failure (missing parent) and atomic rename failure (target is a dir).
            assert!(matches!(
                write_temp_and_rename(
                    &dir.path().join("missing-subdir").join("tmp"),
                    &dir.path().join("target.json"),
                    b"{}",
                ),
                Err(StoreError::Io { op: StoreIoOp::OpenFile, .. })
            ));
            // Write failure removes temporary file cleanly before returning error.
            let ro_tmp = dir.path().join("ro-write.tmp");
            fs::write(&ro_tmp, b"").ok()?;
            let ro_handle = File::open(&ro_tmp).ok()?;
            assert!(matches!(
                write_sync_and_rename(
                    ro_handle,
                    &ro_tmp,
                    &dir.path().join("never-created.json"),
                    b"{}",
                ),
                Err(StoreError::Io { op: StoreIoOp::WriteFile, .. })
            ));
            assert!(!ro_tmp.exists());

            let target_dir = dir.path().join("target-is-dir");
            fs::create_dir_all(&target_dir).ok()?;
            let tmp_path = dir.path().join("rename-src.tmp");
            assert!(matches!(
                write_temp_and_rename(&tmp_path, &target_dir, b"{}"),
                Err(StoreError::Io { op: StoreIoOp::RenameFile, .. })
            ));
            assert!(!tmp_path.exists());

            // Load errors: bad path (null byte), directory read error, byte cap, truncated, corrupt, unknown field, duplicate ID.
            assert!(matches!(
                load_context_store::<String>("bad\0path"),
                Err(StoreError::Io { op: StoreIoOp::OpenFile, .. })
            ));
            assert_eq!(
                load_context_store::<String>(&target_dir),
                Err(StoreError::InvalidPath(StorePathError::NotARegularFile))
            );

            let bad_file = dir.path().join("bad_contexts.json");
            for invalid in [
                &b""[..],
                br#"{"entries":["#,
                br#"{"next_id":1,"entries":[],"extra":true}"#,
                br#"{"next_id":2,"entries":[{"id":1,"context":["a"]},{"id":1,"context":["b"]}]}"#,
                br#"{"next_id":1,"entries":[{"id":1,"context":["a"]}]}"#,
            ] {
                fs::write(&bad_file, invalid).ok()?;
                assert!(matches!(
                    load_context_store::<String>(&bad_file),
                    Err(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::ContextSnapshot,
                        ..
                    })
                ));
            }

            fs::write(
                &bad_file,
                br#"{"next_id":2,"entries":[{"id":1,"context":["oversized-payload"]}]}"#,
            )
            .ok()?;
            assert_eq!(
                load_context_store_with_limit::<String>(&bad_file, 16),
                Err(StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::ContextSnapshot,
                    reason: CorruptLogReason::SnapshotTooLarge,
                    line: None,
                })
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn persists_100_sequential_4kib_steps_without_hitting_16_mib_wall() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("contexts-100-steps").ok()?;
            let path = dir.path().join(CONTEXTS_FILE_NAME);
            let mut store = ContextStore::<String>::new();
            let mut current = Context::<String>::empty();
            let chunk = "x".repeat(4096);
            for _ in 0..100 {
                current = current.extend(core::slice::from_ref(&chunk)).ok()?;
                let _ = store.intern(current.clone()).ok()?;
            }
            assert_eq!(store.len(), 100);
            assert_eq!(save_context_store(&path, &store), Ok(()));
            let manual_temp_id = crate::temp_id::ManualTempIdPort::new(
                dir.path(),
                core::num::NonZeroU32::MIN.saturating_add(98),
            )
            .with_initial_seq(5);
            assert_eq!(
                super::super::save_context_store_with_temp_id(&path, &store, &manual_temp_id),
                Ok(())
            );
            assert_eq!(manual_temp_id.peek_next_seq(), 6);
            let loaded: ContextStore<String> = load_context_store(&path).ok()?;
            assert_eq!(loaded.len(), 100);
            assert_eq!(loaded.next_id(), Some(ContextId::const_new::<101>()));
            assert_eq!(loaded.get(ContextId::const_new::<100>()), Some(&current));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn read_bounded_reader_propagates_read_io_errors() {
        struct FailingReader;
        impl io::Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("simulated snapshot read failure"))
            }
        }

        let res = crate::file_store::snapshot::read_bounded_reader(
            &mut FailingReader,
            64,
            Path::new("contexts.json"),
        );
        assert_eq!(
            res,
            Err(StoreError::Io { op: StoreIoOp::ReadFile, kind: StoreIoErrorKind::Other })
        );
    }
}

mod session_persistence {
    use super::*;

    #[test]
    fn manages_event_log_and_context_store_in_one_directory() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("session-bundle").ok()?;
            assert_eq!(
                SessionPersistence::open(""),
                Err(StoreError::InvalidPath(StorePathError::EmptyPath))
            );

            let bundle = SessionPersistence::open(dir.path()).ok()?;
            assert_eq!(bundle.clone(), bundle);
            assert_ne!(format!("{bundle:?}"), "");
            assert_eq!(bundle.dir(), dir.path());
            assert_eq!(bundle.event_log_path(), dir.path().join(EVENT_LOG_FILE_NAME));
            assert_eq!(bundle.contexts_path(), dir.path().join(CONTEXTS_FILE_NAME));
            assert_eq!(bundle.context_log_path(), dir.path().join(CONTEXT_LOG_FILE_NAME));

            let mut log = bundle.open_event_log().ok()?;
            let (ev1, _) = sample_two_accepted()?;
            assert_eq!(log.persist_accepted(&ev1), Ok(()));
            drop(log);

            let (mut ctx_log, mut streamed_contexts) = bundle.open_context_log::<String>().ok()?;
            let ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;
            let streamed_id = streamed_contexts
                .intern_with_persist(ctx.clone(), |id, c| ctx_log.persist_context(id, c))
                .ok()?
                .ok()?;
            assert_eq!(streamed_id, ContextId::const_new::<1>());
            drop(ctx_log);

            let mut contexts = ContextStore::<String>::new();
            assert_eq!(contexts.intern(ctx), Ok(ContextId::const_new::<1>()));
            assert_eq!(bundle.save_contexts(&contexts), Ok(()));

            let reopened = SessionPersistence::open(dir.path()).ok()?;
            let recovered_log = reopened.open_event_log().ok()?;
            let recovered_contexts: ContextStore<String> = reopened.load_contexts().ok()?;
            let (_reopened_ctx_log, replayed_contexts) =
                reopened.open_context_log::<String>().ok()?;
            assert_eq!(recovered_log.accepted(), &[ev1]);
            assert_eq!(recovered_contexts, contexts);
            assert_eq!(replayed_contexts, streamed_contexts);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    mod load_readonly_event_log_snapshot_with_integrity {
        use super::*;
        use crate::{LogDigestStatus, LogIntegrity};

        #[test]
        fn returns_snapshot_tail_health_and_digest_status() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("sp-ev-integrity").ok()?;
                let bundle = SessionPersistence::open(dir.path()).ok()?;
                let mut log = bundle.open_event_log().ok()?;
                log.persist_rejected(EventId::try_new(2, 1).ok()?, "ok").ok()?;
                drop(log);
                let (snap, integrity) =
                    bundle.load_readonly_event_log_snapshot_with_integrity().ok()?;
                assert_eq!(snap.rejected.len(), 1);
                assert_eq!(
                    integrity,
                    LogIntegrity {
                        tail_health: LogTailHealth::Clean,
                        digest_status: LogDigestStatus::Verified,
                    }
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod load_readonly_contexts_with_integrity {
        use super::*;
        use crate::{LogDigestStatus, LogIntegrity};

        #[test]
        fn returns_verified_for_v3_log_and_legacy_unchecked_for_snapshot_fallback() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("sp-ctx-integrity").ok()?;
                let bundle = SessionPersistence::open(dir.path()).ok()?;
                let (empty_store, empty_integrity) =
                    bundle.load_readonly_contexts_with_integrity::<String>().ok()?;
                assert!(empty_store.is_empty());
                assert_eq!(
                    empty_integrity,
                    LogIntegrity {
                        tail_health: LogTailHealth::Clean,
                        digest_status: LogDigestStatus::Verified,
                    }
                );

                let mut ctxs = ContextStore::<String>::new();
                let ctx = Context::try_new(vec!["snap".to_owned()]).ok()?;
                let id = ctxs.intern(ctx.clone()).ok()?;
                bundle.save_contexts(&ctxs).ok()?;

                let (loaded_snap, snap_integrity) =
                    bundle.load_readonly_contexts_with_integrity::<String>().ok()?;
                assert_eq!(loaded_snap.get(id), Some(&ctx));
                assert_eq!(
                    snap_integrity,
                    LogIntegrity {
                        tail_health: LogTailHealth::Clean,
                        digest_status: LogDigestStatus::LegacyUnchecked,
                    }
                );

                let (mut ctx_log, _) = bundle.open_context_log::<String>().ok()?;
                ctx_log.persist_context(id, &ctx).ok()?;
                drop(ctx_log);

                let (loaded_log, log_integrity) =
                    bundle.load_readonly_contexts_with_integrity::<String>().ok()?;
                assert_eq!(loaded_log.get(id), Some(&ctx));
                assert_eq!(
                    log_integrity,
                    LogIntegrity {
                        tail_health: LogTailHealth::Clean,
                        digest_status: LogDigestStatus::Verified,
                    }
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod open_session_logs {
        use super::*;

        #[test]
        fn locks_both_files_before_truncating_torn_tails() {
            use std::io::Write as _;

            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("paired-lock-no-trunc").ok()?;
                let bundle = SessionPersistence::open(dir.path()).ok()?;
                let (mut ev_store, mut ctx_log, mut ctxs) =
                    bundle.open_session_logs::<String>().ok()?;
                let (ev1, _) = sample_two_accepted()?;
                ev_store.persist_accepted(&ev1).ok()?;
                let c1 = Context::try_new(vec!["goal".to_owned()]).ok()?;
                let _ = ctxs
                    .intern_with_persist(c1, |id, c| ctx_log.persist_context(id, c))
                    .ok()?
                    .ok()?;
                drop((ev_store, ctx_log));

                // Append torn trailing lines to BOTH event_log.jsonl and contexts.jsonl.
                let mut ev_f =
                    fs::OpenOptions::new().append(true).open(bundle.event_log_path()).ok()?;
                ev_f.write_all(b"{\"kind\":\"accepted\",\"torn_ev").ok()?;
                let mut ctx_f =
                    fs::OpenOptions::new().append(true).open(bundle.context_log_path()).ok()?;
                ctx_f.write_all(b"{\"kind\":\"entry\",\"torn_ctx").ok()?;
                drop((ev_f, ctx_f));

                let ev_bytes_before = fs::read(bundle.event_log_path()).ok()?;
                let ctx_bytes_before = fs::read(bundle.context_log_path()).ok()?;

                // 1. Hold an exclusive lock on contexts.jsonl -> open_session_logs MUST NOT truncate event_log.jsonl!
                let ctx_holder = fs::OpenOptions::new()
                    .read(true)
                    .append(true)
                    .open(bundle.context_log_path())
                    .ok()?;
                ctx_holder.try_lock().ok()?;
                assert_eq!(bundle.open_session_logs::<String>().err(), Some(StoreError::LockHeld));
                drop(ctx_holder.unlock());
                drop(ctx_holder);
                assert_eq!(fs::read(bundle.event_log_path()).ok()?, ev_bytes_before);
                assert_eq!(fs::read(bundle.context_log_path()).ok()?, ctx_bytes_before);

                // 2. Hold an exclusive lock on event_log.jsonl -> open_session_logs MUST NOT truncate contexts.jsonl!
                let ev_holder = fs::OpenOptions::new()
                    .read(true)
                    .append(true)
                    .open(bundle.event_log_path())
                    .ok()?;
                ev_holder.try_lock().ok()?;
                assert_eq!(bundle.open_session_logs::<String>().err(), Some(StoreError::LockHeld));
                drop(ev_holder.unlock());
                drop(ev_holder);
                assert_eq!(fs::read(bundle.event_log_path()).ok()?, ev_bytes_before);
                assert_eq!(fs::read(bundle.context_log_path()).ok()?, ctx_bytes_before);

                // 3. Once unlocked, both torn tails are truncated cleanly!
                let (reopened_ev, reopened_ctx_log, reopened_ctxs) =
                    bundle.open_session_logs::<String>().ok()?;
                assert_eq!(reopened_ev.accepted(), &[ev1]);
                assert_eq!(reopened_ctxs.len(), 1);
                drop((reopened_ev, reopened_ctx_log));
                assert!(fs::read(bundle.event_log_path()).ok()?.len() < ev_bytes_before.len());
                assert!(fs::read(bundle.context_log_path()).ok()?.len() < ctx_bytes_before.len());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn create_new_locked_publishes_already_locked_against_concurrent_shared_probe() {
            use std::sync::mpsc;

            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("publish-already-locked").ok()?;
                fs::create_dir_all(dir.path()).ok()?;
                let target = dir.path().join(EVENT_LOG_FILE_NAME);

                let (pre_tx, pre_rx) = mpsc::channel::<PathBuf>();
                let (post_tx, post_rx) = mpsc::channel::<()>();
                let (ack_tx, ack_rx) = mpsc::channel::<()>();

                let reader_target = target.clone();
                let reader = std::thread::spawn(move || -> Option<()> {
                    let tmp_path = pre_rx.recv().ok()?;
                    assert_eq!(
                        fs::File::open(&reader_target).err().map(|e| e.kind()),
                        Some(io::ErrorKind::NotFound)
                    );
                    let tmp_probe = fs::File::open(&tmp_path).ok()?;
                    assert!(matches!(
                        tmp_probe.try_lock_shared(),
                        Err(fs::TryLockError::WouldBlock)
                    ));
                    drop(tmp_probe);
                    ack_tx.send(()).ok()?;

                    post_rx.recv().ok()?;
                    let target_probe = fs::File::open(&reader_target).ok()?;
                    assert!(matches!(
                        target_probe.try_lock_shared(),
                        Err(fs::TryLockError::WouldBlock)
                    ));
                    assert!(!tmp_path.exists());
                    drop(target_probe);
                    ack_tx.send(()).ok()?;
                    Some(())
                });

                let mut pre_ack_ok = false;
                let locked = super::super::super::LockedFile::create_new_locked_with_hook(
                    &target,
                    |tmp_path| {
                        if pre_tx.send(tmp_path.to_path_buf()).is_ok() {
                            pre_ack_ok = ack_rx.recv().is_ok();
                        }
                    },
                );
                drop(pre_tx);
                let post_ack_ok = locked.is_ok()
                    && pre_ack_ok
                    && post_tx.send(()).is_ok()
                    && ack_rx.recv().is_ok();
                drop(post_tx);
                assert_eq!(reader.join().ok()?, Some(()));
                assert!(pre_ack_ok);
                assert!(post_ack_ok);
                let locked = locked.ok()?;
                drop(locked);

                let after_drop = fs::File::open(&target).ok()?;
                assert!(after_drop.try_lock_shared().is_ok());
                drop(after_drop.unlock());
                drop(after_drop);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn fails_closed_on_corrupt_event_log_or_context_log_line() {
            let checked = (|| -> Option<()> {
                let dir_event = TempSessionDir::new("session-logs-corrupt-event").ok()?;
                let persistence_event = SessionPersistence::open(dir_event.path()).ok()?;
                fs::write(dir_event.path().join("event_log.jsonl"), b"{not-json}\n").ok()?;
                assert_eq!(
                    persistence_event.open_session_logs::<String>().err(),
                    Some(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::EventLog,
                        reason: CorruptLogReason::MalformedJson,
                        line: Some(1),
                    })
                );

                let dir_ctx = TempSessionDir::new("session-logs-corrupt-ctx").ok()?;
                let persistence_ctx = SessionPersistence::open(dir_ctx.path()).ok()?;
                fs::write(dir_ctx.path().join("contexts.jsonl"), b"{not-json}\n").ok()?;
                assert_eq!(
                    persistence_ctx.open_session_logs::<String>().err(),
                    Some(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::ContextLog,
                        reason: CorruptLogReason::MalformedJson,
                        line: Some(1),
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod open_session_logs_with_guard {
        use super::*;

        #[test]
        fn failing_guard_preserves_torn_tails_and_handles_competitor_rollback() {
            use std::io::Write as _;

            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("guard-no-trunc").ok()?;
                let bundle = SessionPersistence::open(dir.path()).ok()?;
                let (mut ev_store, mut ctx_log, mut ctxs) = bundle
                    .open_session_logs_with_guard::<String, StoreError, _>(|_, _| Ok(()))
                    .ok()?;
                let (ev1, _) = sample_two_accepted()?;
                ev_store.persist_accepted(&ev1).ok()?;
                let c1 = Context::try_new(vec!["goal".to_owned()]).ok()?;
                let _ = ctxs
                    .intern_with_persist(c1, |id, c| ctx_log.persist_context(id, c))
                    .ok()?
                    .ok()?;
                drop((ev_store, ctx_log));

                let mut ev_f =
                    fs::OpenOptions::new().append(true).open(bundle.event_log_path()).ok()?;
                ev_f.write_all(b"{\"kind\":\"accepted\",\"torn_ev").ok()?;
                let mut ctx_f =
                    fs::OpenOptions::new().append(true).open(bundle.context_log_path()).ok()?;
                ctx_f.write_all(b"{\"kind\":\"entry\",\"torn_ctx").ok()?;
                drop((ev_f, ctx_f));

                let ev_bytes_before = fs::read(bundle.event_log_path()).ok()?;
                let ctx_bytes_before = fs::read(bundle.context_log_path()).ok()?;

                let guard_err = StoreError::Io {
                    op: StoreIoOp::OpenFile,
                    kind: StoreIoErrorKind::PermissionDenied,
                };
                let guard_res = bundle
                    .open_session_logs_with_guard::<String, StoreError, _>(|_, _| Err(guard_err));
                assert_eq!(guard_res.err(), Some(guard_err));
                assert_eq!(fs::read(bundle.event_log_path()).ok()?, ev_bytes_before);
                assert_eq!(fs::read(bundle.context_log_path()).ok()?, ctx_bytes_before);

                let (reopened_ev, reopened_ctx_log, reopened_ctxs) = bundle
                    .open_session_logs_with_guard::<String, StoreError, _>(|snap, ctx| {
                        assert_eq!(snap.accepted, core::slice::from_ref(&ev1));
                        assert_eq!(ctx.len(), 1);
                        Ok(())
                    })
                    .ok()?;
                assert_eq!(reopened_ev.accepted(), &[ev1]);
                assert_eq!(reopened_ctxs.len(), 1);
                drop((reopened_ev, reopened_ctx_log));
                assert!(fs::read(bundle.event_log_path()).ok()?.len() < ev_bytes_before.len());
                assert!(fs::read(bundle.context_log_path()).ok()?.len() < ctx_bytes_before.len());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn open_or_create_locked_handles_competitor_and_pair_rolls_back_partial_create() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("competitor-and-rollback").ok()?;
                fs::create_dir_all(dir.path()).ok()?;

                let raced_locked = dir.path().join("raced_locked.jsonl");
                let mut holder: Option<fs::File> = None;
                let res_locked = super::super::super::LockedFile::open_or_create_locked_with_hook(
                    &raced_locked,
                    |_| {
                        if let Ok(f) = fs::OpenOptions::new()
                            .create_new(true)
                            .read(true)
                            .append(true)
                            .open(&raced_locked)
                            && f.try_lock().is_ok()
                        {
                            holder = Some(f);
                        }
                    },
                );
                assert_eq!(res_locked.err(), Some(StoreError::LockHeld));
                drop(holder);

                let raced_unlocked = dir.path().join("raced_unlocked.jsonl");
                let res_unlocked = super::super::super::LockedFile::open_or_create_locked_with_hook(
                    &raced_unlocked,
                    |_| {
                        drop(fs::write(&raced_unlocked, b""));
                    },
                );
                assert!(res_unlocked.is_ok());
                drop(res_unlocked);

                let pair_dir = TempSessionDir::new("rollback-partial-pair").ok()?;
                let bundle = SessionPersistence::open(pair_dir.path()).ok()?;
                let ctx_path = bundle.context_log_path();
                let pair_res =
                    bundle.open_session_logs_with_guard::<String, StoreError, _>(|_, _| {
                        fs::write(&ctx_path, b"raced").map_err(|err| StoreError::Io {
                            op: StoreIoOp::WriteFile,
                            kind: StoreIoErrorKind::from_io_error_kind(err.kind()),
                        })
                    });
                assert!(matches!(pair_res, Err(StoreError::Io { op: StoreIoOp::LinkFile, .. })));
                assert!(!bundle.event_log_path().exists());
                assert_eq!(fs::read(&ctx_path).ok().as_deref(), Some(&b"raced"[..]));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rolls_back_newly_created_partner_log_when_torn_tail_repair_or_dir_sync_fails() {
            use super::super::super::{PairMaterializeOps, remove_path};

            let checked = (|| -> Option<()> {
                // 1. Torn event_log.jsonl + absent contexts.jsonl -> failing event truncation
                //    rolls back newly created contexts.jsonl while preserving event_log.jsonl.
                let dir_ev = TempSessionDir::new("rollback-torn-ev").ok()?;
                let bundle_ev = SessionPersistence::open(dir_ev.path()).ok()?;
                let torn_ev = b"{\"kind\":\"accepted\",\"torn";
                fs::write(bundle_ev.event_log_path(), torn_ev).ok()?;
                let res_ev = bundle_ev
                    .open_session_logs_with_ops::<String, StoreError, _, _, _, _>(
                        |_, _, _| Ok(()),
                        PairMaterializeOps {
                            sync_dir: super::super::super::DirAnchor::sync_all,
                            truncate: |_: &mut File, _| {
                                Err(io::Error::other("simulated set_len fail"))
                            },
                            remove: remove_path,
                        },
                    );
                assert_eq!(
                    res_ev.err(),
                    Some(StoreError::Io {
                        op: StoreIoOp::TruncateFile,
                        kind: StoreIoErrorKind::Other,
                    })
                );
                assert!(!bundle_ev.context_log_path().exists());
                assert_eq!(
                    fs::read(bundle_ev.event_log_path()).ok().as_deref(),
                    Some(&torn_ev[..])
                );

                // 2. Symmetric: torn contexts.jsonl + absent event_log.jsonl -> failing context
                //    truncation rolls back newly created event_log.jsonl while preserving contexts.jsonl.
                let dir_ctx = TempSessionDir::new("rollback-torn-ctx").ok()?;
                let bundle_ctx = SessionPersistence::open(dir_ctx.path()).ok()?;
                let torn_ctx = b"{\"kind\":\"entry\",\"torn";
                fs::write(bundle_ctx.context_log_path(), torn_ctx).ok()?;
                let res_ctx = bundle_ctx
                    .open_session_logs_with_ops::<String, StoreError, _, _, _, _>(
                        |_, _, _| Ok(()),
                        PairMaterializeOps {
                            sync_dir: super::super::super::DirAnchor::sync_all,
                            truncate: |_: &mut File, _| {
                                Err(io::Error::other("simulated ctx set_len fail"))
                            },
                            remove: remove_path,
                        },
                    );
                assert_eq!(
                    res_ctx.err(),
                    Some(StoreError::Io {
                        op: StoreIoOp::TruncateFile,
                        kind: StoreIoErrorKind::Other,
                    })
                );
                assert!(!bundle_ctx.event_log_path().exists());
                assert_eq!(
                    fs::read(bundle_ctx.context_log_path()).ok().as_deref(),
                    Some(&torn_ctx[..])
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rolls_back_fresh_pair_and_surfaces_cleanup_failure_when_dir_sync_fails() {
            use super::super::super::{PairMaterializeOps, remove_path};

            let checked = (|| -> Option<()> {
                // 1. Failing sync_dir on fresh pair rolls back BOTH newly created logs and
                //    syncs the directory after rollback.
                let dir_sync = TempSessionDir::new("rollback-sync-dir").ok()?;
                let bundle_sync = SessionPersistence::open(dir_sync.path()).ok()?;
                let mut sync_calls = 0usize;
                let sync_err = StoreError::Io {
                    op: StoreIoOp::SyncDirectory,
                    kind: StoreIoErrorKind::Interrupted,
                };
                let res_sync = bundle_sync
                    .open_session_logs_with_ops::<String, StoreError, _, _, _, _>(
                        |_, _, _| Ok(()),
                        PairMaterializeOps {
                            sync_dir: |anchor: &super::super::super::DirAnchor, d: &Path| {
                                sync_calls += 1;
                                if sync_calls == 1 { Err(sync_err) } else { anchor.sync_all(d) }
                            },
                            truncate: super::super::super::truncate_and_sync_file,
                            remove: remove_path,
                        },
                    );
                assert_eq!(sync_calls, 2);
                assert_eq!(res_sync.err(), Some(sync_err));
                assert!(!bundle_sync.event_log_path().exists());
                assert!(!bundle_sync.context_log_path().exists());

                // 2. Cleanup failure during rollback is surfaced in the returned error.
                let dir_clean = TempSessionDir::new("rollback-cleanup-err").ok()?;
                let bundle_clean = SessionPersistence::open(dir_clean.path()).ok()?;
                let res_clean = bundle_clean
                    .open_session_logs_with_ops::<String, StoreError, _, _, _, _>(
                        |_, _, _| Ok(()),
                        PairMaterializeOps {
                            sync_dir: |_: &super::super::super::DirAnchor, _: &Path| Err(sync_err),
                            truncate: super::super::super::truncate_and_sync_file,
                            remove: |_: &Path| {
                                Err(io::Error::new(
                                    io::ErrorKind::PermissionDenied,
                                    "unlink denied",
                                ))
                            },
                        },
                    );
                assert_eq!(
                    res_clean.err(),
                    Some(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::LogRollback,
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn surfaces_temp_file_cleanup_errors_on_create_and_lock_failures() {
            use super::super::super::remove_path;

            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("cleanup-error-paths").ok()?;
                fs::create_dir_all(dir.path()).ok()?;

                assert!(
                    super::super::super::remove_file_ignoring_not_found_with(
                        dir.path(),
                        |_: &Path| Err(io::Error::new(io::ErrorKind::NotFound, "already gone")),
                    )
                    .is_ok()
                );

                let p_lock_ok = dir.path().join("lock_fail_ok.jsonl");
                let err_lock_ok = LockedFile::create_new_locked_with_ops(
                    &p_lock_ok,
                    |_| {},
                    |_, _| Err(StoreError::LockHeld),
                    remove_path,
                );
                assert_eq!(err_lock_ok.err(), Some(StoreError::LockHeld));

                let p_lock_err = dir.path().join("lock_fail_clean_err.jsonl");
                let err_lock_clean = LockedFile::create_new_locked_with_ops(
                    &p_lock_err,
                    |_| {},
                    |_, _| Err(StoreError::LockHeld),
                    |_: &Path| Err(io::Error::other("tmp unlink failed")),
                );
                assert_eq!(
                    err_lock_clean.err(),
                    Some(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::LockHeld),
                        phase: StoreRollbackPhase::TempFileCleanup,
                    })
                );

                let p_unlink_rb = dir.path().join("unlink_rb.jsonl");
                let err_unlink_rb = LockedFile::create_new_locked_with_ops(
                    &p_unlink_rb,
                    |_| {},
                    LockedFile::lock_ref,
                    |p: &Path| {
                        if p == p_unlink_rb {
                            fs::remove_file(p)
                        } else {
                            Err(io::Error::other("tmp remove denied"))
                        }
                    },
                );
                assert_eq!(
                    err_unlink_rb.err(),
                    Some(StoreError::Io {
                        op: StoreIoOp::RemoveFile,
                        kind: StoreIoErrorKind::Other
                    })
                );
                assert!(!p_unlink_rb.exists());

                let p_unlink_rb_err = dir.path().join("unlink_rb_err.jsonl");
                let err_unlink_rb_err = LockedFile::create_new_locked_with_ops(
                    &p_unlink_rb_err,
                    |_| {},
                    LockedFile::lock_ref,
                    |_: &Path| Err(io::Error::other("all unlinks denied")),
                );
                assert_eq!(
                    err_unlink_rb_err.err(),
                    Some(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::LogRollback,
                    })
                );

                let p_exists = dir.path().join("already_exists.jsonl");
                fs::write(&p_exists, b"").ok()?;
                let err_link_clean = LockedFile::create_new_locked_with_ops(
                    &p_exists,
                    |_| {},
                    LockedFile::lock_ref,
                    |_: &Path| Err(io::Error::other("cleanup failed after link")),
                );
                assert_eq!(
                    err_link_clean.err(),
                    Some(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::TempFileCleanup,
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn open_or_create_locked_only_falls_back_on_clean_already_exists() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("outer-opener-fallback").ok()?;
                fs::create_dir_all(dir.path()).ok()?;

                // 1. Leaked destination after temp-remove + rollback failure MUST propagate
                //    both cleanup errors through the outer opener rather than reopening!
                let p_leaked = dir.path().join("leaked_cleanup.jsonl");
                let err_leaked = LockedFile::open_or_create_locked_with_ops(
                    &p_leaked,
                    || {},
                    |_| {},
                    LockedFile::lock_ref,
                    super::super::super::hard_link_path,
                    |_: &Path| Err(io::Error::other("all unlinks denied")),
                );
                assert_eq!(
                    err_leaked.err(),
                    Some(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::LogRollback,
                    })
                );
                assert!(p_leaked.is_file());

                // 2. AlreadyExists with failing temp cleanup MUST NOT fall back and swallow it.
                let p_raced_clean = dir.path().join("raced_cleanup.jsonl");
                let err_raced_clean = LockedFile::open_or_create_locked_with_ops(
                    &p_raced_clean,
                    || {},
                    |_| {
                        drop(fs::write(&p_raced_clean, b"competitor"));
                    },
                    LockedFile::lock_ref,
                    super::super::super::hard_link_path,
                    |_: &Path| Err(io::Error::other("temp cleanup denied")),
                );
                assert_eq!(
                    err_raced_clean.err(),
                    Some(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::TempFileCleanup,
                    })
                );

                // 3. Non-AlreadyExists hard_link failure returns Fatal without falling back.
                let p_non_exists = dir.path().join("non_exists_link.jsonl");
                let err_non_exists = LockedFile::open_or_create_locked_with_ops(
                    &p_non_exists,
                    || {},
                    |_| {},
                    LockedFile::lock_ref,
                    |_, _| Err(io::Error::other("simulated hard_link failure")),
                    super::super::super::remove_path,
                );
                assert_eq!(
                    err_non_exists.err(),
                    Some(StoreError::Io { op: StoreIoOp::LinkFile, kind: StoreIoErrorKind::Other })
                );

                // 4. Clean AlreadyExists falls back, and surfaces AlreadyExists on Unix if
                //    a competitor unlinks the file before fallback lock completes.
                #[cfg(unix)]
                {
                    let p_vanished = dir.path().join("vanished_competitor.jsonl");
                    let err_vanished = LockedFile::open_or_create_locked_with_hooks(
                        &p_vanished,
                        || {
                            drop(fs::remove_file(&p_vanished));
                        },
                        |_| {
                            drop(fs::write(&p_vanished, b"transient"));
                        },
                    );
                    assert_eq!(
                        err_vanished.err(),
                        Some(StoreError::Io {
                            op: StoreIoOp::LinkFile,
                            kind: StoreIoErrorKind::AlreadyExists,
                        })
                    );
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn open_or_create_locked_rejects_unconfirmed_temp_removal_on_already_exists() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("outer-opener-unconfirmed-rm").ok()?;
                fs::create_dir_all(dir.path()).ok()?;

                // Pass 68 P2.2: AlreadyExists MUST NOT fall back when temp removal is not
                // confirmed (e.g. tmp vanished or remove_fn observed NotFound).
                let p_unconfirmed = dir.path().join("unconfirmed_tmp_remove.jsonl");
                let err_unconfirmed = LockedFile::open_or_create_locked_with_ops(
                    &p_unconfirmed,
                    || {},
                    |_| {},
                    LockedFile::lock_ref,
                    |tmp, dst| {
                        fs::write(dst, b"competitor")?;
                        fs::remove_file(tmp)?;
                        Err(io::Error::new(io::ErrorKind::AlreadyExists, "competitor won"))
                    },
                    super::super::super::remove_path,
                );
                assert_eq!(
                    err_unconfirmed.err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::TempFile))
                );

                let p_notfound_rm = dir.path().join("notfound_rm_fallback.jsonl");
                let err_notfound_rm = LockedFile::open_or_create_locked_with_ops(
                    &p_notfound_rm,
                    || {},
                    |_| {},
                    LockedFile::lock_ref,
                    |_, dst| {
                        fs::write(dst, b"competitor")?;
                        Err(io::Error::new(io::ErrorKind::AlreadyExists, "competitor won"))
                    },
                    |tmp| {
                        drop(fs::remove_file(tmp));
                        Err(io::Error::new(io::ErrorKind::NotFound, "already unlinked"))
                    },
                );
                assert_eq!(
                    err_notfound_rm.err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::TempFile))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn open_or_create_locked_rejects_replaced_temp_before_linking() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("locked-open-hijacked-temp").ok()?;
                fs::create_dir_all(dir.path()).ok()?;
                let p_hijacked = dir.path().join("hijacked_outer.jsonl");
                let mut captured_hijacked: Option<PathBuf> = None;
                let err_hijacked = LockedFile::open_or_create_locked_with_hooks(
                    &p_hijacked,
                    || {},
                    |tmp_path| {
                        captured_hijacked = Some(tmp_path.to_path_buf());
                        drop(fs::remove_file(tmp_path));
                        drop(fs::write(tmp_path, b"hijacked"));
                    },
                );
                assert_eq!(
                    err_hijacked.err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::TempFile))
                );
                assert!(!p_hijacked.exists());
                let hijacked_tmp = captured_hijacked?;
                assert_eq!(fs::read(&hijacked_tmp).ok().as_deref(), Some(&b"hijacked"[..]));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn surfaces_cleanup_errors_on_pair_create_and_snapshot_rename_failures() {
            let checked = (|| -> Option<()> {
                let pair_dir = TempSessionDir::new("pair-ctx-fail-clean").ok()?;
                let bundle = SessionPersistence::open(pair_dir.path()).ok()?;
                let ctx_path = bundle.context_log_path();
                let pair_err = bundle.open_session_logs_with_ops::<String, StoreError, _, _, _, _>(
                    |_, _, _| {
                        fs::write(&ctx_path, b"raced").map_err(|err| StoreError::Io {
                            op: StoreIoOp::WriteFile,
                            kind: StoreIoErrorKind::from_io_error_kind(err.kind()),
                        })
                    },
                    super::super::super::PairMaterializeOps {
                        sync_dir: super::super::super::DirAnchor::sync_all,
                        truncate: super::super::super::truncate_and_sync_file,
                        remove: |_: &Path| Err(io::Error::other("event rollback denied")),
                    },
                );
                assert_eq!(
                    pair_err.err(),
                    Some(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::LogRollback,
                    })
                );

                let dir = TempSessionDir::new("snapshot-cleanup-err").ok()?;
                fs::create_dir_all(dir.path()).ok()?;
                let write_tmp = dir.path().join("ro-clean-err.tmp");
                fs::write(&write_tmp, b"").ok()?;
                let write_handle = File::open(&write_tmp).ok()?;
                let err_wr = super::super::super::write_sync_and_rename_with_remove(
                    write_handle,
                    &write_tmp,
                    &dir.path().join("target.json"),
                    b"{}",
                    |_: &Path| Err(io::Error::other("ro tmp remove fail")),
                );
                assert_eq!(
                    err_wr,
                    Err(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::TempFileCleanup,
                    })
                );

                let target_dir = dir.path().join("rename-target-dir");
                fs::create_dir_all(&target_dir).ok()?;
                let rename_tmp = dir.path().join("rn-clean-err.tmp");
                let rename_handle =
                    fs::OpenOptions::new().create_new(true).write(true).open(&rename_tmp).ok()?;
                let err_rn = super::super::super::write_sync_and_rename_with_remove(
                    rename_handle,
                    &rename_tmp,
                    &target_dir,
                    b"{}",
                    |_: &Path| Err(io::Error::other("rn tmp remove fail")),
                );
                assert_eq!(
                    err_rn,
                    Err(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::TempFileCleanup,
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn canonicalizes_symlink_directory_once_before_guard_and_log_creation() {
            use std::os::unix::fs::symlink;

            let checked = (|| -> Option<()> {
                let root = TempSessionDir::new("symlink-canonical-once").ok()?;
                let dir_a = root.parent_path().join("dir-a");
                let dir_b = root.parent_path().join("dir-b");
                let link = root.parent_path().join("current");
                fs::create_dir_all(&dir_a).ok()?;
                fs::create_dir_all(&dir_b).ok()?;
                symlink(&dir_a, &link).ok()?;

                let bundle = SessionPersistence::open(&link).ok()?;
                let (ev_store, ctx_log, _) = bundle
                    .open_session_logs_with_guard::<String, StoreError, _>(|_, _| {
                        // Redirect `current` symlink from dir_a to dir_b mid-initialization!
                        fs::remove_file(&link).and_then(|()| symlink(&dir_b, &link)).map_err(
                            |err| StoreError::Io {
                                op: StoreIoOp::RemoveFile,
                                kind: StoreIoErrorKind::from_io_error_kind(err.kind()),
                            },
                        )
                    })
                    .ok()?;

                let canonical_a = fs::canonicalize(&dir_a).ok()?;
                assert_eq!(ev_store.dir(), canonical_a);
                assert_eq!(ctx_log.dir(), canonical_a);
                assert!(dir_a.join(EVENT_LOG_FILE_NAME).is_file());
                assert!(dir_a.join(CONTEXT_LOG_FILE_NAME).is_file());
                assert!(!dir_b.join(EVENT_LOG_FILE_NAME).exists());
                assert!(!dir_b.join(CONTEXT_LOG_FILE_NAME).exists());
                drop((ev_store, ctx_log));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn guard_only_open_rejects_replaced_logs_and_directory_between_creations() {
            use super::super::super::{
                DirAnchor, PairMaterializeOps, remove_path, truncate_and_sync_file,
            };

            let checked = (|| -> Option<()> {
                // 1. Pass 54 P1 #1a: replacing an existing torn event log during guard while
                //    retaining the directory MUST fail closed BEFORE torn-tail truncation or
                //    partner creation, preserving both moved original and replacement untouched.
                let d1 = TempSessionDir::new("guard-replace-ev").ok()?;
                let b1 = SessionPersistence::open(d1.path()).ok()?;
                let torn_orig = b"{\"kind\":\"accepted\",\"torn_ev";
                let rep_ev = b"{\"kind\":\"replacement-ev\"}\n";
                fs::write(b1.event_log_path(), torn_orig).ok()?;
                let moved_ev = d1.path().join("event_log.orig");
                let res1 = b1.open_session_logs_with_guard::<String, StoreError, _>(|_, _| {
                    fs::rename(b1.event_log_path(), &moved_ev)
                        .and_then(|()| fs::write(b1.event_log_path(), rep_ev))
                        .map_err(|err| StoreError::Io {
                            op: StoreIoOp::RenameFile,
                            kind: StoreIoErrorKind::from_io_error_kind(err.kind()),
                        })
                });
                assert_eq!(
                    res1.err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile))
                );
                assert_eq!(fs::read(&moved_ev).ok().as_deref(), Some(&torn_orig[..]));
                assert_eq!(fs::read(b1.event_log_path()).ok().as_deref(), Some(&rep_ev[..]));
                assert!(!b1.context_log_path().exists());

                // 2. Symmetric: replacing an existing context log during guard fails closed.
                let d2 = TempSessionDir::new("guard-replace-ctx").ok()?;
                let b2 = SessionPersistence::open(d2.path()).ok()?;
                let rep_ctx = b"{\"kind\":\"replacement-ctx\"}\n";
                fs::write(b2.context_log_path(), b"").ok()?;
                let res2 = b2.open_session_logs_with_guard::<String, StoreError, _>(|_, _| {
                    fs::remove_file(b2.context_log_path())
                        .and_then(|()| fs::write(b2.context_log_path(), rep_ctx))
                        .map_err(|err| StoreError::Io {
                            op: StoreIoOp::RemoveFile,
                            kind: StoreIoErrorKind::from_io_error_kind(err.kind()),
                        })
                });
                assert_eq!(
                    res2.err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile))
                );
                assert_eq!(fs::read(b2.context_log_path()).ok().as_deref(), Some(&rep_ctx[..]));
                assert!(!b2.event_log_path().exists());

                // 3. Pass 54 P1 #1b: replacing the directory between event creation and context
                //    creation MUST fail closed instead of returning split-directory stores!
                let d3 = TempSessionDir::new("guard-swap-between-creates").ok()?;
                let state3 = d3.path().join("state");
                let old3 = d3.path().join("old");
                let other3 = d3.path().join("other");
                fs::create_dir_all(&state3).ok()?;
                fs::create_dir_all(&other3).ok()?;
                let b3 = SessionPersistence::open(&state3).ok()?;
                let res3 = b3
                    .open_session_logs_with_hook_and_ops::<String, StoreError, _, _, _, _, _>(
                        |_, _, _| Ok(()),
                        |canonical_dir| {
                            drop(fs::rename(canonical_dir, &old3));
                            drop(fs::rename(&other3, canonical_dir));
                        },
                        PairMaterializeOps {
                            sync_dir: DirAnchor::sync_all,
                            truncate: truncate_and_sync_file,
                            remove: remove_path,
                        },
                    );
                assert_eq!(
                    res3.err(),
                    Some(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::IdentityLost),
                        phase: StoreRollbackPhase::DirectoryIdentityCheck,
                    })
                );
                assert!(!state3.join(EVENT_LOG_FILE_NAME).exists());
                assert!(!state3.join(CONTEXT_LOG_FILE_NAME).exists());
                assert!(old3.join(EVENT_LOG_FILE_NAME).is_file());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn re_verifies_context_identity_after_event_torn_tail_truncation() {
            use super::super::super::{
                DirAnchor, PairMaterializeOps, remove_path, truncate_and_sync_file,
            };

            let checked = (|| -> Option<()> {
                let torn_ev = b"{\"kind\":\"accepted\",\"torn_ev";
                let torn_ctx = b"{\"kind\":\"entry\",\"torn_ctx";
                let rep_ctx = b"{\"kind\":\"replacement-ctx\"}\n";

                let d = TempSessionDir::new("reverify-ctx-after-ev-trunc").ok()?;
                let bundle = SessionPersistence::open(d.path()).ok()?;
                fs::write(bundle.event_log_path(), torn_ev).ok()?;
                fs::write(bundle.context_log_path(), torn_ctx).ok()?;
                let moved_ctx = d.path().join("contexts.moved");
                let ctx_path = bundle.context_log_path();
                let mut truncate_calls = 0usize;
                let res = bundle.open_session_logs_with_ops::<String, StoreError, _, _, _, _>(
                    |_, _, _| Ok(()),
                    PairMaterializeOps {
                        sync_dir: DirAnchor::sync_all,
                        truncate: |file: &mut File, len: u64| {
                            truncate_calls += 1;
                            let synced = truncate_and_sync_file(file, len)?;
                            if truncate_calls == 1 {
                                fs::rename(&ctx_path, &moved_ctx)?;
                                fs::write(&ctx_path, rep_ctx)?;
                            }
                            Ok(synced)
                        },
                        remove: remove_path,
                    },
                );
                assert_eq!(truncate_calls, 1);
                assert_eq!(res.err(), Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile)));
                // Moved original torn context file was NOT truncated, and replacement stays intact.
                assert_eq!(fs::read(&moved_ctx).ok().as_deref(), Some(&torn_ctx[..]));
                assert_eq!(fs::read(bundle.context_log_path()).ok().as_deref(), Some(&rep_ctx[..]));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn guard_only_open_verifies_identities_after_dir_sync() {
            use super::super::super::{
                DirAnchor, PairMaterializeOps, remove_path, truncate_and_sync_file,
            };

            let checked = (|| -> Option<()> {
                let torn_orig = b"{\"kind\":\"accepted\",\"torn_ev";
                let rep_ev = b"{\"kind\":\"replacement-ev\"}\n";

                // 1. Replacing a torn event log during dir sync fails closed BEFORE truncation
                //    and rolls back the newly created partner context log.
                let d4 = TempSessionDir::new("sync-replace-torn-ev").ok()?;
                let b4 = SessionPersistence::open(d4.path()).ok()?;
                fs::write(b4.event_log_path(), torn_orig).ok()?;
                let moved_ev4 = d4.path().join("event_log.moved");
                let mut sync_count4 = 0usize;
                let res4 = b4.open_session_logs_with_ops::<String, StoreError, _, _, _, _>(
                    |_, _, _| Ok(()),
                    PairMaterializeOps {
                        sync_dir: |anchor: &DirAnchor, dir: &Path| {
                            sync_count4 += 1;
                            anchor.sync_all(dir)?;
                            if sync_count4 == 1 {
                                fs::rename(dir.join(EVENT_LOG_FILE_NAME), &moved_ev4)
                                    .and_then(|()| fs::write(dir.join(EVENT_LOG_FILE_NAME), rep_ev))
                                    .map_err(|err| StoreError::Io {
                                        op: StoreIoOp::RenameFile,
                                        kind: StoreIoErrorKind::from_io_error_kind(err.kind()),
                                    })?;
                            }
                            Ok(())
                        },
                        truncate: truncate_and_sync_file,
                        remove: remove_path,
                    },
                );
                assert_eq!(
                    res4.err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile))
                );
                assert_eq!(fs::read(&moved_ev4).ok().as_deref(), Some(&torn_orig[..]));
                assert_eq!(fs::read(b4.event_log_path()).ok().as_deref(), Some(&rep_ev[..]));
                assert!(!b4.context_log_path().exists());

                // 2. Replacing a freshly created event log during dir sync (no torn tails)
                //    fails closed BEFORE guard-only open returns and rolls back contexts.jsonl.
                let d5 = TempSessionDir::new("sync-replace-fresh-ev").ok()?;
                let b5 = SessionPersistence::open(d5.path()).ok()?;
                let mut sync_count5 = 0usize;
                let res5 = b5.open_session_logs_with_ops::<String, StoreError, _, _, _, _>(
                    |_, _, _| Ok(()),
                    PairMaterializeOps {
                        sync_dir: |anchor: &DirAnchor, dir: &Path| {
                            sync_count5 += 1;
                            anchor.sync_all(dir)?;
                            if sync_count5 == 1 {
                                fs::remove_file(dir.join(EVENT_LOG_FILE_NAME))
                                    .and_then(|()| fs::write(dir.join(EVENT_LOG_FILE_NAME), rep_ev))
                                    .map_err(|err| StoreError::Io {
                                        op: StoreIoOp::RemoveFile,
                                        kind: StoreIoErrorKind::from_io_error_kind(err.kind()),
                                    })?;
                            }
                            Ok(())
                        },
                        truncate: truncate_and_sync_file,
                        remove: remove_path,
                    },
                );
                assert_eq!(
                    res5.err(),
                    Some(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::IdentityLost),
                        phase: StoreRollbackPhase::LogRollback,
                    })
                );
                assert_eq!(fs::read(b5.event_log_path()).ok().as_deref(), Some(&rep_ev[..]));
                assert!(!b5.context_log_path().exists());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod open_session_logs_with_commit {
        use super::*;

        #[test]
        fn rolls_back_newly_created_logs_while_locked_and_preserves_existing_on_commit_error() {
            let checked = (|| -> Option<()> {
                // 1. Fresh dir: commit runs while both logs hold exclusive locks; on commit
                //    error both newly created empty logs are rolled back cleanly so a
                //    subsequent fresh open succeeds.
                let dir = TempSessionDir::new("commit-rollback-fresh").ok()?;
                let bundle = SessionPersistence::open(dir.path()).ok()?;
                let mut guard_dir = None;
                let mut commit_dir = None;
                let res = bundle.open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                    |canonical_dir, snap, ctx| {
                        assert!(snap.is_empty());
                        assert!(ctx.is_empty());
                        guard_dir = Some(canonical_dir.to_path_buf());
                        Ok(())
                    },
                    |canonical_dir, verify_logs| {
                        commit_dir = Some(canonical_dir.to_path_buf());
                        verify_logs()?;
                        let ev_probe = File::open(canonical_dir.join(EVENT_LOG_FILE_NAME))
                            .map_err(map_io(StoreIoOp::OpenFile))?;
                        let ctx_probe = File::open(canonical_dir.join(CONTEXT_LOG_FILE_NAME))
                            .map_err(map_io(StoreIoOp::OpenFile))?;
                        assert!(matches!(
                            ev_probe.try_lock_shared(),
                            Err(fs::TryLockError::WouldBlock)
                        ));
                        assert!(matches!(
                            ctx_probe.try_lock_shared(),
                            Err(fs::TryLockError::WouldBlock)
                        ));
                        drop((ev_probe, ctx_probe));
                        Err(io_err(StoreIoOp::WriteFile, StoreIoErrorKind::Interrupted))
                    },
                    |()| Ok(()),
                );
                assert_eq!(
                    res.err(),
                    Some(io_err(StoreIoOp::WriteFile, StoreIoErrorKind::Interrupted))
                );
                assert_eq!(guard_dir, commit_dir);
                assert!(!bundle.event_log_path().exists());
                assert!(!bundle.context_log_path().exists());

                // 2. Subsequent commit succeeds and persists marker in the canonical dir.
                let (mut ev_store, ctx_log, _) = bundle
                    .open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                        |_, _, _| Ok(()),
                        |canonical_dir, verify_logs| {
                            verify_logs()?;
                            fs::write(canonical_dir.join("marker.json"), b"{}")
                                .map_err(map_io(StoreIoOp::WriteFile))
                        },
                        |()| Ok(()),
                    )
                    .ok()?;
                let (ev1, _) = sample_two_accepted()?;
                assert_eq!(ev_store.persist_accepted(&ev1), Ok(()));
                drop((ev_store, ctx_log));

                // 3. Existing logs are NOT unlinked when commit fails.
                let ev_before = fs::read(bundle.event_log_path()).ok()?;
                let ctx_before = fs::read(bundle.context_log_path()).ok()?;
                let post_existing_err = io_err(StoreIoOp::WriteFile, StoreIoErrorKind::TimedOut);
                let existing_res = bundle
                    .open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                        |_, _, _| Ok(()),
                        |_, _| Err(post_existing_err),
                        |()| Ok(()),
                    );
                assert_eq!(existing_res.err(), Some(post_existing_err));
                assert_eq!(fs::read(bundle.event_log_path()).ok()?, ev_before);
                assert_eq!(fs::read(bundle.context_log_path()).ok()?, ctx_before);

                // 4. Commit rollback cleanup error surfaces both primary and cleanup errors.
                let err_dir = TempSessionDir::new("commit-rollback-cleanup-err").ok()?;
                let err_bundle = SessionPersistence::open(err_dir.path()).ok()?;
                let cleanup_res = err_bundle
                    .open_session_logs_with_commit_ops::<String, StoreError, _, _, _, (), _, _, _, _>(
                        |_, _, _| Ok(()),
                        |_, _| Err(io_err(StoreIoOp::WriteFile, StoreIoErrorKind::Interrupted)),
                        |()| Ok(()),
                        super::super::super::PairMaterializeOps {
                            sync_dir: super::super::super::DirAnchor::sync_all,
                            truncate: super::super::super::truncate_and_sync_file,
                            remove: super::super::super::remove_path,
                        },
                        |_: &Path| Err(io::Error::other("rollback unlink denied")),
                    );
                assert_eq!(
                    cleanup_res.err(),
                    Some(StoreError::RollbackFailed {
                        primary: None,
                        phase: StoreRollbackPhase::LogRollback,
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn syncs_directory_after_rollback_unlinks_and_surfaces_sync_error() {
            use super::super::super::{PairMaterializeOps, remove_path, truncate_and_sync_file};

            let checked = (|| -> Option<()> {
                // 1. Fresh commit failure unlinks both logs AND invokes sync_dir afterward.
                let dir = TempSessionDir::new("commit-rollback-fsync").ok()?;
                let bundle = SessionPersistence::open(dir.path()).ok()?;
                let mut sync_calls = 0usize;
                let mut saw_logs_absent_during_rollback_sync = false;
                let commit_err = StoreError::Io {
                    op: StoreIoOp::WriteFile,
                    kind: StoreIoErrorKind::Interrupted,
                };
                let res = bundle
                    .open_session_logs_with_commit_ops::<String, StoreError, _, _, _, (), _, _, _, _>(
                        |_, _, _| Ok(()),
                        |_, _| Err(commit_err),
                        |()| Ok(()),
                        PairMaterializeOps {
                            sync_dir: |anchor: &super::super::super::DirAnchor, d: &Path| {
                                sync_calls += 1;
                                if sync_calls == 2 {
                                    saw_logs_absent_during_rollback_sync =
                                        !d.join(EVENT_LOG_FILE_NAME).exists()
                                            && !d.join(CONTEXT_LOG_FILE_NAME).exists();
                                }
                                anchor.sync_all(d)
                            },
                            truncate: truncate_and_sync_file,
                            remove: remove_path,
                        },
                        remove_path,
                    );
                assert_eq!(res.err(), Some(commit_err));
                assert_eq!(sync_calls, 2);
                assert!(saw_logs_absent_during_rollback_sync);

                // 2. Rollback directory-sync failure is surfaced alongside the primary error.
                let dir_err = TempSessionDir::new("commit-rollback-fsync-err").ok()?;
                let bundle_err = SessionPersistence::open(dir_err.path()).ok()?;
                let mut err_sync_calls = 0usize;
                let res_err = bundle_err
                    .open_session_logs_with_commit_ops::<String, StoreError, _, _, _, (), _, _, _, _>(
                        |_, _, _| Ok(()),
                        |_, _| Err(commit_err),
                        |()| Ok(()),
                        PairMaterializeOps {
                            sync_dir: |anchor: &super::super::super::DirAnchor, d: &Path| {
                                err_sync_calls += 1;
                                if err_sync_calls == 1 {
                                    anchor.sync_all(d)
                                } else {
                                    Err(StoreError::Io {
                                        op: StoreIoOp::SyncDirectory,
                                        kind: StoreIoErrorKind::TimedOut,
                                    })
                                }
                            },
                            truncate: truncate_and_sync_file,
                            remove: remove_path,
                        },
                        remove_path,
                    );
                assert_eq!(err_sync_calls, 2);
                assert_eq!(
                    res_err.err(),
                    Some(StoreError::RollbackFailed {
                        primary: None,
                        phase: StoreRollbackPhase::DirectorySync,
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn skips_rollback_sync_for_existing_logs_and_surfaces_partial_create_sync_error() {
            use super::super::super::{PairMaterializeOps, remove_path, truncate_and_sync_file};

            let checked = (|| -> Option<()> {
                // 1. Existing logs commit failure unlinks nothing and skips rollback sync.
                let existing_dir = TempSessionDir::new("existing-commit-no-rollback-sync").ok()?;
                let existing_bundle = SessionPersistence::open(existing_dir.path()).ok()?;
                drop(existing_bundle.open_session_logs::<String>().ok()?);
                let mut existing_sync_calls = 0usize;
                let existing_commit_err = StoreError::Io {
                    op: StoreIoOp::WriteFile,
                    kind: StoreIoErrorKind::Interrupted,
                };
                let res_existing = existing_bundle
                    .open_session_logs_with_commit_ops::<String, StoreError, _, _, _, (), _, _, _, _>(
                        |_, _, _| Ok(()),
                        |_, _| Err(existing_commit_err),
                        |()| Ok(()),
                        PairMaterializeOps {
                            sync_dir: |anchor: &super::super::super::DirAnchor, d: &Path| {
                                existing_sync_calls += 1;
                                anchor.sync_all(d)
                            },
                            truncate: truncate_and_sync_file,
                            remove: remove_path,
                        },
                        remove_path,
                    );
                assert_eq!(res_existing.err(), Some(existing_commit_err));
                assert_eq!(existing_sync_calls, 1);

                // 2. Partial-create rollback (event created, context create fails) syncs dir
                //    and surfaces rollback dir-sync failures.
                let partial_dir = TempSessionDir::new("partial-rollback-fsync-err").ok()?;
                let partial_bundle = SessionPersistence::open(partial_dir.path()).ok()?;
                let partial_ctx = partial_bundle.context_log_path();
                let mut partial_sync_calls = 0usize;
                let res_partial = partial_bundle
                    .open_session_logs_with_ops::<String, StoreError, _, _, _, _>(
                        |_, _, _| {
                            fs::write(&partial_ctx, b"raced").map_err(|err| StoreError::Io {
                                op: StoreIoOp::WriteFile,
                                kind: StoreIoErrorKind::from_io_error_kind(err.kind()),
                            })
                        },
                        PairMaterializeOps {
                            sync_dir: |_: &super::super::super::DirAnchor, _: &Path| {
                                partial_sync_calls += 1;
                                Err(StoreError::Io {
                                    op: StoreIoOp::SyncDirectory,
                                    kind: StoreIoErrorKind::TimedOut,
                                })
                            },
                            truncate: truncate_and_sync_file,
                            remove: remove_path,
                        },
                    );
                assert_eq!(partial_sync_calls, 1);
                assert_eq!(
                    res_partial.err(),
                    Some(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::DirectorySync,
                    })
                );
                assert!(!partial_bundle.event_log_path().exists());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn refuses_split_and_preserves_replacement_logs_when_directory_is_replaced() {
            let checked = (|| -> Option<()> {
                // 1. Populated replacement + failing commit -> replacement logs stay intact!
                let root = TempSessionDir::new("dir-replace-populated").ok()?;
                let state = root.parent_path().join("state");
                let old = root.parent_path().join("old");
                let other = root.parent_path().join("other");
                fs::create_dir_all(&state).ok()?;
                fs::create_dir_all(&other).ok()?;
                let other_ev = b"{\"kind\":\"other-ev\"}\n";
                let other_ctx = b"{\"kind\":\"other-ctx\"}\n";
                fs::write(other.join(EVENT_LOG_FILE_NAME), other_ev).ok()?;
                fs::write(other.join(CONTEXT_LOG_FILE_NAME), other_ctx).ok()?;

                let bundle = SessionPersistence::open(&state).ok()?;
                let res = bundle.open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                    |_, _, _| Ok(()),
                    |canonical_dir, _| {
                        fs::rename(canonical_dir, &old)
                            .and_then(|()| fs::rename(&other, canonical_dir))
                            .map_err(map_io(StoreIoOp::RenameFile))?;
                        Err(io_err(StoreIoOp::WriteFile, StoreIoErrorKind::AlreadyExists))
                    },
                    |()| Ok(()),
                );
                assert_eq!(
                    res.err(),
                    Some(StoreError::RollbackFailed {
                        primary: None,
                        phase: StoreRollbackPhase::DirectoryIdentityCheck,
                    })
                );
                assert_eq!(
                    fs::read(state.join(EVENT_LOG_FILE_NAME)).ok().as_deref(),
                    Some(&other_ev[..])
                );
                assert_eq!(
                    fs::read(state.join(CONTEXT_LOG_FILE_NAME)).ok().as_deref(),
                    Some(&other_ctx[..])
                );
                assert!(old.join(EVENT_LOG_FILE_NAME).is_file());

                // 2. Empty replacement + succeeding commit -> fails closed, invokes
                //    rollback_commit, and surfaces rollback_commit errors cleanly!
                let root2 = TempSessionDir::new("dir-replace-empty").ok()?;
                let state2 = root2.parent_path().join("state2");
                let old2 = root2.parent_path().join("old2");
                let empty2 = root2.parent_path().join("empty2");
                fs::create_dir_all(&state2).ok()?;
                fs::create_dir_all(&empty2).ok()?;
                let bundle2 = SessionPersistence::open(&state2).ok()?;
                let mut rolled_back_commit = false;
                let res2 = bundle2
                    .open_session_logs_with_commit::<String, StoreError, _, _, _, &'static str>(
                        |_, _, _| Ok(()),
                        |canonical_dir, _| {
                            fs::rename(canonical_dir, &old2)
                                .and_then(|()| fs::rename(&empty2, canonical_dir))
                                .map_err(map_io(StoreIoOp::RenameFile))?;
                            Ok("artifact")
                        },
                        |token| {
                            assert_eq!(token, "artifact");
                            rolled_back_commit = true;
                            Err(io_err(StoreIoOp::RemoveFile, StoreIoErrorKind::PermissionDenied))
                        },
                    );
                assert!(rolled_back_commit);
                assert_eq!(
                    res2.err(),
                    Some(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::IdentityLost),
                        phase: StoreRollbackPhase::DirectoryIdentityCheck,
                    })
                );
                assert!(!state2.join(EVENT_LOG_FILE_NAME).exists());
                assert!(!state2.join(CONTEXT_LOG_FILE_NAME).exists());

                // 3. Directory replaced during guard -> fails closed before creating logs!
                let root3 = TempSessionDir::new("dir-replace-guard").ok()?;
                let state3 = root3.parent_path().join("state3");
                let old3 = root3.parent_path().join("old3");
                let empty3 = root3.parent_path().join("empty3");
                fs::create_dir_all(&state3).ok()?;
                fs::create_dir_all(&empty3).ok()?;
                let bundle3 = SessionPersistence::open(&state3).ok()?;
                let res3 = bundle3
                    .open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                        |canonical_dir, _, _| {
                            fs::rename(canonical_dir, &old3)
                                .and_then(|()| fs::rename(&empty3, canonical_dir))
                                .map_err(map_io(StoreIoOp::RenameFile))
                        },
                        |_, _| Ok(()),
                        |()| Ok(()),
                    );
                assert_eq!(
                    res3.err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory))
                );
                assert!(!state3.join(EVENT_LOG_FILE_NAME).exists());
                assert!(!state3.join(CONTEXT_LOG_FILE_NAME).exists());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn preserves_replaced_log_files_during_commit_rollback() {
            let checked = (|| -> Option<()> {
                // 1. Replacing event_log.jsonl inside the same dir during commit fails closed
                //    and preserves the replacement event_log while rolling back contexts.jsonl.
                let d1 = TempSessionDir::new("replace-ev-file").ok()?;
                let b1 = SessionPersistence::open(d1.path()).ok()?;
                let rep_ev = b"{\"replaced\":\"ev\"}\n";
                let r1 = b1.open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                    |_, _, _| Ok(()),
                    |dir, _| {
                        fs::remove_file(dir.join(EVENT_LOG_FILE_NAME))
                            .and_then(|()| fs::write(dir.join(EVENT_LOG_FILE_NAME), rep_ev))
                            .map_err(|err| StoreError::Io {
                                op: StoreIoOp::RemoveFile,
                                kind: StoreIoErrorKind::from_io_error_kind(err.kind()),
                            })
                    },
                    |()| Ok(()),
                );
                assert_eq!(
                    r1.err(),
                    Some(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::IdentityLost),
                        phase: StoreRollbackPhase::LogRollback,
                    })
                );
                assert_eq!(fs::read(b1.event_log_path()).ok().as_deref(), Some(&rep_ev[..]));
                assert!(!b1.context_log_path().exists());

                // 2. Replacing contexts.jsonl inside the same dir during commit fails closed
                //    and preserves the replacement contexts.jsonl while rolling back event_log.
                let d2 = TempSessionDir::new("replace-ctx-file").ok()?;
                let b2 = SessionPersistence::open(d2.path()).ok()?;
                let rep_ctx = b"{\"replaced\":\"ctx\"}\n";
                let r2 = b2.open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                    |_, _, _| Ok(()),
                    |dir, _| {
                        fs::remove_file(dir.join(CONTEXT_LOG_FILE_NAME))
                            .and_then(|()| fs::write(dir.join(CONTEXT_LOG_FILE_NAME), rep_ctx))
                            .map_err(|err| StoreError::Io {
                                op: StoreIoOp::RemoveFile,
                                kind: StoreIoErrorKind::from_io_error_kind(err.kind()),
                            })
                    },
                    |()| Ok(()),
                );
                assert_eq!(
                    r2.err(),
                    Some(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::IdentityLost),
                        phase: StoreRollbackPhase::LogRollback,
                    })
                );
                assert_eq!(fs::read(b2.context_log_path()).ok().as_deref(), Some(&rep_ctx[..]));
                assert!(!b2.event_log_path().exists());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn rollback_preserves_symlink_and_mid_rollback_replaced_directory() {
            let checked = (|| -> Option<()> {
                // 1. Pass 54 P1 #4a: replacing event_log.jsonl with a symlink pointing to the
                //    renamed original inode MUST fail identity check and preserve the symlink.
                let d3 = TempSessionDir::new("replace-ev-symlink").ok()?;
                let b3 = SessionPersistence::open(d3.path()).ok()?;
                let r3 = b3.open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                    |_, _, _| Ok(()),
                    |dir, _| {
                        let ev = dir.join(EVENT_LOG_FILE_NAME);
                        let moved = dir.join("event_log.orig");
                        fs::rename(&ev, &moved)
                            .and_then(|()| std::os::unix::fs::symlink(&moved, &ev))
                            .map_err(|err| StoreError::Io {
                                op: StoreIoOp::RenameFile,
                                kind: StoreIoErrorKind::from_io_error_kind(err.kind()),
                            })
                    },
                    |()| Ok(()),
                );
                assert_eq!(
                    r3.err(),
                    Some(StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::IdentityLost),
                        phase: StoreRollbackPhase::LogRollback,
                    })
                );
                assert!(fs::symlink_metadata(b3.event_log_path()).ok()?.file_type().is_symlink());
                assert!(b3.dir().join("event_log.orig").is_file());
                assert!(!b3.context_log_path().exists());

                // 2. Pass 54 P1 #4b: replacing the directory between event-log rollback unlink
                //    and context-log rollback unlink MUST preserve the replacement directory's
                //    contexts.jsonl while syncing the original DirAnchor for the unlinked event.
                let d4 = TempSessionDir::new("dir-swap-mid-rollback").ok()?;
                let state4 = d4.path().join("state");
                let old4 = d4.path().join("old");
                let other4 = d4.path().join("other");
                fs::create_dir_all(&state4).ok()?;
                fs::create_dir_all(&other4).ok()?;
                let other_ctx = b"{\"other\":\"mid-rollback-ctx\"}\n";
                fs::write(other4.join(CONTEXT_LOG_FILE_NAME), other_ctx).ok()?;
                let b4 = SessionPersistence::open(&state4).ok()?;
                let canonical4 = fs::canonicalize(&state4).ok()?;
                let mut sync_calls4 = 0usize;
                let r4 = b4
                    .open_session_logs_with_commit_ops::<String, StoreError, _, _, _, (), _, _, _, _>(
                        |_, _, _| Ok(()),
                        |_, _| {
                            Err(StoreError::Io {
                                op: StoreIoOp::WriteFile,
                                kind: StoreIoErrorKind::Interrupted,
                            })
                        },
                        |()| Ok(()),
                        super::super::super::PairMaterializeOps {
                            sync_dir: |anchor: &super::super::super::DirAnchor, d: &Path| {
                                sync_calls4 += 1;
                                anchor.sync_all(d)
                            },
                            truncate: super::super::super::truncate_and_sync_file,
                            remove: super::super::super::remove_path,
                        },
                        |p: &Path| {
                            fs::remove_file(p)?;
                            if p.file_name() == Some(std::ffi::OsStr::new(EVENT_LOG_FILE_NAME))
                            {
                                fs::rename(&canonical4, &old4)?;
                                fs::rename(&other4, &canonical4)?;
                            }
                            Ok(())
                        },
                    );
                assert_eq!(
                    r4.err(),
                    Some(StoreError::RollbackFailed {
                        primary: None,
                        phase: StoreRollbackPhase::DirectoryIdentityCheck,
                    })
                );
                assert_eq!(sync_calls4, 2);
                assert_eq!(
                    fs::read(state4.join(CONTEXT_LOG_FILE_NAME)).ok().as_deref(),
                    Some(&other_ctx[..])
                );
                assert!(!old4.join(EVENT_LOG_FILE_NAME).exists());
                assert!(old4.join(CONTEXT_LOG_FILE_NAME).is_file());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn covers_dir_anchor_and_single_event_rollback_identity_guards() {
            use super::super::super::{
                DirAnchor, PathIdentityCheck, canonicalize_and_anchor_dir_with, dir_identity_check,
                ensure_dir_identity_matches, ensure_locked_file_still_at_path_for_check,
                remove_path, rollback_single_event_error,
            };

            let checked = (|| -> Option<()> {
                let d3 = TempSessionDir::new("dir-anchor-helpers").ok()?;
                fs::create_dir_all(d3.path()).ok()?;
                let anchor = DirAnchor::open(d3.path()).ok()?;
                let meta_ok = fs::metadata(d3.path()).ok()?;
                assert_eq!(
                    dir_identity_check((0, 0), Ok(meta_ok), d3.path()),
                    Ok(PathIdentityCheck::Mismatch)
                );
                assert_eq!(
                    dir_identity_check(
                        (0, 0),
                        Err(io::Error::new(io::ErrorKind::NotFound, "missing")),
                        d3.path(),
                    ),
                    Ok(PathIdentityCheck::Missing)
                );
                assert_eq!(
                    dir_identity_check(
                        (0, 0),
                        Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
                        d3.path(),
                    ),
                    Err(io_err(StoreIoOp::InspectDirectory, StoreIoErrorKind::PermissionDenied))
                );
                let dir_err = io_err(StoreIoOp::InspectDirectory, StoreIoErrorKind::Interrupted);
                assert_eq!(ensure_dir_identity_matches(Err(dir_err), d3.path()), Err(dir_err));
                let file_err = io_err(StoreIoOp::InspectFile, StoreIoErrorKind::TimedOut);
                assert_eq!(
                    ensure_locked_file_still_at_path_for_check(Err(file_err), d3.path()),
                    Err(file_err)
                );
                assert!(DirAnchor::open(&d3.path().join("missing")).is_err());
                assert!(
                    DirAnchor::open_with(d3.path(), File::open, |_| {
                        Err(io::Error::other("meta err"))
                    })
                    .is_err()
                );
                assert!(
                    canonicalize_and_anchor_dir_with(&d3.path().join("missing"), DirAnchor::open)
                        .is_err()
                );
                assert!(
                    canonicalize_and_anchor_dir_with(d3.path(), |_| {
                        Err(io_err(StoreIoOp::OpenDirectory, StoreIoErrorKind::Interrupted))
                    })
                    .is_err()
                );

                let ev_path = d3.path().join(EVENT_LOG_FILE_NAME);
                let ev_file = File::create(&ev_path).ok()?;
                fs::remove_file(&ev_path).ok()?;
                let mut rm = remove_path;
                let mut sd = DirAnchor::sync_all;
                let primary_err = io_err(StoreIoOp::WriteFile, StoreIoErrorKind::Interrupted);
                let res_missing = rollback_single_event_error(
                    &anchor,
                    d3.path(),
                    &ev_file,
                    &ev_path,
                    primary_err,
                    &mut rm,
                    &mut sd,
                );
                assert_eq!(res_missing, primary_err);
                let other_dir = d3.parent_path().join("other-anchor");
                fs::create_dir_all(&other_dir).ok()?;
                let res_wrong_dir = rollback_single_event_error(
                    &anchor,
                    &other_dir,
                    &ev_file,
                    &other_dir.join(EVENT_LOG_FILE_NAME),
                    primary_err,
                    &mut rm,
                    &mut sd,
                );
                assert_eq!(
                    res_wrong_dir,
                    StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::DirectoryIdentityCheck,
                    }
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn dir_anchor_lock_serializes_concurrent_publication() {
            use std::sync::mpsc;
            use std::time::Duration;

            let checked = (|| -> Option<()> {
                let d = TempSessionDir::new("dir-anchor-lock-serializes").ok()?;
                fs::create_dir_all(d.path()).ok()?;

                // 1. Holding an exclusive OS lock on the directory blocks concurrent publication
                //    until released, proving directory-entry serialization across anchors.
                let holder = File::open(d.path()).ok()?;
                holder.lock().ok()?;
                let target_path = d.path().join("serialized.jsonl");
                let thread_target = target_path.clone();
                let (entered_tx, entered_rx) = mpsc::channel();
                let (done_tx, done_rx) = mpsc::channel();
                let handle = std::thread::spawn(move || {
                    let res = LockedFile::create_new_locked_with_hook(&thread_target, |_| {
                        let _ = entered_tx.send(());
                    });
                    let _ = done_tx.send(res.is_ok());
                });
                assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                assert_eq!(
                    done_rx.recv_timeout(Duration::from_millis(50)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                assert!(!target_path.exists());
                drop(holder);
                assert_eq!(done_rx.recv_timeout(Duration::from_secs(5)), Ok(true));
                assert!(handle.join().is_ok());
                assert!(target_path.is_file());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn dir_anchor_lock_surfaces_errors_across_publication_and_rollback() {
            use super::super::super::{
                DirAnchor, remove_path, rollback_published_log_error, rollback_single_event_error,
            };

            let checked = (|| -> Option<()> {
                let d = TempSessionDir::new("dir-anchor-lock-errors").ok()?;
                fs::create_dir_all(d.path()).ok()?;

                // Cover lock_exclusive error propagation across publication & rollback helpers.
                let anchor = DirAnchor::open(d.path()).ok()?;
                let mut rm = remove_path;
                let mut sd = DirAnchor::sync_all;

                let lock_err_path = d.path().join("lock_err.jsonl");
                anchor.arm_lock_error();
                assert_eq!(
                    LockedFile::create_new_locked_in_dir(
                        &anchor,
                        d.path(),
                        &lock_err_path,
                        &crate::temp_id::OsTempIdPort::new(),
                    )
                    .err(),
                    Some(StoreError::Io {
                        op: StoreIoOp::LockDirectory,
                        kind: StoreIoErrorKind::Other,
                    })
                );
                assert!(!lock_err_path.exists());

                // Clean up leftover temp file from lock failure before proceeding.
                for entry in fs::read_dir(d.path()).ok()?.flatten() {
                    if entry.file_name().to_string_lossy().starts_with(".lock_err.jsonl.tmp.") {
                        fs::remove_file(entry.path()).ok()?;
                    }
                }

                // Lock failure during temp cleanup on file-lock error in create_new_locked_in_dir.
                let cleanup_lock_path = d.path().join("cleanup_lock.jsonl");
                anchor.arm_lock_error();
                assert!(matches!(
                    LockedFile::create_new_locked_in_dir_result_with_ops(
                        &anchor,
                        d.path(),
                        &cleanup_lock_path,
                        &crate::temp_id::OsTempIdPort::new(),
                        &mut |_| {},
                        &mut |_, _| Err(StoreError::LockHeld),
                        &mut super::super::super::hard_link_path,
                        &mut rm,
                    ),
                    Err(super::super::super::CreateLockedError::Fatal(
                        StoreError::RollbackFailed {
                            primary: Some(StoreErrorKind::LockHeld),
                            phase: StoreRollbackPhase::LockDirectory,
                        }
                    ))
                ));

                let single_path = d.path().join("single_lock_err.jsonl");
                let single_file = File::create(&single_path).ok()?;
                let primary_io = StoreError::Io {
                    op: StoreIoOp::WriteFile,
                    kind: StoreIoErrorKind::Interrupted,
                };
                anchor.arm_lock_error();
                assert_eq!(
                    rollback_single_event_error(
                        &anchor,
                        d.path(),
                        &single_file,
                        &single_path,
                        primary_io,
                        &mut rm,
                        &mut sd,
                    ),
                    StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::LockDirectory,
                    }
                );

                anchor.arm_lock_error();
                assert_eq!(
                    rollback_published_log_error(
                        &anchor,
                        d.path(),
                        &single_file,
                        &single_path,
                        primary_io,
                        &mut rm,
                        &mut sd,
                    ),
                    StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::LockDirectory,
                    }
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn dir_anchor_lock_surfaces_errors_during_finalize_and_pair_rollback() {
            use super::super::super::{
                DirAnchor, MaterializedLogPair, PathIdentityCheck,
                finalize_published_locked_file_with, remove_path,
            };

            let checked = (|| -> Option<()> {
                let d = TempSessionDir::new("dir-anchor-lock-pair-errors").ok()?;
                fs::create_dir_all(d.path()).ok()?;
                let anchor = DirAnchor::open(d.path()).ok()?;
                let mut rm = remove_path;
                let mut sd = DirAnchor::sync_all;

                let fin_path = d.path().join("fin_lock_err.jsonl");
                let fin_locked = LockedFile::create_new_locked(&fin_path).ok()?;
                anchor.arm_lock_error();
                assert_eq!(
                    finalize_published_locked_file_with(
                        &anchor,
                        d.path(),
                        fin_locked,
                        Ok(PathIdentityCheck::Matches),
                        Ok(PathIdentityCheck::Matches),
                        &fin_path,
                        &mut rm,
                        &mut sd,
                    )
                    .err(),
                    Some(StoreError::Io {
                        op: StoreIoOp::LockDirectory,
                        kind: StoreIoErrorKind::Other,
                    })
                );

                let ev_path = d.path().join("pair_ev.jsonl");
                let ctx_path = d.path().join("pair_ctx.jsonl");
                let pair = MaterializedLogPair {
                    event_file: LockedFile::create_new_locked(&ev_path).ok()?,
                    context_file: LockedFile::create_new_locked(&ctx_path).ok()?,
                    created_event: true,
                    created_context: true,
                };
                anchor.arm_lock_error();
                assert_eq!(
                    pair.rollback_created_with(
                        &anchor,
                        d.path(),
                        &ev_path,
                        &ctx_path,
                        &mut rm,
                        &mut sd,
                    ),
                    Err(StoreRollbackPhase::LockDirectory)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn dir_anchor_sync_all_syncs_retained_handle_and_maps_errors() {
            use super::super::super::DirAnchor;

            let checked = (|| -> Option<()> {
                let d3 = TempSessionDir::new("dir-anchor-sync-all").ok()?;
                fs::create_dir_all(d3.path()).ok()?;
                let anchor = DirAnchor::open(d3.path()).ok()?;
                assert_eq!(
                    anchor.sync_all_with(d3.path(), |_| Err(io::Error::other("fd sync fail"))),
                    Err(StoreError::Io {
                        op: StoreIoOp::SyncDirectory,
                        kind: StoreIoErrorKind::Other,
                    })
                );
                let vanished_dir = d3.parent_path().join("vanished-after-open");
                fs::create_dir_all(&vanished_dir).ok()?;
                let vanished_anchor = DirAnchor::open(&vanished_dir).ok()?;
                fs::remove_dir(&vanished_dir).ok()?;
                assert_eq!(vanished_anchor.sync_all(&vanished_dir), Ok(()));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn covers_create_new_locked_parent_dir_anchor_and_rollback_sync() {
            use super::super::super::{DirAnchor, remove_path, rollback_published_log_error};

            let checked = (|| -> Option<()> {
                let d3 = TempSessionDir::new("create-parent-anchor").ok()?;
                fs::create_dir_all(d3.path()).ok()?;
                let anchor = DirAnchor::open(d3.path()).ok()?;
                let other_dir = d3.parent_path().join("other-parent-anchor");
                fs::create_dir_all(&other_dir).ok()?;
                let mut rm = remove_path;
                let mut sd = DirAnchor::sync_all;

                let pub_path = d3.path().join("pub_rb.jsonl");
                let pub_file = File::create(&pub_path).ok()?;
                let primary_err = io_err(StoreIoOp::WriteFile, StoreIoErrorKind::Interrupted);
                let res_pub_sync = rollback_published_log_error(
                    &anchor,
                    d3.path(),
                    &pub_file,
                    &pub_path,
                    primary_err,
                    &mut rm,
                    &mut |_: &DirAnchor, _: &Path| {
                        Err(io_err(StoreIoOp::SyncDirectory, StoreIoErrorKind::TimedOut))
                    },
                );
                assert_eq!(
                    res_pub_sync,
                    StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::DirectorySync,
                    }
                );
                assert_eq!(
                    rollback_published_log_error(
                        &anchor,
                        d3.path(),
                        &pub_file,
                        &pub_path,
                        primary_err,
                        &mut rm,
                        &mut sd,
                    ),
                    primary_err
                );
                let res_pub_dir = rollback_published_log_error(
                    &anchor,
                    &other_dir,
                    &pub_file,
                    &other_dir.join("pub_rb.jsonl"),
                    primary_err,
                    &mut rm,
                    &mut sd,
                );
                assert_eq!(
                    res_pub_dir,
                    StoreError::RollbackFailed {
                        primary: Some(StoreErrorKind::Io),
                        phase: StoreRollbackPhase::DirectoryIdentityCheck,
                    }
                );

                // 1. Pass 54 P1 #3: replacing the parent directory before publication MUST
                //    leave BOTH the replacement dir's temp file AND its absent event_log
                //    completely untouched!
                let swap_state = d3.parent_path().join("create-swap-state");
                let swap_old = d3.parent_path().join("create-swap-old");
                let swap_other = d3.parent_path().join("create-swap-other");
                fs::create_dir_all(&swap_state).ok()?;
                fs::create_dir_all(&swap_other).ok()?;
                let swap_target = swap_state.join(EVENT_LOG_FILE_NAME);
                let mut captured_tmp_name: Option<std::ffi::OsString> = None;
                let res_swap = LockedFile::create_new_locked_with_hook(&swap_target, |tmp_path| {
                    if let Some(name) = tmp_path.file_name() {
                        captured_tmp_name = Some(name.to_os_string());
                        drop(fs::write(swap_other.join(name), b"other-tmp"));
                    }
                    drop(fs::rename(&swap_state, &swap_old));
                    drop(fs::rename(&swap_other, &swap_state));
                });
                assert_eq!(
                    res_swap.err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory))
                );
                assert!(!swap_target.exists());
                let swap_tmp_name = captured_tmp_name?;
                assert_eq!(
                    fs::read(swap_state.join(&swap_tmp_name)).ok().as_deref(),
                    Some(&b"other-tmp"[..])
                );

                let pre_ev_dir = TempSessionDir::new("existing-ev-raced-ctx").ok()?;
                let pre_ev_bundle = SessionPersistence::open(pre_ev_dir.path()).ok()?;
                fs::write(pre_ev_bundle.event_log_path(), b"").ok()?;
                let pre_ctx = pre_ev_bundle.context_log_path();
                let res_pre =
                    pre_ev_bundle.open_session_logs_with_guard::<String, StoreError, _>(|_, _| {
                        fs::write(&pre_ctx, b"raced").map_err(|err| StoreError::Io {
                            op: StoreIoOp::WriteFile,
                            kind: StoreIoErrorKind::from_io_error_kind(err.kind()),
                        })
                    });
                assert!(res_pre.is_err());
                assert!(pre_ev_bundle.event_log_path().is_file());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

mod file_context_log {
    use super::*;

    mod open {
        use std::io::Write as _;

        use super::*;

        #[test]
        fn context_log_line_decoder_rejects_malformed_shapes_and_invalid_field_types() {
            use super::super::super::wire::ContextLogLine;

            assert!(serde_json::from_str::<ContextLogLine<String>>(r#"{"kind":123}"#).is_err());
            assert!(serde_json::from_str::<ContextLogLine<String>>(r"[1,2]").is_err());
            assert!(
                serde_json::from_str::<ContextLogLine<String>>(r#"{"kind":"entry",123:1}"#)
                    .is_err()
            );
            assert!(
                serde_json::from_str::<ContextLogLine<String>>(
                    r#"{"kind":"entry","id":"bad","context":[]}"#,
                )
                .is_err()
            );
            assert!(
                serde_json::from_str::<ContextLogLine<String>>(
                    r#"{"kind":"entry","id":1,"context":"bad"}"#,
                )
                .is_err()
            );
            assert!(
                serde_json::from_str::<ContextLogLine<String>>(
                    r#"{"kind":"watermark","next_id":"bad"}"#,
                )
                .is_err()
            );
            assert!(
                serde_json::from_str::<ContextLogLine<String>>(
                    r#"{"kind":"entry","id":1,"context":[],"extra":true}"#,
                )
                .is_err()
            );
            assert!(
                serde_json::from_str::<ContextLogLine<String>>(
                    r#"{"kind":"watermark","next_id":1,"extra":true}"#,
                )
                .is_err()
            );
            assert!(
                serde_json::from_str::<ContextLogLine<String>>(r#"{"kind":"unknown"}"#).is_err()
            );
            assert!(serde_json::from_str::<ContextLogLine<String>>(r#"{"id":1}"#).is_err());
        }

        #[test]
        fn opens_replays_truncates_torn_tail_and_rejects_lock_contention() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("context-open-isolated").ok()?;
                assert_eq!(
                    FileContextLog::<String>::open("").err(),
                    Some(StoreError::InvalidPath(StorePathError::EmptyPath))
                );

                let blocker = TempSessionDir::new("context-open-dir-blocker").ok()?;
                fs::create_dir_all(blocker.path().join(CONTEXT_LOG_FILE_NAME)).ok()?;
                assert!(matches!(
                    FileContextLog::<String>::open(blocker.path()),
                    Err(StoreError::Io { .. } | StoreError::InvalidPath(_))
                ));

                let (mut log, mut store) = FileContextLog::<String>::open(dir.path()).ok()?;
                assert_eq!(
                    FileContextLog::<String>::open(dir.path()).err(),
                    Some(StoreError::LockHeld)
                );
                let c1 = Context::try_new(vec!["goal".to_owned()]).ok()?;
                let id1 = store
                    .intern_with_persist(c1.clone(), |id, c| log.persist_context(id, c))
                    .ok()?
                    .ok()?;
                assert_eq!(id1, ContextId::const_new::<1>());
                let log_path = log.path().to_path_buf();
                drop(log);

                let clean_bytes = fs::read(&log_path).ok()?;
                let mut f = fs::OpenOptions::new().append(true).open(&log_path).ok()?;
                f.write_all(b"{\"kind\":\"entry\",\"torn").ok()?;
                drop(f);
                assert!(fs::read(&log_path).ok()?.len() > clean_bytes.len());

                let (reopened_log, reopened_store) =
                    FileContextLog::<String>::open(dir.path()).ok()?;
                assert_eq!(reopened_store.get(id1), Some(&c1));
                drop(reopened_log);
                assert_eq!(fs::read(&log_path).ok()?, clean_bytes);

                let corrupt_dir = TempSessionDir::new("context-open-corrupt").ok()?;
                fs::create_dir_all(corrupt_dir.path()).ok()?;
                fs::write(corrupt_dir.path().join(CONTEXT_LOG_FILE_NAME), b"{corrupt\n").ok()?;
                assert_eq!(
                    FileContextLog::<String>::open(corrupt_dir.path()).err(),
                    Some(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::ContextLog,
                        reason: CorruptLogReason::MalformedJson,
                        line: Some(1),
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(unix)]
        #[test]
        fn open_retains_dir_anchor_for_sync_and_final_verification() {
            let checked = (|| -> Option<()> {
                // 1. Retained DirAnchor sync error fails closed cleanly.
                let dir_sync = TempSessionDir::new("ctx-standalone-sync-err").ok()?;
                let ctx_sync_err = StoreError::Io {
                    op: StoreIoOp::SyncDirectory,
                    kind: StoreIoErrorKind::Interrupted,
                };
                assert_eq!(
                    FileContextLog::<String>::open_with_ops(
                        dir_sync.path(),
                        |_, _| Err(ctx_sync_err),
                        |_| {},
                    )
                    .err(),
                    Some(ctx_sync_err)
                );

                // 2. Replacing contexts.jsonl before torn-tail truncation fails closed without
                //    truncating the replacement file.
                let dir_torn = TempSessionDir::new("ctx-standalone-torn-replace").ok()?;
                let (log, _) = FileContextLog::<String>::open(dir_torn.path()).ok()?;
                drop(log);
                let ctx_path = dir_torn.path().join(CONTEXT_LOG_FILE_NAME);
                let mut f = fs::OpenOptions::new().append(true).open(&ctx_path).ok()?;
                f.write_all(b"{\"kind\":\"entry\",\"torn").ok()?;
                drop(f);
                let replacement = b"replacement-context-bytes";
                let res_torn = FileContextLog::<String>::open_with_ops(
                    dir_torn.path(),
                    super::super::super::DirAnchor::sync_all,
                    |canonical_dir| {
                        let p = canonical_dir.join(CONTEXT_LOG_FILE_NAME);
                        drop(fs::remove_file(&p));
                        drop(fs::write(&p, replacement));
                    },
                );
                assert_eq!(
                    res_torn.err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile))
                );
                assert_eq!(fs::read(&ctx_path).ok().as_deref(), Some(&replacement[..]));

                // 3. Swapping the session directory before final return fails closed.
                let dir_swap = TempSessionDir::new("ctx-standalone-final-swap").ok()?;
                let state = dir_swap.parent_path().join("ctx-swap-state");
                let old = dir_swap.parent_path().join("ctx-swap-old");
                let other = dir_swap.parent_path().join("ctx-swap-other");
                fs::create_dir_all(&state).ok()?;
                fs::create_dir_all(&other).ok()?;
                let res_swap = FileContextLog::<String>::open_with_ops(
                    &state,
                    super::super::super::DirAnchor::sync_all,
                    |canonical_dir| {
                        drop(fs::rename(canonical_dir, &old));
                        drop(fs::rename(&other, canonical_dir));
                    },
                );
                assert_eq!(
                    res_swap.err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_oversized_raw_entry_before_parsing_later_lines() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("context-log-open-early-byte-reject").ok()?;
                fs::create_dir_all(dir.path()).ok()?;
                let path = dir.path().join(CONTEXT_LOG_FILE_NAME);
                let five_mib = "a".repeat(5 * 1024 * 1024);
                let line1 = format!(r#"{{"kind":"entry","id":1,"context":["{five_mib}"]}}"#);
                let payload = format!("{line1}\n{{malformed-line-2\n");
                fs::write(&path, payload).ok()?;

                let open_err = FileContextLog::<String>::open(dir.path());
                assert_eq!(
                    open_err.err(),
                    Some(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::ContextLog,
                        reason: CorruptLogReason::MalformedJson,
                        line: Some(1),
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    #[test]
    fn appends_entries_preserves_watermarks_and_scales_past_100_4kib_steps() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("context-log-roundtrip").ok()?;
            let (mut log, store) = FileContextLog::<String>::open(dir.path()).ok()?;
            assert_ne!(format!("{log:?}"), "");
            assert_eq!(log.dir(), dir.path());
            assert_eq!(log.path(), dir.path().join(CONTEXT_LOG_FILE_NAME));
            assert!(log.is_empty());
            assert_eq!(log.len(), 0);
            assert!(!log.is_poisoned());
            assert!(store.is_empty());

            // Persist an explicit watermark on an empty log and verify reopen preserves it.
            assert_eq!(log.persist_watermark(Some(ContextId::const_new::<7>())), Ok(()));
            drop(log);
            let (mut log, mut store) = FileContextLog::<String>::open(dir.path()).ok()?;
            assert!(store.is_empty());
            assert_eq!(store.next_id(), Some(ContextId::const_new::<7>()));

            // Append 100 sequential 4 KiB steps in O(1) per step; watermark advances past 7.
            let mut current = Context::<String>::empty();
            let chunk = "y".repeat(4096);
            for _ in 0..100 {
                current = current.extend(core::slice::from_ref(&chunk)).ok()?;
                let _ = store
                    .intern_with_persist(current.clone(), |id, c| log.persist_context(id, c))
                    .ok()?
                    .ok()?;
            }
            assert_eq!(log.len(), 100);
            assert!(!log.is_empty());
            drop(log);

            let (reopened_log, reopened_store) = FileContextLog::<String>::open(dir.path()).ok()?;
            assert_eq!(reopened_log.len(), 100);
            assert_eq!(reopened_store.len(), 100);
            assert_eq!(reopened_store.next_id(), Some(ContextId::const_new::<107>()));
            assert_eq!(reopened_store.get(ContextId::const_new::<106>()), Some(&current));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn enforces_lock_caps_rollback_poisoning_and_corrupt_replay_checks() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("context-log-errors").ok()?;
            assert_eq!(
                FileContextLog::<String>::open("").err(),
                Some(StoreError::InvalidPath(StorePathError::EmptyPath))
            );
            let dir_as_file = TempSessionDir::new("context-log-dir-blocker").ok()?;
            fs::create_dir_all(dir_as_file.path().join(CONTEXT_LOG_FILE_NAME)).ok()?;
            assert!(matches!(
                FileContextLog::<String>::open(dir_as_file.path()),
                Err(StoreError::Io { .. } | StoreError::InvalidPath(_))
            ));

            // Exclusive OS lock rejects concurrent writers.
            let (mut log, _) = FileContextLog::<String>::open(dir.path()).ok()?;
            assert_eq!(
                FileContextLog::<String>::open(dir.path()).err(),
                Some(StoreError::LockHeld)
            );

            let c1 = Context::try_new(vec!["a".to_owned()]).ok()?;
            let c2 = Context::try_new(vec!["b".to_owned()]).ok()?;
            assert_eq!(log.persist_context(ContextId::const_new::<1>(), &c1), Ok(()));
            // Duplicate ID fails closed.
            assert_eq!(
                log.persist_context(ContextId::const_new::<1>(), &c1),
                Err(StoreError::ContextIntegrity(StoreContextIntegrityError::DuplicateContextId(
                    ContextId::const_new::<1>(),
                )))
            );

            // Entry count cap, line count cap, and line byte cap fail closed before writing.
            log.max_entries = 1;
            assert_eq!(
                log.persist_context(ContextId::const_new::<2>(), &c2),
                Err(StoreError::CapacityExceeded {
                    resource: StoreCapacityResource::ContextLogEntries,
                    limit: 1,
                })
            );
            log.max_entries = super::super::MAX_CONTEXT_LOG_ENTRIES;
            log.max_lines = 1;
            assert_eq!(
                log.persist_context(ContextId::const_new::<2>(), &c2),
                Err(StoreError::CapacityExceeded {
                    resource: StoreCapacityResource::ContextLogLines,
                    limit: 1,
                })
            );
            assert_eq!(
                log.persist_watermark(Some(ContextId::const_new::<9>())),
                Err(StoreError::CapacityExceeded {
                    resource: StoreCapacityResource::ContextLogLines,
                    limit: 1,
                })
            );
            log.max_lines = super::super::MAX_CONTEXT_LOG_LINES;
            log.max_line_bytes = 8;
            assert!(matches!(
                log.persist_context(ContextId::const_new::<2>(), &c2),
                Err(StoreError::RecordTooLarge { limit: 8, .. })
            ));
            assert!(matches!(
                log.persist_watermark(Some(ContextId::const_new::<9>())),
                Err(StoreError::RecordTooLarge { limit: 8, .. })
            ));
            log.max_line_bytes = super::super::MAX_CONTEXT_LOG_LINE_BYTES;

            // Simulated partial write + sync failure rolls back cleanly without poisoning.
            let len_before = fs::metadata(log.path()).ok()?.len();
            assert_eq!(
                log.log.append_by(12, |f| {
                    use std::io::Write as _;
                    f.write_all(b"{\"partial\":")?;
                    Err(std::io::Error::other("sync fail"))
                }),
                Err(StoreError::Io { op: StoreIoOp::WriteFile, kind: StoreIoErrorKind::Other })
            );
            assert!(!log.is_poisoned());
            assert_eq!(fs::metadata(log.path()).ok()?.len(), len_before);

            // Failed write + failed rollback poisons the context log permanently.
            let log_path = log.path().to_path_buf();
            log.log.replace_file(LockedFile::unchecked(File::open(&log_path).ok()?));
            assert_eq!(
                log.persist_watermark(Some(ContextId::const_new::<9>())),
                Err(StoreError::Poisoned(StoreKind::ContextLog))
            );
            assert!(log.is_poisoned());
            assert_eq!(
                log.persist_context(ContextId::const_new::<2>(), &c2),
                Err(StoreError::Poisoned(StoreKind::ContextLog))
            );
            assert_eq!(
                log.persist_watermark(None),
                Err(StoreError::Poisoned(StoreKind::ContextLog))
            );
            drop(log);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn enforces_replay_caps_and_watermark_edge_cases() {
        let checked = (|| -> Option<()> {
            // Corrupt contexts.jsonl fails FileContextLog::open closed.
            let corrupt_dir = TempSessionDir::new("context-log-corrupt-open").ok()?;
            fs::create_dir_all(corrupt_dir.path()).ok()?;
            fs::write(corrupt_dir.path().join(CONTEXT_LOG_FILE_NAME), b"{corrupt\n").ok()?;
            assert_eq!(
                FileContextLog::<String>::open(corrupt_dir.path()).err(),
                Some(StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::ContextLog,
                    reason: CorruptLogReason::MalformedJson,
                    line: Some(1),
                })
            );

            // Corrupt, truncated, unknown field, duplicate ID, entry cap, and watermark flood fail replay closed.
            let p = Path::new(CONTEXT_LOG_FILE_NAME);
            for raw in [
                &b"{bad\n"[..],
                br#"{"kind":"watermark","next_id":1}"#,
                br#"{"kind":"watermark","next_id":1,"extra":true}
"#,
                br#"{"kind":"entry","id":1,"context":["a"]}
{"kind":"entry","id":1,"context":["b"]}
"#,
            ] {
                assert!(matches!(
                    parse_context_log_reader::<_, String>(Cursor::new(raw), p, 1024, 16, 32),
                    Err(StoreError::CorruptLog { artifact: PersistedArtifactKind::ContextLog, .. })
                ));
            }
            assert_eq!(
                parse_context_log_reader::<_, String>(
                    Cursor::new(
                        br#"{"kind":"entry","id":1,"context":["a"]}
{"kind":"entry","id":2,"context":["b"]}
"#
                    ),
                    p,
                    1024,
                    1,
                    32,
                )
                .err(),
                Some(StoreError::CapacityExceeded {
                    resource: StoreCapacityResource::ContextLogEntries,
                    limit: 1,
                })
            );
            assert_eq!(
                parse_context_log_reader::<_, String>(
                    Cursor::new(
                        br#"{"kind":"watermark","next_id":1}
{"kind":"watermark","next_id":2}
"#
                    ),
                    p,
                    1024,
                    16,
                    1,
                )
                .err(),
                Some(StoreError::CapacityExceeded {
                    resource: StoreCapacityResource::ContextLogLines,
                    limit: 1,
                })
            );

            // Watermark > max_id and exhausted watermark (None) with existing entries restore cleanly.
            let above_replayed = parse_context_log_reader::<_, String>(
                Cursor::new(
                    br#"{"kind":"entry","id":1,"context":["a"]}
{"kind":"watermark","next_id":10}
"#,
                ),
                p,
                1024,
                16,
                32,
            )
            .ok()?;
            assert_eq!(above_replayed.store.next_id(), Some(ContextId::const_new::<10>()));
            let none_replayed = parse_context_log_reader::<_, String>(
                Cursor::new(
                    br#"{"kind":"entry","id":1,"context":["a"]}
{"kind":"watermark","next_id":null}
"#,
                ),
                p,
                1024,
                16,
                32,
            )
            .ok()?;
            assert_eq!(none_replayed.store.next_id(), None);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[derive(Clone, PartialEq, Eq, Hash, serde::Deserialize)]
    struct FailSerializeItem;

    impl symbiote_context::ContextItemBytes for FailSerializeItem {
        fn context_item_bytes(&self) -> usize {
            0
        }

        fn feed_canonical_bytes(&self, _sink: &mut dyn FnMut(&[u8])) {}
    }

    impl serde::Serialize for FailSerializeItem {
        fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("injected serialize failure"))
        }
    }

    #[test]
    fn enforces_write_side_context_bijection_and_reopen_parity() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("context-log-write-bijection").ok()?;
            let (mut log, _) = FileContextLog::<String>::open(dir.path()).ok()?;

            let c1 = Context::try_new(vec!["alpha".to_owned(), "beta".to_owned()]).ok()?;
            let c2 = Context::try_new(vec!["alpha".to_owned(), "gamma".to_owned()]).ok()?;
            let id1 = ContextId::const_new::<1>();
            let id2 = ContextId::const_new::<2>();
            let id3 = ContextId::const_new::<3>();

            assert_eq!(log.persist_context(id1, &c1), Ok(()));
            assert_eq!(log.ensure_persisted(id1, &c1), Ok(()));
            assert_eq!(
                log.ensure_persisted(id1, &c2),
                Err(StoreError::ContextIntegrity(StoreContextIntegrityError::ContextMismatch(id1)))
            );
            assert_eq!(
                log.ensure_persisted(id2, &c2),
                Err(StoreError::ContextIntegrity(
                    StoreContextIntegrityError::MissingDurableContext(id2)
                ))
            );
            let len_after_first = fs::metadata(log.path()).ok()?.len();

            // Direct write of identical Context under a distinct ContextId fails closed before appending.
            assert_eq!(
                log.persist_context(id2, &c1),
                Err(StoreError::ContextIntegrity(
                    StoreContextIntegrityError::DuplicateContextValue { existing: id1 }
                ))
            );
            assert_eq!(log.len(), 1);
            assert_eq!(fs::metadata(log.path()).ok()?.len(), len_after_first);

            // Typed serialization failure fails closed before writing.
            let bad_dir = TempSessionDir::new("context-log-bad-ser").ok()?;
            let (mut bad_log, _) =
                FileContextLog::<FailSerializeItem>::open(bad_dir.path()).ok()?;
            let bad_ctx = Context::try_new(vec![FailSerializeItem]).ok()?;
            assert_eq!(
                bad_log.persist_context(id1, &bad_ctx),
                Err(StoreError::InvalidRecord(InvalidRecordReason::SerializationFailed))
            );
            assert_eq!(bad_log.len(), 0);
            drop(bad_log);

            // Distinct Context still appends and reopens cleanly.
            assert_eq!(log.persist_context(id2, &c2), Ok(()));
            drop(log);

            let (mut reopened_log, reopened_store) =
                FileContextLog::<String>::open(dir.path()).ok()?;
            assert_eq!(reopened_log.len(), 2);
            assert_eq!(reopened_store.get(id1), Some(&c1));
            assert_eq!(reopened_store.get(id2), Some(&c2));
            assert_eq!(reopened_store.find_id(&c1), Some(id1));
            assert_eq!(reopened_store.find_id(&c2), Some(id2));

            // Reopened log still enforces write-side bijection against previously persisted entries.
            let len_before_reopened_dup = fs::metadata(reopened_log.path()).ok()?.len();
            assert_eq!(
                reopened_log.persist_context(id3, &c1),
                Err(StoreError::ContextIntegrity(
                    StoreContextIntegrityError::DuplicateContextValue { existing: id1 }
                ))
            );
            assert_eq!(reopened_log.len(), 2);
            assert_eq!(fs::metadata(reopened_log.path()).ok()?.len(), len_before_reopened_dup);
            drop(reopened_log);

            // Non-canonical whitespace on disk still canonicalizes on open and rejects duplicates.
            let spaced_dir = TempSessionDir::new("context-log-spaced-bijection").ok()?;
            fs::create_dir_all(spaced_dir.path()).ok()?;
            fs::write(
                spaced_dir.path().join(CONTEXT_LOG_FILE_NAME),
                b"{ \"kind\" : \"entry\" , \"id\" : 1 , \"context\" : [ \"alpha\" , \"beta\" ] }\n",
            )
            .ok()?;
            let (mut spaced_log, spaced_store) =
                FileContextLog::<String>::open(spaced_dir.path()).ok()?;
            assert_eq!(spaced_store.get(id1), Some(&c1));
            assert_eq!(
                spaced_log.persist_context(id2, &c1),
                Err(StoreError::ContextIntegrity(
                    StoreContextIntegrityError::DuplicateContextValue { existing: id1 }
                ))
            );
            drop(spaced_log);

            // Final reopen parity check.
            let (final_log, final_store) = FileContextLog::<String>::open(dir.path()).ok()?;
            assert_eq!(final_log.len(), 2);
            assert_eq!(final_store, reopened_store);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
    #[serde(transparent)]
    struct TestJsonValue(serde_json::Value);

    impl symbiote_context::ContextItemBytes for TestJsonValue {
        fn context_item_bytes(&self) -> usize {
            self.0.to_string().len()
        }

        fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
            self.0.to_string().feed_canonical_bytes(sink);
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
    #[serde(transparent)]
    struct TestMarking(symbiote_petri::Marking<u8>);

    impl symbiote_context::ContextItemBytes for TestMarking {
        fn context_item_bytes(&self) -> usize {
            self.0.total_tokens()
        }

        fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
            self.0.total_tokens().feed_canonical_bytes(sink);
        }
    }

    #[test]
    fn enforces_value_equality_bijection_and_streaming_round_trip_for_generic_items() {
        let checked = (|| -> Option<()> {
            let id1 = ContextId::const_new::<1>();
            let id2 = ContextId::const_new::<2>();

            // 1. Signed zero serde_json::Value: [0.0] and [-0.0] compare equal in Rust Eq
            //    despite distinct JSON bytes and must be rejected as duplicate values.
            let zero_dir = TempSessionDir::new("context-log-signed-zero").ok()?;
            let (mut zero_log, _) = FileContextLog::<TestJsonValue>::open(zero_dir.path()).ok()?;
            let pos_zero = Context::try_new(vec![TestJsonValue(serde_json::json!(0.0))]).ok()?;
            let neg_zero = Context::try_new(vec![TestJsonValue(serde_json::json!(-0.0))]).ok()?;
            assert_eq!(pos_zero, neg_zero);
            assert_eq!(zero_log.persist_context(id1, &pos_zero), Ok(()));
            assert_eq!(
                zero_log.persist_context(id2, &neg_zero),
                Err(StoreError::ContextIntegrity(
                    StoreContextIntegrityError::DuplicateContextValue { existing: id1 }
                ))
            );
            drop(zero_log);
            let (_, re_zero_store) = FileContextLog::<TestJsonValue>::open(zero_dir.path()).ok()?;
            assert_eq!(re_zero_store.get(id1), Some(&pos_zero));

            // 2. Context<u128> round-trips through JSONL without internal-tag buffering failures.
            let u128_dir = TempSessionDir::new("context-log-u128").ok()?;
            let (mut u128_log, mut u128_store) =
                FileContextLog::<u128>::open(u128_dir.path()).ok()?;
            let big = Context::try_new(vec![1u128, u128::MAX]).ok()?;
            let big_id = u128_store
                .intern_with_persist(big.clone(), |id, c| u128_log.persist_context(id, c))
                .ok()?
                .ok()?;
            drop(u128_log);
            let (_, re_u128_store) = FileContextLog::<u128>::open(u128_dir.path()).ok()?;
            assert_eq!(re_u128_store.get(big_id), Some(&big));

            // 3. Context<Marking<u8>> round-trips through JSONL (string map keys -> PlaceId u16)
            //    while duplicate JSON place keys are rejected.
            assert!(
                serde_json::from_str::<symbiote_petri::Marking<u8>>(
                    r#"{"places":{"1":[7],"1":[]}}"#,
                )
                .is_err()
            );
            let mark_dir = TempSessionDir::new("context-log-marking").ok()?;
            let (mut mark_log, mut mark_store) =
                FileContextLog::<TestMarking>::open(mark_dir.path()).ok()?;
            let filled = Context::try_new(vec![TestMarking(symbiote_petri::Marking::with_token(
                PlaceId::const_new::<1>(),
                7u8,
            ))])
            .ok()?;
            let mark_id = mark_store
                .intern_with_persist(filled.clone(), |id, c| mark_log.persist_context(id, c))
                .ok()?
                .ok()?;
            drop(mark_log);
            let (_, re_mark_store) = FileContextLog::<TestMarking>::open(mark_dir.path()).ok()?;
            assert_eq!(re_mark_store.get(mark_id), Some(&filled));

            // 4. Lossy JSON round-trip (Some(()) -> null -> None) fails closed before writing.
            let opt_dir = TempSessionDir::new("context-log-some-unit").ok()?;
            let (mut opt_log, _) = FileContextLog::<Option<()>>::open(opt_dir.path()).ok()?;
            let lossy = Context::try_new(vec![Some(())]).ok()?;
            assert_eq!(
                opt_log.persist_context(id1, &lossy),
                Err(StoreError::InvalidRecord(InvalidRecordReason::RoundTripMismatch))
            );
            assert!(opt_log.is_empty());
            assert_eq!(fs::metadata(opt_log.path()).ok()?.len(), 0);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    struct CollidingLogItem(u8);

    impl core::hash::Hash for CollidingLogItem {
        fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
            state.write_u8(0);
        }
    }

    impl symbiote_context::ContextItemBytes for CollidingLogItem {
        fn context_item_bytes(&self) -> usize {
            1
        }

        fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
            self.0.feed_canonical_bytes(sink);
        }
    }

    #[test]
    fn resolves_hash_collisions_and_matches_context_store_entry_cap() {
        assert_eq!(crate::MAX_CONTEXT_LOG_ENTRIES, symbiote_context::MAX_CONTEXT_STORE_ENTRIES);
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("context-log-hash-collision").ok()?;
            let (mut log, _) = FileContextLog::<CollidingLogItem>::open(dir.path()).ok()?;
            let id1 = ContextId::const_new::<1>();
            let id2 = ContextId::const_new::<2>();
            let id3 = ContextId::const_new::<3>();
            let c1 = Context::try_new(vec![CollidingLogItem(1)]).ok()?;
            let c2 = Context::try_new(vec![CollidingLogItem(2)]).ok()?;

            assert_eq!(log.persist_context(id1, &c1), Ok(()));
            assert_eq!(log.persist_context(id2, &c2), Ok(()));
            assert_eq!(
                log.persist_context(id3, &c1),
                Err(StoreError::ContextIntegrity(
                    StoreContextIntegrityError::DuplicateContextValue { existing: id1 }
                ))
            );
            assert_eq!(
                log.persist_context(id3, &c2),
                Err(StoreError::ContextIntegrity(
                    StoreContextIntegrityError::DuplicateContextValue { existing: id2 }
                ))
            );
            drop(log);

            let (mut reopened, store) =
                FileContextLog::<CollidingLogItem>::open(dir.path()).ok()?;
            assert_eq!(store.find_id(&c1), Some(id1));
            assert_eq!(store.find_id(&c2), Some(id2));
            assert_eq!(
                reopened.persist_context(id3, &c2),
                Err(StoreError::ContextIntegrity(
                    StoreContextIntegrityError::DuplicateContextValue { existing: id2 }
                ))
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn enforces_unified_max_context_total_bytes_before_writing() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("context-log-byte-cap").ok()?;
            let mut durable = DurableContextStore::<String>::open(dir.path()).ok()?;
            let exact =
                Context::try_new(vec!["x".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES)])
                    .ok()?;
            assert_eq!(
                Context::try_new(vec![
                    "x".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES),
                    "y".to_owned(),
                ]),
                Err(symbiote_context::ContextError::ByteLimitExceeded)
            );

            assert_eq!(durable.intern(exact), Ok(Ok(ContextId::const_new::<1>())));
            let size_after_exact = fs::metadata(durable.log().path()).ok()?.len();
            assert_eq!(durable.len(), 1);
            assert_eq!(fs::metadata(durable.log().path()).ok()?.len(), size_after_exact);

            // A corrupted on-disk JSONL entry exceeding MAX_CONTEXT_TOTAL_BYTES is rejected
            // during deserialization by Context's construction invariant.
            let over_line = format!(
                "{{\"kind\":\"entry\",\"id\":2,\"context\":[\"{}\",\"y\"]}}\n",
                "x".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES)
            );
            let parsed = parse_context_log_reader::<_, String>(
                Cursor::new(over_line.as_bytes()),
                Path::new(CONTEXT_LOG_FILE_NAME),
                over_line.len() + 64,
                crate::MAX_CONTEXT_LOG_ENTRIES,
                crate::MAX_CONTEXT_LOG_ENTRIES * 2,
            );
            assert_eq!(
                parsed.err(),
                Some(StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::ContextLog,
                    reason: CorruptLogReason::MalformedJson,
                    line: Some(1),
                })
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn persists_worst_case_escaped_max_context_total_bytes_payload_across_reopen() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("context-log-escaped-parity").ok()?;
            let mut durable = DurableContextStore::<String>::open(dir.path()).ok()?;
            let worst_case_nul = Context::try_new(vec![
                "\u{0000}".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES),
            ])
            .ok()?;
            assert_eq!(durable.intern(worst_case_nul.clone()), Ok(Ok(ContextId::const_new::<1>())));
            drop(durable);

            let (_reopened_log, reopened_store) =
                FileContextLog::<String>::open(dir.path()).ok()?;
            assert_eq!(reopened_store.get(ContextId::const_new::<1>()), Some(&worst_case_nul));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn context_log_line_visitor_rejects_missing_duplicate_and_mismatched_fields() {
        let bad_lines: &[&[u8]] = &[
            b"{\"kind\":\"watermark\"}\n",
            b"{\"kind\":\"watermark\",\"next_id\":1,\"id\":1}\n",
            b"{\"kind\":\"watermark\",\"next_id\":1,\"context\":[]}\n",
            b"{\"kind\":\"entry\",\"id\":1,\"context\":[],\"next_id\":2}\n",
            b"{\"kind\":\"entry\",\"kind\":\"entry\",\"id\":1,\"context\":[]}\n",
            b"{\"kind\":\"entry\",\"id\":1,\"id\":2,\"context\":[]}\n",
            b"{\"kind\":\"entry\",\"id\":1,\"context\":[],\"context\":[]}\n",
            b"{\"kind\":\"watermark\",\"next_id\":1,\"next_id\":2}\n",
            b"{\"kind\":\"unknown\",\"id\":1}\n",
            b"{\"id\":1,\"context\":[]}\n",
            b"{\"kind\":\"entry\",\"context\":[]}\n",
            b"{\"kind\":\"entry\",\"id\":1}\n",
            b"[]\n",
        ];
        for &line in bad_lines {
            assert!(
                parse_context_log_reader::<_, String>(
                    Cursor::new(line),
                    Path::new(CONTEXT_LOG_FILE_NAME),
                    1024,
                    16,
                    32,
                )
                .is_err(),
                "expected corrupt line rejection for {:?}",
                String::from_utf8_lossy(line),
            );
        }
    }

    #[test]
    fn durable_context_store_couples_interning_lookup_and_reopen_parity() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("durable-context-store").ok()?;
            let persistence = SessionPersistence::open(dir.path()).ok()?;
            let mut durable = persistence.open_durable_context_store::<String>().ok()?;
            assert!(durable.is_empty());
            assert_eq!(durable.len(), 0);
            assert_eq!(durable.next_id(), Some(ContextId::const_new::<1>()));

            let c1 = Context::try_new(vec!["seed".to_owned()]).ok()?;
            let c2 = Context::try_new(vec!["seed".to_owned(), "next".to_owned()]).ok()?;
            let id1 = durable.intern(c1.clone()).ok()?.ok()?;
            assert_eq!(durable.intern(c1.clone()).ok()?.ok()?, id1);
            let id2 = durable.intern(c2.clone()).ok()?.ok()?;
            assert_ne!(id1, id2);
            assert_eq!(durable.len(), 2);
            assert!(!durable.is_empty());
            assert_eq!(durable.get(id1), Some(&c1));
            assert_eq!(durable.find_id(&c2), Some(id2));
            assert_eq!(durable.contexts().len(), 2);
            assert_eq!(durable.log().len(), 2);
            assert_eq!(durable.next_id(), Some(ContextId::const_new::<3>()));
            drop(durable);

            let reopened = DurableContextStore::<String>::open(dir.path()).ok()?;
            assert_eq!(reopened.get(id1), Some(&c1));
            assert_eq!(reopened.get(id2), Some(&c2));
            assert_eq!(reopened.next_id(), Some(ContextId::const_new::<3>()));
            let (log, store) = reopened.into_parts();
            assert_eq!(log.len(), 2);
            assert_eq!(store.len(), 2);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn releases_exclusive_lock_on_drop_even_with_duplicated_descriptor() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("context-log-dup-fd-unlock").ok()?;
            let (log, _store) = FileContextLog::<String>::open(dir.path()).ok()?;
            let dup_fd = log.log.as_file().try_clone().ok()?;
            drop(log);
            let reopened = FileContextLog::<String>::open(dir.path());
            assert!(reopened.is_ok(), "reopen failed while dup fd lived: {reopened:?}");
            drop(reopened);
            drop(dup_fd);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    mod load_readonly {
        use super::*;

        #[test]
        fn rejects_oversized_raw_entry_before_parsing_later_lines() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("context-log-ro-early-byte-reject").ok()?;
                fs::create_dir_all(dir.path()).ok()?;
                let path = dir.path().join(CONTEXT_LOG_FILE_NAME);
                let five_mib = "a".repeat(5 * 1024 * 1024);
                let line1 = format!(r#"{{"kind":"entry","id":1,"context":["{five_mib}"]}}"#);
                let payload = format!("{line1}\n{{malformed-line-2\n");
                fs::write(&path, payload).ok()?;

                let readonly_err = FileContextLog::<String>::load_readonly(dir.path());
                assert_eq!(
                    readonly_err.err(),
                    Some(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::ContextLog,
                        reason: CorruptLogReason::MalformedJson,
                        line: Some(1),
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod load_readonly_with_integrity {
        use super::*;
        use crate::{CorruptLogReason, LogDigestStatus, LogIntegrity, PersistedArtifactKind};

        #[test]
        fn classifies_v3_verified_legacy_unchecked_torn_tail_and_digest_failures() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("ctx-ro-integrity").ok()?;
                fs::create_dir_all(dir.path()).ok()?;
                // Absent contexts.jsonl returns empty store + clean/verified.
                let (empty_store, empty_int) =
                    FileContextLog::<String>::load_readonly_with_integrity(dir.path()).ok()?;
                assert!(empty_store.is_empty());
                assert_eq!(
                    empty_int,
                    LogIntegrity {
                        tail_health: LogTailHealth::Clean,
                        digest_status: LogDigestStatus::Verified,
                    }
                );

                let (mut log, mut store) = FileContextLog::<String>::open(dir.path()).ok()?;
                let ctx = Context::try_new(vec!["answer-one".to_owned()]).ok()?;
                let id = store.intern(ctx.clone()).ok()?;
                log.persist_context(id, &ctx).ok()?;
                drop(log);

                let (loaded, int) =
                    FileContextLog::<String>::load_readonly_with_integrity(dir.path()).ok()?;
                assert_eq!(loaded.get(id), Some(&ctx));
                assert_eq!(
                    int,
                    LogIntegrity {
                        tail_health: LogTailHealth::Clean,
                        digest_status: LogDigestStatus::Verified,
                    }
                );
                assert_eq!(
                    FileContextLog::<String>::load_readonly_with_health(dir.path()),
                    Ok((loaded, LogTailHealth::Clean))
                );

                // Changed letter inside context payload fails closed with LineDigestMismatch.
                let ctx_path = dir.path().join(CONTEXT_LOG_FILE_NAME);
                let orig = fs::read_to_string(&ctx_path).ok()?;
                let tampered = orig.replace("answer-one", "answer-two");
                fs::write(&ctx_path, &tampered).ok()?;
                assert_eq!(
                    FileContextLog::<String>::load_readonly_with_integrity(dir.path()),
                    Err(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::ContextLog,
                        reason: CorruptLogReason::LineDigestMismatch,
                        line: Some(1),
                    })
                );

                // Missing line_digest on V3 fails closed with LineDigestMissing.
                let idx = orig.find(",\"line_digest\":\"")?;
                fs::write(&ctx_path, format!("{}}}\n", &orig[..idx])).ok()?;
                assert_eq!(
                    FileContextLog::<String>::load_readonly_with_integrity(dir.path()),
                    Err(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::ContextLog,
                        reason: CorruptLogReason::LineDigestMissing,
                        line: Some(1),
                    })
                );

                // Legacy V2 line loads with LegacyUnchecked.
                let legacy_v2 = format!(
                    "{}}}\n",
                    orig[..idx].replace("\"format_version\":3", "\"format_version\":2")
                );
                fs::write(&ctx_path, &legacy_v2).ok()?;
                let (_, legacy_int) =
                    FileContextLog::<String>::load_readonly_with_integrity(dir.path()).ok()?;
                assert_eq!(
                    legacy_int,
                    LogIntegrity {
                        tail_health: LogTailHealth::Clean,
                        digest_status: LogDigestStatus::LegacyUnchecked,
                    }
                );

                // Intact V3 + torn trailing line reports TornTrailingLine + Verified.
                fs::write(&ctx_path, format!("{orig}{{\"kind\":\"watermark\"")).ok()?;
                let (_, torn_int) =
                    FileContextLog::<String>::load_readonly_with_integrity(dir.path()).ok()?;
                assert_eq!(
                    torn_int,
                    LogIntegrity {
                        tail_health: LogTailHealth::TornTrailingLine,
                        digest_status: LogDigestStatus::Verified,
                    }
                );
                assert_eq!(
                    FileContextLog::<String>::load_readonly_with_health(dir.path()),
                    Ok((store, LogTailHealth::TornTrailingLine))
                );

                // Non-regular file and missing dir error paths.
                fs::remove_file(&ctx_path).ok()?;
                fs::create_dir(&ctx_path).ok()?;
                assert_eq!(
                    FileContextLog::<String>::load_readonly_with_integrity(dir.path()),
                    Err(StoreError::InvalidPath(StorePathError::NotARegularFile))
                );
                assert!(
                    FileContextLog::<String>::load_readonly_with_integrity(
                        dir.path().join("absent")
                    )
                    .is_err()
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod persist_watermark {
        use super::*;
        use crate::{
            CorruptLogReason, LogDigestStatus, MAX_CONTEXT_LOG_LINE_BYTES, MAX_CONTEXT_LOG_LINES,
            PersistedArtifactKind,
        };

        #[test]
        fn seals_chained_v3_watermark_and_enforces_poison_capacity_and_size_bounds() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("ctx-persist-watermark").ok()?;
                let (mut log, mut store) = FileContextLog::<String>::open(dir.path()).ok()?;
                let ctx = Context::try_new(vec!["alpha".to_owned()]).ok()?;
                let id = store.intern(ctx.clone()).ok()?;
                log.persist_context(id, &ctx).ok()?;
                log.persist_watermark(Some(ContextId::const_new::<9>())).ok()?;

                let (loaded, integrity) =
                    FileContextLog::<String>::load_readonly_with_integrity(dir.path()).ok()?;
                assert_eq!(loaded.get(id), Some(&ctx));
                assert_eq!(loaded.next_id(), Some(ContextId::const_new::<9>()));
                assert_eq!(integrity.digest_status, LogDigestStatus::Verified);

                // Swapping the context line and chained watermark line is rejected.
                let raw = fs::read(log.path()).ok()?;
                let mut lines: Vec<&[u8]> = raw.split_inclusive(|b| *b == b'\n').collect();
                assert_eq!(lines.len(), 2);
                lines.swap(0, 1);
                let swapped_dir = TempSessionDir::new("ctx-persist-watermark-swap").ok()?;
                fs::create_dir_all(swapped_dir.path()).ok()?;
                fs::write(swapped_dir.path().join(CONTEXT_LOG_FILE_NAME), lines.concat()).ok()?;
                assert_eq!(
                    FileContextLog::<String>::load_readonly_with_integrity(swapped_dir.path()),
                    Err(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::ContextLog,
                        reason: CorruptLogReason::LineDigestMismatch,
                        line: Some(1),
                    })
                );

                // Line capacity bound.
                log.max_lines = 2;
                assert_eq!(
                    log.persist_watermark(Some(ContextId::const_new::<10>())),
                    Err(StoreError::CapacityExceeded {
                        resource: StoreCapacityResource::ContextLogLines,
                        limit: 2,
                    })
                );
                log.max_lines = MAX_CONTEXT_LOG_LINES;

                // Record byte-size bound.
                log.max_line_bytes = 8;
                assert!(matches!(
                    log.persist_watermark(Some(ContextId::const_new::<10>())),
                    Err(StoreError::RecordTooLarge { limit: 8, .. })
                ));
                log.max_line_bytes = MAX_CONTEXT_LOG_LINE_BYTES;

                // Poisoned log fails closed on chain_tip / append.
                let log_path = log.path().to_path_buf();
                log.log.replace_file(LockedFile::unchecked(File::open(&log_path).ok()?));
                assert_eq!(
                    log.persist_watermark(None),
                    Err(StoreError::Poisoned(StoreKind::ContextLog))
                );
                assert_eq!(
                    log.persist_watermark(None),
                    Err(StoreError::Poisoned(StoreKind::ContextLog))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod digest_status {
        use super::*;
        use crate::LogDigestStatus;

        #[test]
        fn reports_verified_for_v3_and_legacy_unchecked_for_v2() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("ctx-digest-status").ok()?;
                let (mut log, mut store) = FileContextLog::<String>::open(dir.path()).ok()?;
                assert_eq!(log.digest_status(), LogDigestStatus::Verified);
                let ctx = Context::try_new(vec!["item".to_owned()]).ok()?;
                let id = store.intern(ctx.clone()).ok()?;
                log.persist_context(id, &ctx).ok()?;
                drop(log);

                let (reopened_v3, _) = FileContextLog::<String>::open(dir.path()).ok()?;
                assert_eq!(reopened_v3.digest_status(), LogDigestStatus::Verified);
                drop(reopened_v3);

                fs::write(
                    dir.path().join(CONTEXT_LOG_FILE_NAME),
                    "{\"kind\":\"entry\",\"format_version\":2,\"id\":1,\"context\":[\"item\"]}\n",
                )
                .ok()?;
                let (reopened_v2, _) = FileContextLog::<String>::open(dir.path()).ok()?;
                assert_eq!(reopened_v2.digest_status(), LogDigestStatus::LegacyUnchecked);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod load_readonly_with_health {
        use super::*;

        #[test]
        fn fails_closed_on_missing_directory_and_unreadable_context_log() {
            let checked = (|| -> Option<()> {
                let base = TempSessionDir::new("ctx-ro-edges").ok()?;
                let absent = base.path().join("absent-dir");
                assert!(FileContextLog::<String>::load_readonly_with_health(&absent).is_err());

                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;

                    let ctx_dir = base.path().join("unreadable-ctx-file");
                    fs::create_dir_all(&ctx_dir).ok()?;
                    let ctx_file = ctx_dir.join(CONTEXT_LOG_FILE_NAME);
                    fs::write(&ctx_file, b"").ok()?;
                    fs::set_permissions(&ctx_file, fs::Permissions::from_mode(0o000)).ok()?;
                    let ro_res = FileContextLog::<String>::load_readonly_with_health(&ctx_dir);
                    fs::set_permissions(&ctx_file, fs::Permissions::from_mode(0o600)).ok()?;
                    assert!(ro_res.is_err());
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_oversized_raw_entry_before_parsing_later_lines() {
            let checked = (|| -> Option<()> {
                let dir = TempSessionDir::new("context-log-ro-health-early-byte-reject").ok()?;
                fs::create_dir_all(dir.path()).ok()?;
                let path = dir.path().join(CONTEXT_LOG_FILE_NAME);
                let five_mib = "a".repeat(5 * 1024 * 1024);
                let line1 = format!(r#"{{"kind":"entry","id":1,"context":["{five_mib}"]}}"#);
                let payload = format!("{line1}\n{{malformed-line-2\n");
                fs::write(&path, payload).ok()?;

                let err = FileContextLog::<String>::load_readonly_with_health(dir.path());
                assert_eq!(
                    err.err(),
                    Some(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::ContextLog,
                        reason: CorruptLogReason::MalformedJson,
                        line: Some(1),
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod context_store_sink {
        use super::*;

        mod persist_context {
            use super::*;

            #[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
            struct UnreadableContextItem(String);

            impl symbiote_context::ContextItemBytes for UnreadableContextItem {
                fn context_item_bytes(&self) -> usize {
                    self.0.len()
                }

                fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
                    self.0.feed_canonical_bytes(sink);
                }
            }

            impl<'de> serde::Deserialize<'de> for UnreadableContextItem {
                fn deserialize<D: serde::Deserializer<'de>>(
                    _deserializer: D,
                ) -> Result<Self, D::Error> {
                    Err(serde::de::Error::custom("intentionally unreadable context item"))
                }
            }

            #[test]
            fn fails_closed_when_serialized_item_cannot_round_trip_through_decoder() {
                let checked = (|| -> Option<()> {
                    let base = TempSessionDir::new("ctx-unreadable-item").ok()?;
                    let (mut log, _) =
                        FileContextLog::<UnreadableContextItem>::open(base.path()).ok()?;
                    let ctx =
                        Context::try_new(vec![UnreadableContextItem("opaque".to_owned())]).ok()?;
                    assert_eq!(
                        log.persist_context(ContextId::const_new::<1>(), &ctx),
                        Err(StoreError::InvalidRecord(InvalidRecordReason::RoundTripDecodeFailed))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod ensure_persisted {
            use super::super::super::super::locking::LockedFile;
            use super::*;

            #[test]
            fn fails_closed_when_context_log_is_poisoned() {
                let checked = (|| -> Option<()> {
                    let base = TempSessionDir::new("ctx-poison-ensure").ok()?;
                    let (mut ctx_log, _) = FileContextLog::<String>::open(base.path()).ok()?;
                    let (id, context) = (ContextId::const_new::<1>(), Context::empty());
                    assert_eq!(ctx_log.persist_context(id, &context), Ok(()));
                    assert_eq!(ctx_log.ensure_persisted(id, &context), Ok(()));
                    let ro_ctx = File::open(base.path().join(CONTEXT_LOG_FILE_NAME)).ok()?;
                    ctx_log.log.replace_file(LockedFile::unchecked(ro_ctx));
                    assert!(
                        ctx_log
                            .log
                            .append_by(4, |f| {
                                crate::sync_probe::write_and_sync_file(f, b"fail")
                            })
                            .is_err()
                    );
                    assert_eq!(
                        ctx_log.ensure_persisted(id, &context),
                        Err(StoreError::Poisoned(StoreKind::ContextLog))
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }
    }
}

mod durable_context_store {
    use super::*;

    mod open {
        use super::*;

        #[test]
        fn fails_closed_when_target_path_is_a_regular_file() {
            let checked = (|| -> Option<()> {
                let base = TempSessionDir::new("durable-ctx-file-target").ok()?;
                fs::create_dir_all(base.path()).ok()?;
                let file_target = base.path().join("regular-file");
                fs::write(&file_target, b"x").ok()?;
                assert!(DurableContextStore::<String>::open(&file_target).is_err());
                let bad_persistence = SessionPersistence {
                    dir: file_target.clone(),
                    temp_id: crate::temp_id::OsTempIdPort::new(),
                };
                assert!(
                    bad_persistence
                        .open_session_logs_with_guard::<String, StoreError, _>(|_, _| Ok(()))
                        .is_err()
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

mod readonly_inspection {
    use std::io::Write as _;

    use super::*;

    #[test]
    fn inspects_live_locked_session_and_ignores_incomplete_trailing_line() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("readonly-live").ok()?;
            let (ev1, ev2) = sample_two_accepted()?;
            let rej_id = EventId::try_new(2, 1).ok()?;
            let persistence = SessionPersistence::open(dir.path()).ok()?;

            // Hold both exclusive writer locks simultaneously.
            let mut event_store = persistence.open_event_log().ok()?;
            let (mut context_log, mut contexts) = persistence.open_context_log::<String>().ok()?;

            let c1 = Context::try_new(vec!["goal".to_owned()]).ok()?;
            let id1 = contexts
                .intern_with_persist(c1.clone(), |id, ctx| context_log.persist_context(id, ctx))
                .ok()?
                .ok()?;
            assert_eq!(event_store.persist_accepted(&ev1), Ok(()));
            assert_eq!(event_store.persist_rejected(rej_id, "late"), Ok(()));
            assert_eq!(event_store.persist_accepted(&ev2), Ok(()));

            // On Windows, LockFileEx rejects second-handle reads while exclusively locked.
            #[cfg(not(unix))]
            {
                drop(event_store);
                drop(context_log);
            }

            // Live read-only inspection succeeds without lock contention on Unix.
            let ro = SessionPersistence::open_readonly(dir.path()).ok()?;
            let snap = ro.load_readonly_event_log_snapshot().ok()?;
            assert_eq!(snap.accepted, vec![ev1.clone(), ev2.clone()]);
            assert_eq!(snap.rejected, vec![rej_id]);

            let ro_contexts = ro.load_readonly_contexts::<String>().ok()?;
            assert_eq!(ro_contexts.get(id1), Some(&c1));

            // Simulate mid-flush partial trailing line without '\n' on both logs.
            let ev_clean_len = fs::metadata(ro.event_log_path()).ok()?.len();
            let ctx_clean_len = fs::metadata(ro.context_log_path()).ok()?.len();
            #[cfg(unix)]
            {
                drop(event_store);
                drop(context_log);
            }
            let mut ev_append =
                fs::OpenOptions::new().append(true).open(ro.event_log_path()).ok()?;
            ev_append.write_all(br#"{"kind":"rejected","id":"partial"#).ok()?;
            let mut ctx_append =
                fs::OpenOptions::new().append(true).open(ro.context_log_path()).ok()?;
            ctx_append.write_all(br#"{"kind":"entry","id":99"#).ok()?;

            // Read-only inspection reports torn trailing line health while preserving committed lines.
            let (partial_snap, ev_health) =
                ro.load_readonly_event_log_snapshot_with_health().ok()?;
            assert_eq!(ev_health, LogTailHealth::TornTrailingLine);
            assert_eq!(partial_snap.accepted, vec![ev1.clone(), ev2.clone()]);
            assert_eq!(partial_snap.rejected, vec![rej_id]);
            let (partial_ctx, ctx_health) =
                ro.load_readonly_contexts_with_health::<String>().ok()?;
            assert_eq!(ctx_health, LogTailHealth::TornTrailingLine);
            assert_eq!(partial_ctx.get(id1), Some(&c1));

            // Writable open auto-truncates the unacknowledged trailing partial line and fsyncs,
            // aligning status and resume while keeping subsequent appends clean.
            let mut recovered_ev = FileEventLogStore::open(dir.path()).ok()?;
            let (mut recovered_ctx_log, recovered_contexts) =
                FileContextLog::<String>::open(dir.path()).ok()?;
            assert_eq!(fs::metadata(ro.event_log_path()).ok()?.len(), ev_clean_len);
            assert_eq!(fs::metadata(ro.context_log_path()).ok()?.len(), ctx_clean_len);
            assert_eq!(recovered_ev.accepted(), &[ev1.clone(), ev2.clone()]);
            assert_eq!(recovered_contexts.get(id1), Some(&c1));
            let rej2 = EventId::try_new(2, 2).ok()?;
            assert_eq!(recovered_ev.persist_rejected(rej2, "after-truncate"), Ok(()));
            let c2 = Context::try_new(vec!["after-truncate".to_owned()]).ok()?;
            assert_eq!(recovered_ctx_log.persist_context(ContextId::const_new::<2>(), &c2), Ok(()));
            drop(recovered_ev);
            drop(recovered_ctx_log);

            let (clean_snap, clean_ev_health) =
                ro.load_readonly_event_log_snapshot_with_health().ok()?;
            assert_eq!(clean_ev_health, LogTailHealth::Clean);
            assert_eq!(clean_snap.accepted, vec![ev1, ev2]);
            assert_eq!(clean_snap.rejected, vec![rej_id, rej2]);
            let (clean_ctx, clean_ctx_health) =
                ro.load_readonly_contexts_with_health::<String>().ok()?;
            assert_eq!(clean_ctx_health, LogTailHealth::Clean);
            assert_eq!(clean_ctx.get(id1), Some(&c1));
            assert_eq!(clean_ctx.get(ContextId::const_new::<2>()), Some(&c2));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn falls_back_to_contexts_json_and_fails_closed_on_missing_or_corrupt_files() {
        let checked = (|| -> Option<()> {
            // Empty and nonexistent paths fail closed without creating directories.
            assert_eq!(
                SessionPersistence::open_readonly(""),
                Err(StoreError::InvalidPath(StorePathError::EmptyPath))
            );
            let missing = TempSessionDir::new("readonly-missing").ok()?;
            assert_eq!(
                SessionPersistence::open_readonly(missing.path()),
                Err(StoreError::InvalidPath(StorePathError::DirectoryMissingOrInvalid))
            );
            assert!(!missing.path().exists());

            // Existing directory without event_log.jsonl fails event log read-only load,
            // returns empty ContextStore for FileContextLog::load_readonly, and loads
            // contexts.json fallback via SessionPersistence::load_readonly_contexts.
            let dir = TempSessionDir::new("readonly-fallback").ok()?;
            let persistence = SessionPersistence::open(dir.path()).ok()?;
            let ro = SessionPersistence::open_readonly(dir.path()).ok()?;
            assert_eq!(
                ro.load_readonly_event_log_snapshot(),
                Err(StoreError::Io { op: StoreIoOp::OpenFile, kind: StoreIoErrorKind::NotFound })
            );
            assert_eq!(
                FileContextLog::<String>::load_readonly(dir.path()).map(|c| c.entries().len()),
                Ok(0)
            );

            let mut store = ContextStore::new();
            let ctx = Context::try_new(vec!["snapshot-only".to_owned()]).ok()?;
            let id = store.intern(ctx.clone()).ok()?;
            assert_eq!(persistence.save_contexts(&store), Ok(()));
            let fallback = ro.load_readonly_contexts::<String>().ok()?;
            assert_eq!(fallback.get(id), Some(&ctx));

            // Directory in place of contexts.jsonl fails closed on open.
            let bad_ctx_dir = TempSessionDir::new("readonly-bad-ctx").ok()?;
            fs::create_dir_all(bad_ctx_dir.path().join(CONTEXT_LOG_FILE_NAME)).ok()?;
            assert_eq!(
                FileContextLog::<String>::load_readonly(bad_ctx_dir.path()),
                Err(StoreError::InvalidPath(StorePathError::NotARegularFile))
            );
            assert_eq!(
                SessionPersistence::open_readonly(bad_ctx_dir.path())
                    .and_then(|p| p.load_readonly_contexts::<String>()),
                Err(StoreError::InvalidPath(StorePathError::NotARegularFile))
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn temp_session_dir_preserves_preexisting_marker_on_collision_and_early_error() {
        let checked = (|| -> Option<()> {
            let sandbox = TempSessionDir::new("collision-sandbox").ok()?;
            let base = sandbox.parent_path();
            let pid = std::process::id();
            let colliding = base.join(format!("symbiote-runtime-audit-{pid}-0"));
            let marker = colliding.join("owner");
            fs::create_dir(&colliding).ok()?;
            fs::write(&marker, b"previous owner").ok()?;

            // 1. Normal completion: retries past colliding candidate, keeps session child absent,
            //    cleans only owned parent on drop, and preserves pre-existing marker.
            let counter_ok = AtomicU64::new(0);
            let owned = TempSessionDir::create_in(base, "audit", &counter_ok, 4).ok()?;
            assert!(!owned.path().exists());
            assert_ne!(owned.parent_path(), colliding);
            let owned_parent = owned.parent_path().to_path_buf();
            assert!(SessionPersistence::open_readonly(owned.path()).is_err());
            drop(owned);
            assert!(!owned_parent.exists());
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

            // 2. Early-error startup path (exhausted retry budget): Drop is never armed and marker survives.
            let counter_err = AtomicU64::new(0);
            assert!(TempSessionDir::create_in(base, "audit", &counter_err, 1).is_err());
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

            // 3. Early-error path after exclusive creation (non-directory blocker inside owned session):
            let counter_early = AtomicU64::new(0);
            let owned_early = TempSessionDir::create_in(base, "audit", &counter_early, 4).ok()?;
            let early_parent = owned_early.parent_path().to_path_buf();
            fs::write(owned_early.path(), b"blocker").ok()?;
            assert!(FileEventLogStore::open(owned_early.path()).is_err());
            drop(owned_early);
            assert!(!early_parent.exists());
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn persist_rejected_truncates_oversized_reason_when_envelope_fits() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("rej-trunc").ok()?;
            let mut trunc_store = FileEventLogStore::open(dir.path()).ok()?;
            trunc_store.max_line_bytes = 256;
            let long_rej_id = EventId::try_new(9, 1).ok()?;
            let long_reason = "r".repeat(512);
            assert_eq!(trunc_store.persist_rejected(long_rej_id, &long_reason), Ok(()));
            assert!(
                trunc_store
                    .rejected_reasons()
                    .iter()
                    .any(|(id, r)| *id == long_rej_id && r.len() < 256)
            );
            drop(trunc_store);
            let reopened_trunc = FileEventLogStore::open(dir.path()).ok()?;
            assert!(reopened_trunc.rejected_reasons().iter().any(|(id, _)| *id == long_rej_id));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn ensure_dir_durable_syncs_created_directories_and_preexisting_parent() {
        let checked = (|| -> Option<()> {
            let sandbox = TempSessionDir::new("parent-sync").ok()?;
            let nested = sandbox.parent_path().join("nested").join("session");
            let mut synced = Vec::new();
            assert_eq!(
                super::super::ensure_dir_durable_with(&nested, |p| {
                    synced.push(p.to_path_buf());
                    Ok(())
                }),
                Ok(())
            );
            assert_eq!(
                synced,
                vec![
                    nested.clone(),
                    sandbox.parent_path().join("nested"),
                    sandbox.parent_path().to_path_buf(),
                ]
            );

            // Already-existing directory requires zero extra parent syncs.
            synced.clear();
            assert_eq!(
                super::super::ensure_dir_durable_with(&nested, |p| {
                    synced.push(p.to_path_buf());
                    Ok(())
                }),
                Ok(())
            );
            assert_eq!(synced, Vec::<PathBuf>::new());

            // Parent sync failure propagates fail-closed.
            let nested_fail = sandbox.parent_path().join("fail-parent-sync");
            let parent_sync_err = StoreError::Io {
                op: StoreIoOp::SyncDirectory,
                kind: StoreIoErrorKind::Interrupted,
            };
            let fail_res = super::super::ensure_dir_durable_with(&nested_fail, |p| {
                if p == sandbox.parent_path() {
                    return Err(parent_sync_err);
                }
                Ok(())
            });
            assert_eq!(fail_res, Err(parent_sync_err));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod format_version_wire_decoding {
    use super::super::{ContextLogLine, ContextStoreSnapshotWire, EventLogLine};
    use crate::FormatVersion;

    #[test]
    fn direct_wire_decoders_enforce_format_version_bounds_and_reject_duplicates() {
        // ContextLogLine direct deserialization: omitted -> v0, explicit 0 -> v0, explicit 1 -> v1,
        // explicit 2 -> v2, duplicate format_version -> err, future 3 -> err, invalid type -> err.
        let omitted = serde_json::from_str::<ContextLogLine<String>>(
            r#"{"kind":"entry","id":1,"context":["a"]}"#,
        );
        assert!(matches!(
            omitted,
            Ok(ContextLogLine::Entry { format_version, .. })
                if format_version == FormatVersion::LEGACY_V0
        ));
        let explicit_v1 = serde_json::from_str::<ContextLogLine<String>>(
            r#"{"format_version":1,"kind":"watermark","next_id":2}"#,
        );
        assert!(matches!(
            explicit_v1,
            Ok(ContextLogLine::Watermark { format_version, .. })
                if format_version == FormatVersion::V1
        ));
        let explicit_v2 = serde_json::from_str::<ContextLogLine<String>>(
            r#"{"format_version":2,"kind":"watermark","next_id":2}"#,
        );
        assert!(matches!(
            explicit_v2,
            Ok(ContextLogLine::Watermark { format_version, .. })
                if format_version == FormatVersion::V2
        ));
        let explicit_v3 = serde_json::from_str::<ContextLogLine<String>>(
            r#"{"format_version":3,"kind":"watermark","next_id":2}"#,
        );
        assert!(matches!(
            explicit_v3,
            Ok(ContextLogLine::Watermark { format_version, .. })
                if format_version == FormatVersion::CURRENT
        ));
        assert!(
            serde_json::from_str::<ContextLogLine<String>>(
                r#"{"format_version":3,"format_version":3,"kind":"watermark","next_id":2}"#,
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<ContextLogLine<String>>(
                r#"{"format_version":4,"kind":"watermark","next_id":2}"#,
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<ContextLogLine<String>>(
                r#"{"format_version":null,"kind":"watermark","next_id":2}"#,
            )
            .is_err()
        );

        for (raw, expected) in [
            (r#"{"kind":"report_cursor","job":1,"next_expected":1}"#, FormatVersion::LEGACY_V0),
            (
                r#"{"format_version":1,"kind":"report_cursor","job":1,"next_expected":1}"#,
                FormatVersion::V1,
            ),
            (
                r#"{"format_version":2,"kind":"report_cursor","job":1,"next_expected":1}"#,
                FormatVersion::V2,
            ),
            (
                r#"{"format_version":3,"kind":"report_cursor","job":1,"next_expected":1}"#,
                FormatVersion::CURRENT,
            ),
        ] {
            assert!(matches!(
                serde_json::from_str::<EventLogLine>(raw),
                Ok(EventLogLine::ReportCursor { format_version, .. }) if format_version == expected
            ));
        }
        assert!(
            serde_json::from_str::<EventLogLine>(
                r#"{"format_version":4,"kind":"report_cursor","job":1,"next_expected":1}"#,
            )
            .is_err()
        );
        for (raw, expected) in [
            (r#"{"next_id":1,"entries":[]}"#, FormatVersion::LEGACY_V0),
            (r#"{"format_version":2,"next_id":1,"entries":[]}"#, FormatVersion::V2),
            (r#"{"format_version":3,"next_id":1,"entries":[]}"#, FormatVersion::CURRENT),
        ] {
            assert!(matches!(
                serde_json::from_str::<ContextStoreSnapshotWire<String>>(raw),
                Ok(ContextStoreSnapshotWire { format_version, .. }) if format_version == expected
            ));
        }
        assert!(
            serde_json::from_str::<ContextStoreSnapshotWire<String>>(
                r#"{"format_version":4,"next_id":1,"entries":[]}"#,
            )
            .is_err()
        );
    }

    #[test]
    fn probe_store_format_version_classifies_invalid_field_as_corrupt_log() {
        let dir =
            crate::file_store::tests::TempSessionDir::new("invalid-format-version-field").ok();
        assert!(dir.is_some());
        if let Some(session_dir) = dir {
            assert!(std::fs::create_dir_all(session_dir.path()).is_ok());
            let log_path = session_dir.path().join("event_log.jsonl");
            assert!(
                std::fs::write(
                    &log_path,
                    b"{\"format_version\":\"bad\",\"kind\":\"report_cursor\",\"job\":1,\"next_expected\":1}\n",
                )
                .is_ok()
            );
            assert_eq!(
                crate::FileEventLogStore::open(session_dir.path()).err(),
                Some(crate::StoreError::CorruptLog {
                    artifact: crate::PersistedArtifactKind::EventLog,
                    reason: crate::CorruptLogReason::InvalidFormatVersionField,
                    line: Some(1),
                })
            );
        }
    }
}

#[cfg(all(unix, feature = "sync-probe"))]
mod reopen_durability_sync {
    use std::cell::{Cell, RefCell};
    use std::fs;
    use std::io::{self, Seek as _};
    use std::os::unix::fs::MetadataExt as _;
    use std::rc::Rc;

    use symbiote_context::{Context, ContextId};
    use symbiote_event_log::EventId;

    use super::TempSessionDir;
    use crate::sync_probe::{SyncFn, with_sync};
    use crate::{
        CONTEXT_LOG_FILE_NAME, ContextStoreSink as _, EVENT_LOG_FILE_NAME, EventLogStore as _,
        FileContextLog, FileEventLogStore, SessionPersistence, StoreError, StoreIoErrorKind,
        StoreIoOp,
    };

    #[test]
    fn reopened_event_and_context_logs_sync_before_replay_and_fail_closed_on_sync_error() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("reopen-sync").ok()?;
            let persistence = SessionPersistence::open(dir.path()).ok()?;
            let (mut ev_log, mut ctx_log, _contexts) =
                persistence.open_session_logs::<String>().ok()?;
            let rej_id = EventId::try_new(2, 1).ok()?;
            let ctx_id = ContextId::const_new::<1>();
            let ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;
            ev_log.persist_rejected(rej_id, "refused").ok()?;
            ctx_log.persist_context(ctx_id, &ctx).ok()?;
            drop((ev_log, ctx_log));

            let ev_ino = fs::metadata(dir.path().join(EVENT_LOG_FILE_NAME)).ok()?.ino();
            let ctx_ino = fs::metadata(dir.path().join(CONTEXT_LOG_FILE_NAME)).ok()?.ino();

            // Read-only loaders never invoke sync.
            let ro_syncs = Rc::new(Cell::new(0usize));
            let ro_counter = Rc::clone(&ro_syncs);
            let count_sync: SyncFn = Rc::new(move |_| {
                ro_counter.set(ro_counter.get() + 1);
                Ok(())
            });
            let (snap, ctx_store) = with_sync(count_sync, || {
                let s = FileEventLogStore::load_snapshot_readonly(dir.path()).ok()?;
                let c = FileContextLog::<String>::load_readonly(dir.path()).ok()?;
                Some((s, c))
            })?;
            assert_eq!(ro_syncs.get(), 0);
            assert_eq!(snap.rejected, [rej_id]);
            assert_eq!(ctx_store.get(ctx_id), Some(&ctx));

            // Seeking the synced file handle to EOF proves sync runs strictly before replay
            // on the exact same open file descriptor for both single opens and paired open.
            let synced_inos = Rc::new(RefCell::new(Vec::new()));
            let seen_ev = Rc::clone(&synced_inos);
            let seek_ev_on_sync: SyncFn = Rc::new(move |mut file: &fs::File| {
                let ino = file.metadata()?.ino();
                seen_ev.borrow_mut().push(ino);
                if ino == ev_ino {
                    let _ = file.seek(io::SeekFrom::End(0))?;
                }
                Ok(())
            });
            let reopened_ev =
                with_sync(seek_ev_on_sync, || FileEventLogStore::open(dir.path())).ok()?;
            assert!(synced_inos.borrow().contains(&ev_ino));
            assert_eq!(reopened_ev.load_snapshot().ok()?.rejected, []);
            drop(reopened_ev);

            // Failing the reopen sync refuses single and paired opens with StoreIoOp::SyncFile.
            let fail_ev: SyncFn = Rc::new(move |file: &fs::File| {
                if file.metadata()?.ino() == ev_ino {
                    return Err(io::Error::other("injected event sync failure"));
                }
                file.sync_data()
            });
            assert_eq!(
                with_sync(Rc::clone(&fail_ev), || FileEventLogStore::open(dir.path())).err(),
                Some(StoreError::Io { op: StoreIoOp::SyncFile, kind: StoreIoErrorKind::Other })
            );
            assert_eq!(
                with_sync(fail_ev, || persistence.open_session_logs::<String>()).err(),
                Some(StoreError::Io { op: StoreIoOp::SyncFile, kind: StoreIoErrorKind::Other })
            );

            let fail_ctx: SyncFn = Rc::new(move |file: &fs::File| {
                if file.metadata()?.ino() == ctx_ino {
                    return Err(io::Error::other("injected context sync failure"));
                }
                file.sync_data()
            });
            assert_eq!(
                with_sync(Rc::clone(&fail_ctx), || FileContextLog::<String>::open(dir.path()))
                    .err(),
                Some(StoreError::Io { op: StoreIoOp::SyncFile, kind: StoreIoErrorKind::Other })
            );
            assert_eq!(
                with_sync(fail_ctx, || persistence.open_session_logs::<String>()).err(),
                Some(StoreError::Io { op: StoreIoOp::SyncFile, kind: StoreIoErrorKind::Other })
            );

            // Real reopen still recovers both logs cleanly.
            let (reopened_ev, _reopened_ctx, recovered_ctxs) =
                persistence.open_session_logs::<String>().ok()?;
            assert_eq!(reopened_ev.load_snapshot().ok()?.rejected, [rej_id]);
            assert_eq!(recovered_ctxs.get(ctx_id), Some(&ctx));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// A copy of the handle must not keep the lock after a failed open.
    #[test]
    fn a_failed_sync_of_an_existing_log_releases_its_lock() {
        let checked = (|| -> Option<()> {
            let dir = TempSessionDir::new("sync-lock").ok()?;
            fs::create_dir_all(dir.path()).ok()?;
            let path = dir.path().join(EVENT_LOG_FILE_NAME);
            fs::write(&path, b"").ok()?;
            let open = || super::LockedFile::try_open_existing_locked_with_hook(&path, || {});
            let copies = Rc::new(RefCell::new(Vec::new()));
            let kept = Rc::clone(&copies);
            let other = || fs::OpenOptions::new().read(true).append(true).open(&path).ok();
            let competing = other()?;
            let fail: SyncFn = Rc::new(move |file: &fs::File| {
                assert!(matches!(competing.try_lock(), Err(fs::TryLockError::WouldBlock)));
                kept.borrow_mut().push(file.try_clone()?);
                Err(io::Error::other("sync failed"))
            });
            assert!(with_sync(fail, open).is_err());
            assert_eq!(copies.borrow().len(), 1);
            assert!(other()?.try_lock().is_ok());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod session_persistence_temp_id_seam {
    use core::num::NonZeroU32;
    use std::sync::Arc;

    use crate::artifact_store::{ArtifactLookup, ArtifactStore as _};
    use crate::temp_id::{ManualTempIdPort, TempIdPort as _};

    use super::*;

    #[test]
    fn open_with_temp_id_routes_all_temp_files_through_injected_port() {
        let checked = (|| -> Option<()> {
            let root = TempSessionDir::new("session-persistence-temp-id").ok()?;
            let temp_id = Arc::new(
                ManualTempIdPort::new(root.path(), NonZeroU32::MIN.saturating_add(76))
                    .with_initial_seq(500),
            );

            // 1. Direct FileEventLogStore::open_with_temp_id and DurableContextStore::open_with_temp_id.
            let direct_dir = root.path().join("direct");
            let ev_store =
                FileEventLogStore::open_with_temp_id(&direct_dir, temp_id.as_ref()).ok()?;
            assert_eq!(temp_id.peek_next_seq(), 501);
            drop(ev_store);
            let durable_ctx =
                DurableContextStore::<String>::open_with_temp_id(&direct_dir, temp_id.as_ref())
                    .ok()?;
            assert_eq!(temp_id.peek_next_seq(), 502);
            drop(durable_ctx);

            // 2. SessionPersistence::open_with_temp_id routes paired logs, contexts snapshot, and artifacts.
            let session_dir = root.path().join("session");
            let persistence =
                SessionPersistence::open_with_temp_id(&session_dir, Arc::clone(&temp_id)).ok()?;
            assert_eq!(persistence.temp_id().owner_id().get(), 77);
            let (ev, ctx_log, mut contexts) = persistence.open_session_logs::<String>().ok()?;
            assert_eq!(temp_id.peek_next_seq(), 504);
            drop((ev, ctx_log));

            let ctx = Context::try_new(vec!["deterministic".to_owned()]).ok()?;
            let _id = contexts.intern(ctx).ok()?;
            persistence.save_contexts(&contexts).ok()?;
            assert_eq!(temp_id.peek_next_seq(), 505);

            let mut artifacts = persistence.open_artifact_store().ok()?;
            assert_eq!(artifacts.temp_id().owner_id().get(), 77);
            let digest = artifacts.put(b"artifact-bytes").ok()?;
            assert_eq!(temp_id.peek_next_seq(), 506);

            let ro_persistence =
                SessionPersistence::open_readonly_with_temp_id(&session_dir, Arc::clone(&temp_id))
                    .ok()?;
            let ro_artifacts = ro_persistence.open_readonly_artifact_store();
            assert_eq!(
                ro_artifacts.get(&digest),
                ArtifactLookup::Available(b"artifact-bytes".to_vec())
            );
            assert_eq!(temp_id.peek_next_seq(), 506);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod file_store_edge_coverage {
    use std::fs::{self, OpenOptions};
    use std::io;
    use std::path::{Path, PathBuf};

    use symbiote_context::{Context, ContextId};
    use symbiote_event_log::EventId;

    use super::*;
    use crate::file_store::locking::{map_sync_file_error, map_try_lock_error};
    use crate::file_store::wire::{
        ContextLogLine, encode_rejected_line_bounded_with, probe_store_format_version,
    };
    use crate::file_store::{
        AppendLog, CreateLockedError, DirAnchor, open_and_replay_existing_session_logs_for_dir,
        open_session_logs_with_commit_ops_for_dir, verify_context_entry_round_trip,
    };
    use crate::{FormatVersion, OsTempIdPort};

    #[cfg(unix)]
    struct RestoreMode(PathBuf, u32);

    #[cfg(unix)]
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt as _;
            drop(fs::set_permissions(&self.0, fs::Permissions::from_mode(self.1)));
        }
    }

    #[test]
    fn wire_format_version_rejected_encoder_and_context_line_errors() {
        assert!(matches!(
            probe_store_format_version(
                br#"{"format_version":999}"#,
                PersistedArtifactKind::EventLog,
                Some(1),
            ),
            Err(StoreError::UnsupportedFormatVersion(_))
        ));

        let mut calls = 0usize;
        let non_size_err = encode_rejected_line_bounded_with("abcdef", &mut |slice| {
            calls += 1;
            if slice.is_empty() {
                Ok(crate::file_store::SealedJsonlLine::from_raw_for_test(
                    b"{}\n".to_vec(),
                    crate::file_store::LineChainTip::GENESIS,
                ))
            } else if calls == 1 {
                Err(StoreError::RecordTooLarge { actual: 99, limit: 10 })
            } else {
                Err(StoreError::Io { op: StoreIoOp::WriteFile, kind: StoreIoErrorKind::Other })
            }
        });
        assert!(matches!(
            non_size_err,
            Err(StoreError::Io { op: StoreIoOp::WriteFile, kind: StoreIoErrorKind::Other })
        ));

        let invalid_json_cases = [
            "{1:2}",
            r#"{"format_version":1,"format_version":1,"kind":"watermark","next_id":null}"#,
            r#"{"format_version":"bad","kind":"watermark","next_id":null}"#,
            r#"{"format_version":1,"kind":"entry","id":"bad","context":[]}"#,
            r#"{"format_version":1,"kind":"watermark","next_id":"bad"}"#,
        ];
        for raw in invalid_json_cases {
            assert!(serde_json::from_slice::<ContextLogLine<String>>(raw.as_bytes()).is_err());
        }
    }

    #[test]
    fn locking_error_mappers_and_round_trip_verifier_cover_all_variants() {
        assert_eq!(map_try_lock_error(fs::TryLockError::WouldBlock), StoreError::LockHeld);
        assert_eq!(
            map_try_lock_error(fs::TryLockError::Error(io::Error::new(
                io::ErrorKind::Interrupted,
                "eintr",
            ))),
            StoreError::Io { op: StoreIoOp::LockFile, kind: StoreIoErrorKind::Interrupted }
        );
        assert_eq!(
            map_sync_file_error(io::Error::other("sync-err")),
            StoreError::Io { op: StoreIoOp::SyncFile, kind: StoreIoErrorKind::Other }
        );

        let id = ContextId::const_new::<1>();
        let ctx = Context::empty();
        assert_eq!(
            verify_context_entry_round_trip(
                Ok((
                    ContextLogLine::Entry {
                        format_version: FormatVersion::CURRENT,
                        id,
                        context: ctx.clone(),
                    },
                    crate::LogDigestStatus::Verified,
                    crate::file_store::LineChainTip::GENESIS,
                )),
                id,
                &ctx,
            ),
            Ok(())
        );
        assert_eq!(
            verify_context_entry_round_trip(
                Ok((
                    ContextLogLine::Entry {
                        format_version: FormatVersion::LEGACY_V0,
                        id,
                        context: ctx.clone(),
                    },
                    crate::LogDigestStatus::Verified,
                    crate::file_store::LineChainTip::GENESIS,
                )),
                id,
                &ctx,
            ),
            Err(StoreError::InvalidRecord(InvalidRecordReason::RoundTripMismatch))
        );
        assert_eq!(
            verify_context_entry_round_trip(
                Ok((
                    ContextLogLine::Entry {
                        format_version: FormatVersion::CURRENT,
                        id,
                        context: ctx.clone(),
                    },
                    crate::LogDigestStatus::LegacyUnchecked,
                    crate::file_store::LineChainTip::GENESIS,
                )),
                id,
                &ctx,
            ),
            Err(StoreError::InvalidRecord(InvalidRecordReason::RoundTripMismatch))
        );
        assert_eq!(
            verify_context_entry_round_trip(
                Ok((
                    ContextLogLine::Watermark {
                        format_version: FormatVersion::CURRENT,
                        next_id: Some(id),
                    },
                    crate::LogDigestStatus::Verified,
                    crate::file_store::LineChainTip::GENESIS,
                )),
                id,
                &ctx,
            ),
            Err(StoreError::InvalidRecord(InvalidRecordReason::RoundTripMismatch))
        );
        let decode_err: Result<
            (ContextLogLine<String>, crate::LogDigestStatus, crate::file_store::LineChainTip),
            StoreError,
        > = Err(StoreError::CorruptLog {
            artifact: crate::PersistedArtifactKind::ContextLog,
            reason: crate::CorruptLogReason::MalformedJson,
            line: Some(1),
        });
        assert_eq!(
            verify_context_entry_round_trip(decode_err, id, &ctx),
            Err(StoreError::InvalidRecord(InvalidRecordReason::RoundTripDecodeFailed))
        );
    }

    #[cfg(unix)]
    #[test]
    fn locking_and_open_paths_handle_directory_permission_and_identity_faults() {
        use std::os::unix::fs::PermissionsExt as _;

        let checked = (|| -> Option<()> {
            // 1. Execute-only (0o111) directory passes ensure_session_dir but fails canonicalize_and_anchor_dir.
            let dir = TempSessionDir::new("exec-only-anchor").ok()?;
            fs::create_dir_all(dir.path()).ok()?;
            let restore_exec = RestoreMode(dir.path().to_path_buf(), 0o755);
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o111)).ok()?;
            assert!(matches!(
                FileEventLogStore::open(dir.path()),
                Err(StoreError::Io { op: StoreIoOp::OpenDirectory, .. })
            ));
            assert!(matches!(
                FileContextLog::<String>::open(dir.path()),
                Err(StoreError::Io { op: StoreIoOp::OpenDirectory, .. })
            ));
            assert!(matches!(
                open_and_replay_existing_session_logs_for_dir::<String>(dir.path()),
                Err(StoreError::Io { op: StoreIoOp::OpenDirectory, .. })
            ));
            drop(restore_exec);

            // 2. locked_file_matches_path EACCES inside try_open_existing_locked_in_dir_with_hook.
            let lock_dir = TempSessionDir::new("open-existing-eacces").ok()?;
            fs::create_dir_all(lock_dir.path()).ok()?;
            let log_path = lock_dir.path().join(EVENT_LOG_FILE_NAME);
            fs::write(&log_path, b"").ok()?;
            let anchor = DirAnchor::open(lock_dir.path()).ok()?;
            let restore_lock = RestoreMode(lock_dir.path().to_path_buf(), 0o755);
            let target_dir = lock_dir.path().to_path_buf();
            let open_res = LockedFile::try_open_existing_locked_in_dir_with_hook(
                &anchor,
                lock_dir.path(),
                &log_path,
                &mut || {
                    drop(fs::set_permissions(&target_dir, fs::Permissions::from_mode(0o000)));
                },
            );
            drop(restore_lock);
            assert!(matches!(open_res, Err(StoreError::Io { op: StoreIoOp::InspectFile, .. })));

            // 3. create_new_locked_in_dir_result_with_ops DirectoryIdentityCheck rollback & AlreadyExists dir swap.
            let swap_root = TempSessionDir::new("create-locked-dir-swap").ok()?;
            fs::create_dir_all(swap_root.path()).ok()?;
            let active = swap_root.path().join("active");
            let parked = swap_root.path().join("parked");
            fs::create_dir(&active).ok()?;
            let anchor_a = DirAnchor::open(&active).ok()?;
            let log_a = active.join(EVENT_LOG_FILE_NAME);
            let res_lock_fail = LockedFile::create_new_locked_in_dir_result_with_ops(
                &anchor_a,
                &active,
                &log_a,
                &OsTempIdPort::new(),
                &mut |_| {},
                &mut |_, _| {
                    drop(fs::rename(&active, &parked));
                    drop(fs::create_dir(&active));
                    Err(StoreError::LockHeld)
                },
                &mut |a, b| fs::hard_link(a, b),
                &mut |p| fs::remove_file(p),
            );
            assert!(matches!(
                res_lock_fail,
                Err(CreateLockedError::Fatal(StoreError::RollbackFailed {
                    phase: StoreRollbackPhase::DirectoryIdentityCheck,
                    ..
                }))
            ));

            let active2 = swap_root.path().join("active2");
            let parked2 = swap_root.path().join("parked2");
            fs::create_dir(&active2).ok()?;
            let anchor_b = DirAnchor::open(&active2).ok()?;
            let log_b = active2.join(EVENT_LOG_FILE_NAME);
            let res_exists_swap = LockedFile::create_new_locked_in_dir_result_with_ops(
                &anchor_b,
                &active2,
                &log_b,
                &OsTempIdPort::new(),
                &mut |_| {},
                &mut LockedFile::lock_ref,
                &mut |_, _| Err(io::Error::new(io::ErrorKind::AlreadyExists, "exists")),
                &mut |tmp| {
                    fs::remove_file(tmp)?;
                    fs::rename(&active2, &parked2)?;
                    fs::create_dir(&active2)
                },
            );
            assert!(matches!(
                res_exists_swap,
                Err(CreateLockedError::Fatal(StoreError::IdentityLost(
                    StoreIdentityTarget::SessionDirectory,
                )))
            ));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn readonly_loader_and_append_write_failures_fail_closed() {
        use std::os::unix::fs::symlink;

        let checked = (|| -> Option<()> {
            // 1. Dangling symlink and corrupt JSON in load_snapshot_readonly.
            let ro_dir = TempSessionDir::new("ro-dangling-corrupt").ok()?;
            fs::create_dir_all(ro_dir.path()).ok()?;
            let ev_path = ro_dir.path().join(EVENT_LOG_FILE_NAME);
            symlink(ro_dir.path().join("missing-target"), &ev_path).ok()?;
            assert!(matches!(
                FileEventLogStore::load_snapshot_readonly(ro_dir.path()),
                Err(StoreError::Io { op: StoreIoOp::OpenFile, .. })
            ));
            fs::remove_file(&ev_path).ok()?;
            fs::create_dir(&ev_path).ok()?;
            assert_eq!(
                FileEventLogStore::load_snapshot_readonly(ro_dir.path()),
                Err(StoreError::InvalidPath(StorePathError::NotARegularFile))
            );
            fs::remove_dir(&ev_path).ok()?;
            fs::write(&ev_path, b"{not-json\n").ok()?;
            assert!(matches!(
                FileEventLogStore::load_snapshot_readonly(ro_dir.path()),
                Err(StoreError::CorruptLog { .. })
            ));

            // 2. Append failure on persist_rejected_with_cursor and FileContextLog::persist_context.
            let wr_dir = TempSessionDir::new("append-write-err").ok()?;
            let mut ev_store = FileEventLogStore::open(wr_dir.path()).ok()?;
            let ro_ev = OpenOptions::new().read(true).open(ev_store.path()).ok()?;
            ev_store.log = AppendLog::new(
                StoreKind::EventLog,
                ev_store.path().to_path_buf(),
                LockedFile::unchecked(ro_ev),
                0,
                crate::file_store::LineChainTip::GENESIS,
            );
            assert_eq!(
                ev_store.persist_rejected(EventId::try_new(2, 1).ok()?, "fail-append"),
                Err(StoreError::Poisoned(StoreKind::EventLog))
            );

            let (mut ctx_log, _ctxs) = FileContextLog::<String>::open(wr_dir.path()).ok()?;
            let ro_ctx = OpenOptions::new().read(true).open(ctx_log.path()).ok()?;
            ctx_log.log = AppendLog::new(
                StoreKind::ContextLog,
                ctx_log.path().to_path_buf(),
                LockedFile::unchecked(ro_ctx),
                0,
                crate::file_store::LineChainTip::GENESIS,
            );
            assert_eq!(
                ctx_log.persist_context(ContextId::const_new::<1>(), &Context::empty()),
                Err(StoreError::Poisoned(StoreKind::ContextLog))
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(unix)]
    #[test]
    fn open_session_logs_with_commit_ops_covers_all_commit_and_rollback_paths_in_one_inst() {
        #[derive(Clone, Copy)]
        enum Case {
            PrepareErr,
            CommitOk,
            CommitErr,
            VerifyErrRollbackOk,
            VerifyErrRollbackErr,
            RollbackCreatedErr,
        }

        let checked = (|| -> Option<()> {
            for case in [
                Case::PrepareErr,
                Case::CommitOk,
                Case::CommitErr,
                Case::VerifyErrRollbackOk,
                Case::VerifyErrRollbackErr,
                Case::RollbackCreatedErr,
            ] {
                let root = TempSessionDir::new("commit-ops-unified").ok()?;
                let dir = root.path().join("session");
                fs::create_dir_all(&dir).ok()?;
                if matches!(case, Case::VerifyErrRollbackOk | Case::VerifyErrRollbackErr) {
                    fs::write(dir.join(EVENT_LOG_FILE_NAME), b"").ok()?;
                    fs::write(dir.join(CONTEXT_LOG_FILE_NAME), b"").ok()?;
                }
                let mut sync_dir = DirAnchor::sync_all;
                let mut truncate = crate::sync_probe::truncate_and_sync_file;
                let mut remove = |p: &Path| fs::remove_file(p);
                let mut commit_remove = |p: &Path| {
                    if matches!(case, Case::RollbackCreatedErr) {
                        Err(io::Error::other("injected-commit-remove-err"))
                    } else {
                        fs::remove_file(p)
                    }
                };
                let res =
                    open_session_logs_with_commit_ops_for_dir::<String, StoreError, _, _, _, ()>(
                        &dir,
                        &OsTempIdPort::new(),
                        |_, _, _| {
                            if matches!(case, Case::PrepareErr) {
                                Err(StoreError::LockHeld)
                            } else {
                                Ok(())
                            }
                        },
                        |canon_dir, verify_logs| {
                            let _ = verify_logs();
                            match case {
                                Case::CommitOk | Case::PrepareErr => Ok(()),
                                Case::CommitErr | Case::RollbackCreatedErr => {
                                    Err(StoreError::LockHeld)
                                }
                                Case::VerifyErrRollbackOk | Case::VerifyErrRollbackErr => {
                                    let ev_path = canon_dir.join(EVENT_LOG_FILE_NAME);
                                    drop(fs::remove_file(&ev_path));
                                    drop(fs::write(&ev_path, b""));
                                    Ok(())
                                }
                            }
                        },
                        |()| {
                            if matches!(case, Case::VerifyErrRollbackErr) {
                                Err(StoreError::LockHeld)
                            } else {
                                Ok(())
                            }
                        },
                        &mut sync_dir,
                        &mut truncate,
                        &mut remove,
                        &mut commit_remove,
                    );
                match case {
                    Case::CommitOk => assert!(res.is_ok()),
                    Case::PrepareErr | Case::CommitErr => {
                        assert_eq!(res.err(), Some(StoreError::LockHeld));
                    }
                    Case::VerifyErrRollbackOk => assert!(matches!(
                        res.err(),
                        Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile))
                    )),
                    Case::VerifyErrRollbackErr => assert!(matches!(
                        res.err(),
                        Some(StoreError::RollbackFailed {
                            phase: StoreRollbackPhase::CommitRollback,
                            ..
                        })
                    )),
                    Case::RollbackCreatedErr => {
                        assert!(matches!(res.err(), Some(StoreError::RollbackFailed { .. })));
                    }
                }
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}
