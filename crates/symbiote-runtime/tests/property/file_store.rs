use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;
use symbiote_context::{Context, ContextId, ContextStore};
use symbiote_event_log::EventId;

use super::{
    CONTEXT_LOG_FILE_NAME, CONTEXTS_FILE_NAME, EVENT_LOG_FILE_NAME, FileContextLog,
    FileEventLogStore, SessionPersistence, load_context_store, save_context_store,
};
use crate::event_store::{ContextStoreSink as _, EventLogStore, StoreError};

static PROP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_PROP_DIR_ATTEMPTS: usize = 64;

struct PropTempDir {
    owned_parent: PathBuf,
    session_path: PathBuf,
}

impl PropTempDir {
    fn new() -> io::Result<Self> {
        Self::create_in(&std::env::temp_dir(), &PROP_DIR_COUNTER, MAX_PROP_DIR_ATTEMPTS)
    }

    fn create_in(base: &Path, counter: &AtomicU64, max_attempts: usize) -> io::Result<Self> {
        let pid = std::process::id();
        for _ in 0..max_attempts {
            let seq = counter.fetch_add(1, Ordering::Relaxed);
            let owned_parent = base.join(format!("symbiote-file-store-prop-{pid}-{seq}"));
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
                "failed to create exclusive prop temp dir under `{}` after {max_attempts} attempts",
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

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.owned_parent));
    }
}

mod file_event_log_store {
    use super::*;

    mod event_log_store {
        use std::collections::BTreeMap;

        use symbiote_atlas::{PatternId, PatternVersion, sequence};
        use symbiote_event_log::{Accepted, EventLog, Proposal};
        use symbiote_kernel::{CapabilityId, Fact, JobId};
        use symbiote_petri::GuardTag;

        use super::*;
        use crate::{
            AcceptedReportMetadata, ExpansionProposalIdentity, JobReportCursor, JobReportSeq,
            WorkerReportDigest,
        };

        fn sample_worker_succeeded(
            seq: u64,
            job: JobId,
            outcome: GuardTag,
            with_expansion: bool,
        ) -> Option<Accepted<Fact>> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let id = EventId::try_new(2, seq).ok()?;
            let mut log = EventLog::<Fact>::new();
            let fact = Fact::JobSucceeded {
                job,
                outcome,
                output_context_id: ContextId::const_new::<2>(),
                proposed_expansion: with_expansion.then_some(wf),
                causes: Vec::new(),
            };
            log.admit(Proposal::<Fact, ()>::new(id, fact), |_, _| Ok::<(), ()>(())).ok()
        }

        mod persist_accepted_with_metadata {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(12))]

                #[test]
                fn round_trips_any_report_metadata_across_close_and_reopen(
                    high in any::<u64>(),
                    low in any::<u64>(),
                    suffix in "[a-z0-9]{1,8}",
                    ver_raw in prop::option::of(1u16..=32),
                    outcome_raw in 1u16..=16,
                    cursor_raw in prop::option::of(1u64..=64),
                ) {
                    let j1 = JobId::const_new::<1>();
                    let cursor = match cursor_raw {
                        Some(raw) => JobReportSeq::try_from_u64(raw).map(JobReportCursor::Next),
                        None => Some(JobReportCursor::Exhausted),
                    };
                    if let (Ok(dir), Ok(pid), Some(outcome), Some(cursor)) = (
                        PropTempDir::new(),
                        PatternId::try_new(format!("pat/{suffix}")),
                        GuardTag::try_from_u16(outcome_raw),
                        cursor,
                    )
                        && let Some(ev) = sample_worker_succeeded(1, j1, outcome, true)
                    {
                        let version = ver_raw.and_then(PatternVersion::try_from_u16);
                        let resolved_ver = version.unwrap_or(PatternVersion::const_new::<1>());
                        let meta = AcceptedReportMetadata {
                            report_digest: Some(WorkerReportDigest::from_parts(high, low)),
                            expansion_identity: Some(ExpansionProposalIdentity::PatternRef {
                                id: pid.clone(),
                                version,
                            }),
                            resolved_pattern: Some((pid, resolved_ver)),
                            succeeded_outcome: Some(outcome),
                            job_report_cursor: Some((j1, cursor)),
                        };
                        {
                            let Ok(mut store) = FileEventLogStore::open(dir.path()) else {
                                return Err(TestCaseError::fail("open failed"));
                            };
                            prop_assert_eq!(
                                store.persist_accepted_with_metadata(&ev, &meta),
                                Ok(())
                            );
                            prop_assert_eq!(
                                store.accepted_report_metadata(ev.id()),
                                Some(meta.clone())
                            );
                            prop_assert_eq!(
                                store.job_report_cursors(),
                                BTreeMap::from([(j1, cursor)])
                            );
                        }
                        let Ok(reopened) = FileEventLogStore::open(dir.path()) else {
                            return Err(TestCaseError::fail("reopen failed"));
                        };
                        prop_assert_eq!(reopened.accepted_report_metadata(ev.id()), Some(meta));
                        prop_assert_eq!(
                            reopened.job_report_cursors(),
                            BTreeMap::from([(j1, cursor)])
                        );
                    }
                }
            }
        }

        mod accepted_report_metadata {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(12))]

                #[test]
                fn returns_none_for_unrecorded_ids_and_exact_metadata_when_recorded(
                    raw_digest in any::<u128>(),
                ) {
                    let j1 = JobId::const_new::<1>();
                    if let (Ok(dir), Some(ev), Ok(other_id)) = (
                        PropTempDir::new(),
                        sample_worker_succeeded(1, j1, GuardTag::const_new::<1>(), true),
                        EventId::try_new(2, 99),
                    ) {
                        let ev_id = ev.id();
                        let meta = AcceptedReportMetadata {
                            report_digest: Some(WorkerReportDigest::from_u128(raw_digest)),
                            expansion_identity: Some(ExpansionProposalIdentity::Inline),
                            resolved_pattern: None,
                            succeeded_outcome: Some(GuardTag::const_new::<1>()),
                            job_report_cursor: None,
                        };
                        let Ok(mut store) = FileEventLogStore::open(dir.path()) else {
                            return Err(TestCaseError::fail("open failed"));
                        };
                        prop_assert_eq!(store.accepted_report_metadata(ev_id), None);
                        prop_assert_eq!(
                            store.persist_accepted_with_metadata(&ev, &meta),
                            Ok(())
                        );
                        drop(store);
                        let Ok(reopened) = FileEventLogStore::open(dir.path()) else {
                            return Err(TestCaseError::fail("reopen failed"));
                        };
                        prop_assert_eq!(reopened.accepted_report_metadata(ev_id), Some(meta));
                        prop_assert_eq!(reopened.accepted_report_metadata(other_id), None);
                    }
                }
            }
        }

        mod persist_rejected {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(12))]

                #[test]
                fn persists_rejected_idempotently_across_reopen(
                    seq in 1u64..=64,
                    reason in "[a-zA-Z0-9 _-]{0,32}",
                ) {
                    if let (Ok(dir), Ok(id)) = (PropTempDir::new(), EventId::try_new(2, seq)) {
                        {
                            let Ok(mut store) = FileEventLogStore::open(dir.path()) else {
                                return Err(TestCaseError::fail("open failed"));
                            };
                            prop_assert_eq!(store.persist_rejected(id, &reason), Ok(()));
                            prop_assert_eq!(store.persist_rejected(id, &reason), Ok(()));
                        }
                        let Ok(reopened) = FileEventLogStore::open(dir.path()) else {
                            return Err(TestCaseError::fail("reopen failed"));
                        };
                        prop_assert_eq!(reopened.rejected_reasons(), vec![(id, reason)]);
                    }
                }
            }
        }

        mod persist_rejected_with_cursor {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(12))]

                #[test]
                fn persists_rejected_cursors_monotonically_across_reopen(
                    updates in prop::collection::vec((1u64..=8, prop::option::of(1u64..=32)), 1..=8)
                ) {
                    if let Ok(dir) = PropTempDir::new() {
                        let j1 = JobId::const_new::<1>();
                        let mut max_cursor = None::<JobReportCursor>;
                        {
                            let Ok(mut store) = FileEventLogStore::open(dir.path()) else {
                                return Err(TestCaseError::fail("open failed"));
                            };
                            for (ev_seq, cursor_raw) in updates {
                                let cursor = match cursor_raw {
                                    Some(raw) => {
                                        JobReportSeq::try_from_u64(raw).map(JobReportCursor::Next)
                                    }
                                    None => Some(JobReportCursor::Exhausted),
                                };
                                if let (Ok(id), Some(cursor)) = (EventId::try_new(2, ev_seq), cursor)
                                {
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
                        }
                        let Ok(reopened) = FileEventLogStore::open(dir.path()) else {
                            return Err(TestCaseError::fail("reopen failed"));
                        };
                        if let Some(expected) = max_cursor {
                            prop_assert_eq!(
                                reopened.job_report_cursors().get(&j1).copied(),
                                Some(expected)
                            );
                        }
                    }
                }
            }
        }

        mod persist_job_report_cursor {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(12))]

                #[test]
                fn persists_standalone_cursors_monotonically_across_reopen(
                    updates in prop::collection::vec((1u64..=3, prop::option::of(1u64..=32)), 1..=8)
                ) {
                    if let Ok(dir) = PropTempDir::new() {
                        let mut expected: BTreeMap<JobId, JobReportCursor> = BTreeMap::new();
                        {
                            let Ok(mut store) = FileEventLogStore::open(dir.path()) else {
                                return Err(TestCaseError::fail("open failed"));
                            };
                            for (job_raw, seq_raw) in updates {
                                let cursor = match seq_raw {
                                    Some(raw) => {
                                        JobReportSeq::try_from_u64(raw).map(JobReportCursor::Next)
                                    }
                                    None => Some(JobReportCursor::Exhausted),
                                };
                                if let (Some(job), Some(cursor)) = (JobId::try_from_u64(job_raw), cursor) {
                                    prop_assert_eq!(
                                        store.persist_job_report_cursor(job, cursor),
                                        Ok(())
                                    );
                                    let _ = expected
                                        .entry(job)
                                        .and_modify(|cur| *cur = cur.max_cursor(cursor))
                                        .or_insert(cursor);
                                }
                            }
                        }
                        let Ok(reopened) = FileEventLogStore::open(dir.path()) else {
                            return Err(TestCaseError::fail("reopen failed"));
                        };
                        prop_assert_eq!(reopened.job_report_cursors(), expected);
                    }
                }
            }
        }

        mod job_report_cursors {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(12))]

                #[test]
                fn matches_maximum_persisted_cursor_after_reopen(
                    pairs in prop::collection::vec((1u64..=3, prop::option::of(1u64..=32)), 0..=8)
                ) {
                    if let Ok(dir) = PropTempDir::new() {
                        let mut expected: BTreeMap<JobId, JobReportCursor> = BTreeMap::new();
                        {
                            let Ok(mut store) = FileEventLogStore::open(dir.path()) else {
                                return Err(TestCaseError::fail("open failed"));
                            };
                            for (job_raw, seq_raw) in pairs {
                                let cursor = match seq_raw {
                                    Some(raw) => {
                                        JobReportSeq::try_from_u64(raw).map(JobReportCursor::Next)
                                    }
                                    None => Some(JobReportCursor::Exhausted),
                                };
                                if let (Some(job), Some(cursor)) = (JobId::try_from_u64(job_raw), cursor) {
                                    prop_assert_eq!(
                                        store.persist_job_report_cursor(job, cursor),
                                        Ok(())
                                    );
                                    let _ = expected
                                        .entry(job)
                                        .and_modify(|cur| *cur = cur.max_cursor(cursor))
                                        .or_insert(cursor);
                                }
                            }
                        }
                        let Ok(reopened) = FileEventLogStore::open(dir.path()) else {
                            return Err(TestCaseError::fail("reopen failed"));
                        };
                        prop_assert_eq!(reopened.job_report_cursors(), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn prop_temp_dir_preserves_preexisting_marker_on_collision_and_early_error() {
        let sandbox = PropTempDir::new();
        assert!(sandbox.is_ok());
        if let Ok(sandbox) = sandbox {
            let base = sandbox.parent_path();
            let pid = std::process::id();
            let colliding = base.join(format!("symbiote-file-store-prop-{pid}-0"));
            let marker = colliding.join("owner");
            assert!(fs::create_dir(&colliding).is_ok());
            assert!(fs::write(&marker, b"previous owner").is_ok());

            assert!(PropTempDir::create_in(base, &AtomicU64::new(0), 1).is_err());
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));

            let owned = PropTempDir::create_in(base, &AtomicU64::new(0), 4);
            assert!(owned.is_ok());
            if let Ok(dir) = owned {
                let owned_parent = dir.parent_path().to_path_buf();
                assert!(!dir.path().exists());
                assert!(fs::write(dir.path(), b"blocker").is_ok());
                assert!(FileEventLogStore::open(dir.path()).is_err());
                drop(dir);
                assert!(!owned_parent.exists());
            }
            assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("previous owner"));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn persists_distinct_rejected_ids_and_reopens_with_exact_order(
            seqs in prop::collection::vec(1u64..=32, 0..=16)
        ) {
            let dir = PropTempDir::new();
            prop_assert!(dir.is_ok());
            if let Ok(dir) = dir {
                let opened = FileEventLogStore::open(dir.path());
                prop_assert!(opened.is_ok());
                if let Ok(mut store) = opened {
                    let mut expected = Vec::new();
                    for seq in seqs {
                        if let Ok(id) = EventId::try_new(2, seq) {
                            prop_assert_eq!(store.persist_rejected(id, "refused"), Ok(()));
                            if !expected.contains(&id) {
                                expected.push(id);
                            }
                        }
                    }
                    drop(store);

                    let reopened = FileEventLogStore::open(dir.path());
                    prop_assert!(reopened.is_ok());
                    if let Ok(after) = reopened {
                        let snap = after.load_snapshot();
                        prop_assert!(snap.is_ok());
                        if let Ok(snapshot) = snap {
                            prop_assert_eq!(snapshot.rejected, expected);
                            prop_assert!(snapshot.accepted.is_empty());
                        }
                    }
                }
            }
        }
    }
    mod open {
        use std::io::Write as _;

        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(12))]

            #[test]
            fn replays_truncates_torn_tail_and_rejects_lock_contention(
                seqs in prop::collection::vec(1u64..=32, 0..=8),
                torn_tail in any::<bool>(),
            ) {
                let dir = PropTempDir::new();
                prop_assert!(dir.is_ok());
                if let Ok(dir) = dir {
                    let opened = FileEventLogStore::open(dir.path());
                    prop_assert!(opened.is_ok());
                    if let Ok(mut store) = opened {
                        let mut expected = Vec::new();
                        for seq in seqs {
                            let id = EventId::try_new(2, seq);
                            prop_assert!(id.is_ok());
                            if let Ok(id) = id {
                                prop_assert_eq!(store.persist_rejected(id, "refused"), Ok(()));
                                if !expected.contains(&id) {
                                    expected.push(id);
                                }
                            }
                        }
                        prop_assert_eq!(FileEventLogStore::open(dir.path()).err(), Some(StoreError::LockHeld));
                        drop(store);

                        let log_path = dir.path().join(EVENT_LOG_FILE_NAME);
                        let clean_bytes = fs::read(&log_path);
                        prop_assert!(clean_bytes.is_ok());
                        if let Ok(clean_bytes) = clean_bytes {
                            if torn_tail {
                                let f = fs::OpenOptions::new().append(true).open(&log_path);
                                prop_assert!(f.is_ok());
                                if let Ok(mut f) = f {
                                    let wrote =
                                        f.write_all(b"{\"kind\":\"rejected\",\"torn").is_ok();
                                    prop_assert!(wrote);
                                }
                            }

                            let reopened = FileEventLogStore::open(dir.path());
                            prop_assert!(reopened.is_ok());
                            if let Ok(after) = reopened {
                                prop_assert_eq!(
                                    after.load_snapshot().map(|s| s.rejected),
                                    Ok(expected)
                                );
                                drop(after);
                                prop_assert_eq!(fs::read(&log_path).ok(), Some(clean_bytes));
                            }
                        }
                    }
                }
            }

            #[cfg(unix)]
            #[test]
            fn rejects_replaced_temp_publication_and_preserves_any_replacement_bytes(
                payload in prop::collection::vec(any::<u8>(), 0..=64),
            ) {
                let Ok(dir) = PropTempDir::new() else {
                    return Err(TestCaseError::fail("failed to create temp dir"));
                };
                prop_assert!(fs::create_dir_all(dir.path()).is_ok());
                let target = dir.path().join(EVENT_LOG_FILE_NAME);
                let replacement = payload.clone();
                let mut captured_tmp: Option<PathBuf> = None;
                let res = super::super::super::LockedFile::create_new_locked_with_hook(
                    &target,
                    |tmp_path| {
                        captured_tmp = Some(tmp_path.to_path_buf());
                        drop(fs::remove_file(tmp_path));
                        drop(fs::write(tmp_path, &replacement));
                    },
                );
                let is_mismatch = matches!(
                    res,
                    Err(StoreError::IdentityLost(crate::StoreIdentityTarget::TempFile))
                );
                prop_assert!(is_mismatch);
                prop_assert!(!target.exists());
                let Some(replaced_tmp) = captured_tmp else {
                    return Err(TestCaseError::fail("before_publish did not run"));
                };
                prop_assert_eq!(fs::read(&replaced_tmp).ok(), Some(payload));
            }

            #[test]
            fn outer_opener_propagates_cleanup_errors_without_reopening_leaked_file(
                reason in "[a-z0-9_-]{3,24}",
                race_competitor in any::<bool>(),
            ) {
                let Ok(dir) = PropTempDir::new() else {
                    return Err(TestCaseError::fail("failed to create temp dir"));
                };
                prop_assert!(fs::create_dir_all(dir.path()).is_ok());
                let target = dir.path().join(EVENT_LOG_FILE_NAME);
                let target_for_publish = target.clone();
                let err_label = reason;
                let res = super::super::super::LockedFile::open_or_create_locked_with_ops(
                    &target,
                    || {},
                    move |_| {
                        if race_competitor {
                            drop(fs::write(&target_for_publish, b"raced"));
                        }
                    },
                    super::super::super::LockedFile::lock_ref,
                    super::super::super::hard_link_path,
                    move |_: &Path| Err(io::Error::other(err_label.clone())),
                );
                let has_cleanup_err = matches!(
                    res,
                    Err(
                        StoreError::RollbackFailed {
                            phase: crate::StoreRollbackPhase::TempFileCleanup
                                | crate::StoreRollbackPhase::LogRollback,
                            ..
                        } | StoreError::Io { op: crate::StoreIoOp::RemoveFile, .. }
                    )
                );
                prop_assert!(has_cleanup_err);
            }
        }
    }
    mod load_snapshot_readonly_with_integrity {
        use super::*;
        use crate::{
            CorruptLogReason, LogDigestStatus, LogIntegrity, LogTailHealth, PersistedArtifactKind,
        };

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn detects_single_byte_tamper_missing_digest_and_tracks_legacy_and_torn_tail(
                seq in 1u64..=1000,
                reason_body in "[a-z]{3,16}",
            ) {
                let Ok(dir) = PropTempDir::new() else {
                    return Err(TestCaseError::fail("temp dir"));
                };
                let Ok(mut store) = FileEventLogStore::open(dir.path()) else {
                    return Err(TestCaseError::fail("open"));
                };
                let Ok(ev_id) = EventId::try_new(2, seq) else {
                    return Err(TestCaseError::fail("event id"));
                };
                prop_assert_eq!(store.persist_rejected(ev_id, &reason_body), Ok(()));
                prop_assert_eq!(store.digest_status(), LogDigestStatus::Verified);
                drop(store);

                let Ok((snap, integrity)) =
                    FileEventLogStore::load_snapshot_readonly_with_integrity(dir.path())
                else {
                    return Err(TestCaseError::fail("readonly integrity"));
                };
                prop_assert_eq!(snap.rejected, vec![ev_id]);
                prop_assert_eq!(
                    integrity,
                    LogIntegrity {
                        tail_health: LogTailHealth::Clean,
                        digest_status: LogDigestStatus::Verified,
                    }
                );

                // Flip one character in the reason -> LineDigestMismatch.
                let path = dir.path().join(EVENT_LOG_FILE_NAME);
                let Ok(orig) = fs::read_to_string(&path) else {
                    return Err(TestCaseError::fail("read"));
                };
                let mut mutated = orig.as_bytes().to_vec();
                let Some(pos) = orig.find(&reason_body) else {
                    return Err(TestCaseError::fail("find reason"));
                };
                mutated[pos] = if mutated[pos] == b'a' { b'b' } else { b'a' };
                prop_assert!(fs::write(&path, &mutated).is_ok());
                prop_assert_eq!(
                    FileEventLogStore::load_snapshot_readonly_with_integrity(dir.path()),
                    Err(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::EventLog,
                        reason: CorruptLogReason::LineDigestMismatch,
                        line: Some(1),
                    })
                );

                // Strip line_digest from V3 -> LineDigestMissing.
                let Some(digest_idx) = orig.find(",\"line_digest\":\"") else {
                    return Err(TestCaseError::fail("find line_digest"));
                };
                let stripped = format!("{}}}\n", &orig[..digest_idx]);
                prop_assert!(fs::write(&path, stripped).is_ok());
                prop_assert_eq!(
                    FileEventLogStore::load_snapshot_readonly_with_integrity(dir.path()),
                    Err(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::EventLog,
                        reason: CorruptLogReason::LineDigestMissing,
                        line: Some(1),
                    })
                );

                // Closing brace corrupted to `]` (same length): LHS of digest slot matches, RHS fails -> MalformedJson.
                if let Some(trimmed) = orig.strip_suffix("}\n") {
                    let bad_end = format!("{trimmed}]\n");
                    prop_assert!(fs::write(&path, bad_end).is_ok());
                    prop_assert_eq!(
                        FileEventLogStore::load_snapshot_readonly_with_integrity(dir.path()),
                        Err(StoreError::CorruptLog {
                            artifact: PersistedArtifactKind::EventLog,
                            reason: CorruptLogReason::MalformedJson,
                            line: Some(1),
                        })
                    );
                }

                // Legacy V2 line -> LegacyUnchecked.
                let legacy_prefix =
                    orig[..digest_idx].replace("\"format_version\":3", "\"format_version\":2");
                let legacy_line = format!("{legacy_prefix}}}\n");
                prop_assert!(fs::write(&path, legacy_line).is_ok());
                let Ok((_, leg_int)) =
                    FileEventLogStore::load_snapshot_readonly_with_integrity(dir.path())
                else {
                    return Err(TestCaseError::fail("legacy load"));
                };
                prop_assert_eq!(leg_int.digest_status, LogDigestStatus::LegacyUnchecked);
                prop_assert_eq!(leg_int.tail_health, LogTailHealth::Clean);

                // Forged digest on V2 (matching genesis chain) -> LineDigestMismatch via check_line_digest_requirement.
                let forged_tip =
                    super::super::super::wire::LineChainTip::GENESIS.advance(legacy_prefix.as_bytes());
                let Ok(forged_hex) = core::str::from_utf8(forged_tip.as_bytes()) else {
                    return Err(TestCaseError::fail("utf8 hex"));
                };
                let forged_line =
                    format!("{legacy_prefix},\"line_digest\":\"sha256:{forged_hex}\"}}\n");
                prop_assert!(fs::write(&path, forged_line).is_ok());
                prop_assert_eq!(
                    FileEventLogStore::load_snapshot_readonly_with_integrity(dir.path()),
                    Err(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::EventLog,
                        reason: CorruptLogReason::LineDigestMismatch,
                        line: Some(1),
                    })
                );

                // Future V4 with unrecognized 71-byte line_digest -> UnsupportedFormatVersion.
                let v4_prefix = orig[..digest_idx]
                    .replace("\"format_version\":3", "\"format_version\":4");
                let v4_line = format!("{v4_prefix},\"line_digest\":\"blake3:{forged_hex}\"}}\n");
                prop_assert!(fs::write(&path, v4_line).is_ok());
                let is_v4_unsupported = matches!(
                    FileEventLogStore::load_snapshot_readonly_with_integrity(dir.path()),
                    Err(StoreError::UnsupportedFormatVersion(err)) if err.found() == 4
                );
                prop_assert!(is_v4_unsupported);

                // Missing/non-regular file + missing dir + torn tail.
                let torn_payload = format!("{orig}{{\"torn\"");
                prop_assert!(fs::write(&path, torn_payload).is_ok());
                let Ok((_, torn_int)) =
                    FileEventLogStore::load_snapshot_readonly_with_integrity(dir.path())
                else {
                    return Err(TestCaseError::fail("torn load"));
                };
                prop_assert_eq!(torn_int.tail_health, LogTailHealth::TornTrailingLine);
                prop_assert_eq!(torn_int.digest_status, LogDigestStatus::Verified);
                prop_assert!(fs::remove_file(&path).is_ok());
                prop_assert!(
                    FileEventLogStore::load_snapshot_readonly_with_integrity(dir.path()).is_err()
                );
                prop_assert!(fs::create_dir(&path).is_ok());
                prop_assert!(
                    FileEventLogStore::load_snapshot_readonly_with_integrity(dir.path()).is_err()
                );
                prop_assert!(
                    FileEventLogStore::load_snapshot_readonly_with_integrity(
                        dir.path().join("absent")
                    )
                    .is_err()
                );
            }
        }
    }

    mod digest_status {
        use super::*;
        use crate::LogDigestStatus;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn matches_v3_or_legacy_input(is_legacy in any::<bool>(), seq in 1u64..=100) {
                let Ok(dir) = PropTempDir::new() else {
                    return Err(TestCaseError::fail("temp dir"));
                };
                if is_legacy {
                    prop_assert!(fs::create_dir_all(dir.path()).is_ok());
                    let line = format!(
                        "{{\"kind\":\"rejected\",\"format_version\":2,\"id\":{{\"producer\":2,\"seq\":{seq}}},\"reason\":\"r\"}}\n"
                    );
                    prop_assert!(fs::write(dir.path().join(EVENT_LOG_FILE_NAME), line).is_ok());
                    let Ok(store) = FileEventLogStore::open(dir.path()) else {
                        return Err(TestCaseError::fail("open legacy"));
                    };
                    prop_assert_eq!(store.digest_status(), LogDigestStatus::LegacyUnchecked);
                } else {
                    let Ok(mut store) = FileEventLogStore::open(dir.path()) else {
                        return Err(TestCaseError::fail("open fresh"));
                    };
                    let Ok(ev_id) = EventId::try_new(2, seq) else {
                        return Err(TestCaseError::fail("id"));
                    };
                    prop_assert_eq!(store.persist_rejected(ev_id, "v3"), Ok(()));
                    drop(store);
                    let Ok(reopened) = FileEventLogStore::open(dir.path()) else {
                        return Err(TestCaseError::fail("reopen v3"));
                    };
                    prop_assert_eq!(reopened.digest_status(), LogDigestStatus::Verified);
                }
            }
        }
    }
}

mod file_context_log {
    use super::*;

    mod open {
        use std::io::Write as _;

        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(12))]

            #[test]
            fn replays_truncates_torn_tail_and_rejects_lock_contention(
                entries in prop::collection::vec(prop::collection::vec("[a-z]{1,6}", 1..=3), 0..=6),
                torn_tail in any::<bool>(),
            ) {
                let dir = PropTempDir::new();
                prop_assert!(dir.is_ok());
                if let Ok(dir) = dir {
                    let opened = FileContextLog::<String>::open(dir.path());
                    prop_assert!(opened.is_ok());
                    if let Ok((mut log, mut store)) = opened {
                        let mut expected_contexts = Vec::new();
                        for items in entries {
                            let ctx = Context::try_new(items);
                            prop_assert!(ctx.is_ok());
                            if let Ok(ctx) = ctx {
                                let interned = store.intern_with_persist(ctx.clone(), |id, c| {
                                    log.persist_context(id, c)
                                });
                                let Ok(Ok(id)) = interned else {
                                    return Err(TestCaseError::fail(format!(
                                        "intern_with_persist failed: {interned:?}"
                                    )));
                                };
                                prop_assert_eq!(store.get(id), Some(&ctx));
                                if !expected_contexts.contains(&ctx) {
                                    expected_contexts.push(ctx);
                                }
                            }
                        }
                        let expected_entries = store.entries();
                        prop_assert_eq!(expected_entries.len(), expected_contexts.len());
                        prop_assert_eq!(
                            FileContextLog::<String>::open(dir.path()).err(),
                            Some(StoreError::LockHeld)
                        );
                        drop(log);

                        let log_path = dir.path().join(CONTEXT_LOG_FILE_NAME);
                        let clean_bytes = fs::read(&log_path);
                        prop_assert!(clean_bytes.is_ok());
                        if let Ok(clean_bytes) = clean_bytes {
                            if torn_tail {
                                let f = fs::OpenOptions::new().append(true).open(&log_path);
                                prop_assert!(f.is_ok());
                                if let Ok(mut f) = f {
                                    let wrote =
                                        f.write_all(b"{\"kind\":\"entry\",\"torn").is_ok();
                                    prop_assert!(wrote);
                                }
                            }

                            let reopened = FileContextLog::<String>::open(dir.path());
                            prop_assert!(reopened.is_ok());
                            if let Ok((after_log, after_store)) = reopened {
                                prop_assert_eq!(after_store.entries(), expected_entries);
                                drop(after_log);
                                prop_assert_eq!(fs::read(&log_path).ok(), Some(clean_bytes));
                            }
                        }
                    }
                }
            }
        }
    }

    mod load_readonly {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn rejects_oversized_raw_entry_before_trailing_corrupt_lines(
                extra_bytes in 1usize..=64,
            ) {
                let Ok(dir) = PropTempDir::new() else {
                    return Err(TestCaseError::fail("failed to create temp dir"));
                };
                if fs::create_dir_all(dir.path()).is_err() {
                    return Err(TestCaseError::fail("failed to create session dir"));
                }
                let path = dir.path().join(CONTEXT_LOG_FILE_NAME);
                let over = "a".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES + extra_bytes);
                let payload = format!(
                    r#"{{"kind":"entry","id":1,"context":["{over}"]}}"#
                ) + "\n{malformed-line-2\n";
                if fs::write(&path, payload).is_err() {
                    return Err(TestCaseError::fail("failed to write context log"));
                }
                let res = FileContextLog::<String>::load_readonly(dir.path());
                prop_assert_eq!(
                    res,
                    Err(StoreError::CorruptLog {
                        artifact: crate::PersistedArtifactKind::ContextLog,
                        reason: crate::CorruptLogReason::MalformedJson,
                        line: Some(1),
                    })
                );
            }
        }
    }

    mod load_readonly_with_integrity {
        use super::*;
        use crate::{
            CorruptLogReason, LogDigestStatus, LogIntegrity, LogTailHealth, PersistedArtifactKind,
        };

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn detects_tampered_context_item_missing_digest_and_tracks_legacy_and_torn_tail(
                item in "[a-z]{3,16}",
            ) {
                let Ok(dir) = PropTempDir::new() else {
                    return Err(TestCaseError::fail("temp dir"));
                };
                prop_assert!(fs::create_dir_all(dir.path()).is_ok());
                let Ok((empty, empty_int)) =
                    FileContextLog::<String>::load_readonly_with_integrity(dir.path())
                else {
                    return Err(TestCaseError::fail("empty"));
                };
                prop_assert!(empty.is_empty());
                prop_assert_eq!(
                    empty_int,
                    LogIntegrity {
                        tail_health: LogTailHealth::Clean,
                        digest_status: LogDigestStatus::Verified,
                    }
                );

                let Ok((mut log, mut store)) = FileContextLog::<String>::open(dir.path()) else {
                    return Err(TestCaseError::fail("open"));
                };
                let Ok(ctx) = Context::try_new(vec![item.clone()]) else {
                    return Err(TestCaseError::fail("ctx"));
                };
                let Ok(id) = store.intern(ctx.clone()) else {
                    return Err(TestCaseError::fail("intern"));
                };
                prop_assert_eq!(log.persist_context(id, &ctx), Ok(()));
                drop(log);

                let Ok((loaded, int)) =
                    FileContextLog::<String>::load_readonly_with_integrity(dir.path())
                else {
                    return Err(TestCaseError::fail("load"));
                };
                prop_assert_eq!(loaded.get(id), Some(&ctx));
                prop_assert_eq!(int.digest_status, LogDigestStatus::Verified);
                prop_assert_eq!(int.tail_health, LogTailHealth::Clean);

                let path = dir.path().join(CONTEXT_LOG_FILE_NAME);
                let Ok(orig) = fs::read_to_string(&path) else {
                    return Err(TestCaseError::fail("read"));
                };
                let mut mutated = orig.as_bytes().to_vec();
                let Some(pos) = orig.find(&item) else {
                    return Err(TestCaseError::fail("find item"));
                };
                mutated[pos] = if mutated[pos] == b'a' { b'b' } else { b'a' };
                prop_assert!(fs::write(&path, &mutated).is_ok());
                prop_assert_eq!(
                    FileContextLog::<String>::load_readonly_with_integrity(dir.path()),
                    Err(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::ContextLog,
                        reason: CorruptLogReason::LineDigestMismatch,
                        line: Some(1),
                    })
                );

                let Some(digest_idx) = orig.find(",\"line_digest\":\"") else {
                    return Err(TestCaseError::fail("find digest"));
                };
                let stripped = format!("{}}}\n", &orig[..digest_idx]);
                prop_assert!(fs::write(&path, stripped).is_ok());
                prop_assert_eq!(
                    FileContextLog::<String>::load_readonly_with_integrity(dir.path()),
                    Err(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::ContextLog,
                        reason: CorruptLogReason::LineDigestMissing,
                        line: Some(1),
                    })
                );

                let legacy_v2 = format!(
                    "{}}}\n",
                    orig[..digest_idx].replace("\"format_version\":3", "\"format_version\":2")
                );
                prop_assert!(fs::write(&path, &legacy_v2).is_ok());
                let Ok((_, leg_int)) =
                    FileContextLog::<String>::load_readonly_with_integrity(dir.path())
                else {
                    return Err(TestCaseError::fail("legacy"));
                };
                prop_assert_eq!(leg_int.digest_status, LogDigestStatus::LegacyUnchecked);

                let torn_payload = format!("{orig}{{\"torn\"");
                prop_assert!(fs::write(&path, torn_payload).is_ok());
                let Ok((_, torn_int)) =
                    FileContextLog::<String>::load_readonly_with_integrity(dir.path())
                else {
                    return Err(TestCaseError::fail("torn"));
                };
                prop_assert_eq!(torn_int.tail_health, LogTailHealth::TornTrailingLine);
                prop_assert_eq!(torn_int.digest_status, LogDigestStatus::Verified);

                prop_assert!(fs::remove_file(&path).is_ok());
                prop_assert!(fs::create_dir(&path).is_ok());
                prop_assert!(
                    FileContextLog::<String>::load_readonly_with_integrity(dir.path()).is_err()
                );
                prop_assert!(
                    FileContextLog::<String>::load_readonly_with_integrity(
                        dir.path().join("absent")
                    )
                    .is_err()
                );
            }
        }
    }

    mod persist_watermark {
        use std::num::NonZeroU64;

        use super::*;
        use crate::file_store::LockedFile;
        use crate::{
            CorruptLogReason, LogDigestStatus, MAX_CONTEXT_LOG_LINE_BYTES, MAX_CONTEXT_LOG_LINES,
            PersistedArtifactKind, StoreCapacityResource, StoreKind,
        };

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn chains_watermark_and_enforces_capacity_size_and_poison_guards(
                item in "[a-z]{1,12}",
                raw_next in 2u64..=64,
            ) {
                let Ok(dir) = PropTempDir::new() else {
                    return Err(TestCaseError::fail("temp dir"));
                };
                let Ok((mut log, mut store)) = FileContextLog::<String>::open(dir.path()) else {
                    return Err(TestCaseError::fail("open"));
                };
                let Ok(ctx) = Context::try_new(vec![item]) else {
                    return Err(TestCaseError::fail("ctx"));
                };
                let Ok(id) = store.intern(ctx.clone()) else {
                    return Err(TestCaseError::fail("intern"));
                };
                prop_assert_eq!(log.persist_context(id, &ctx), Ok(()));
                let next_id = NonZeroU64::new(raw_next).and_then(|nz| ContextId::try_new(nz).ok());
                prop_assert_eq!(log.persist_watermark(next_id), Ok(()));

                let Ok((loaded, integrity)) =
                    FileContextLog::<String>::load_readonly_with_integrity(dir.path())
                else {
                    return Err(TestCaseError::fail("load"));
                };
                prop_assert_eq!(loaded.get(id), Some(&ctx));
                prop_assert_eq!(loaded.next_id(), next_id);
                prop_assert_eq!(integrity.digest_status, LogDigestStatus::Verified);

                let Ok(raw) = fs::read(log.path()) else {
                    return Err(TestCaseError::fail("read"));
                };
                let mut lines: Vec<&[u8]> = raw.split_inclusive(|b| *b == b'\n').collect();
                prop_assert_eq!(lines.len(), 2);
                lines.swap(0, 1);
                let Ok(swap_dir) = PropTempDir::new() else {
                    return Err(TestCaseError::fail("swap dir"));
                };
                prop_assert!(fs::create_dir_all(swap_dir.path()).is_ok());
                prop_assert!(
                    fs::write(swap_dir.path().join(CONTEXT_LOG_FILE_NAME), lines.concat()).is_ok()
                );
                prop_assert_eq!(
                    FileContextLog::<String>::load_readonly_with_integrity(swap_dir.path()),
                    Err(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::ContextLog,
                        reason: CorruptLogReason::LineDigestMismatch,
                        line: Some(1),
                    })
                );

                log.max_lines = 2;
                prop_assert_eq!(
                    log.persist_watermark(next_id),
                    Err(StoreError::CapacityExceeded {
                        resource: StoreCapacityResource::ContextLogLines,
                        limit: 2,
                    })
                );
                log.max_lines = MAX_CONTEXT_LOG_LINES;

                log.max_line_bytes = 8;
                let too_large = matches!(
                    log.persist_watermark(next_id),
                    Err(StoreError::RecordTooLarge { limit: 8, .. })
                );
                prop_assert!(too_large);
                log.max_line_bytes = MAX_CONTEXT_LOG_LINE_BYTES;

                let log_path = log.path().to_path_buf();
                let Ok(ro_file) = fs::File::open(&log_path) else {
                    return Err(TestCaseError::fail("ro file"));
                };
                log.log.replace_file(LockedFile::unchecked(ro_file));
                prop_assert_eq!(
                    log.persist_watermark(None),
                    Err(StoreError::Poisoned(StoreKind::ContextLog))
                );
                prop_assert_eq!(
                    log.persist_watermark(None),
                    Err(StoreError::Poisoned(StoreKind::ContextLog))
                );
            }
        }
    }

    mod digest_status {
        use super::*;
        use crate::LogDigestStatus;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn matches_v3_or_legacy_input(is_legacy in any::<bool>(), item in "[a-z]{1,12}") {
                let Ok(dir) = PropTempDir::new() else {
                    return Err(TestCaseError::fail("temp dir"));
                };
                if is_legacy {
                    prop_assert!(fs::create_dir_all(dir.path()).is_ok());
                    let line = format!(
                        "{{\"kind\":\"entry\",\"format_version\":2,\"id\":1,\"context\":[\"{item}\"]}}\n"
                    );
                    prop_assert!(fs::write(dir.path().join(CONTEXT_LOG_FILE_NAME), line).is_ok());
                    let Ok((log, _)) = FileContextLog::<String>::open(dir.path()) else {
                        return Err(TestCaseError::fail("open legacy"));
                    };
                    prop_assert_eq!(log.digest_status(), LogDigestStatus::LegacyUnchecked);
                } else {
                    let Ok((mut log, mut store)) = FileContextLog::<String>::open(dir.path()) else {
                        return Err(TestCaseError::fail("open v3"));
                    };
                    let Ok(ctx) = Context::try_new(vec![item]) else {
                        return Err(TestCaseError::fail("ctx"));
                    };
                    let Ok(id) = store.intern(ctx.clone()) else {
                        return Err(TestCaseError::fail("intern"));
                    };
                    prop_assert_eq!(log.persist_context(id, &ctx), Ok(()));
                    drop(log);
                    let Ok((reopened, _)) = FileContextLog::<String>::open(dir.path()) else {
                        return Err(TestCaseError::fail("reopen v3"));
                    };
                    prop_assert_eq!(reopened.digest_status(), LogDigestStatus::Verified);
                }
            }
        }
    }

    mod load_readonly_with_health {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn rejects_oversized_raw_entry_before_trailing_corrupt_lines(
                extra_bytes in 1usize..=64,
            ) {
                let Ok(dir) = PropTempDir::new() else {
                    return Err(TestCaseError::fail("failed to create temp dir"));
                };
                if fs::create_dir_all(dir.path()).is_err() {
                    return Err(TestCaseError::fail("failed to create session dir"));
                }
                let path = dir.path().join(CONTEXT_LOG_FILE_NAME);
                let over = "a".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES + extra_bytes);
                let payload = format!(
                    r#"{{"kind":"entry","id":1,"context":["{over}"]}}"#
                ) + "\n{malformed-line-2\n";
                if fs::write(&path, payload).is_err() {
                    return Err(TestCaseError::fail("failed to write context log"));
                }
                let res = FileContextLog::<String>::load_readonly_with_health(dir.path());
                prop_assert_eq!(
                    res,
                    Err(StoreError::CorruptLog {
                        artifact: crate::PersistedArtifactKind::ContextLog,
                        reason: crate::CorruptLogReason::MalformedJson,
                        line: Some(1),
                    })
                );
            }
        }
    }
}

mod save_context_store {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn rejects_oversized_snapshot_without_creating_parent_dir_and_saves_valid(
            items in prop::collection::vec("[a-z]{4,12}", 1..=4),
        ) {
            let dir = PropTempDir::new();
            prop_assert!(dir.is_ok());
            if let Ok(dir) = dir {
                let ctx = Context::try_new(items);
                prop_assert!(ctx.is_ok());
                if let Ok(ctx) = ctx {
                    let mut store = ContextStore::<String>::new();
                    prop_assert!(store.intern(ctx).is_ok());

                    let missing_parent = dir.path().join("oversized-parent");
                    let oversized_path = missing_parent.join(CONTEXTS_FILE_NAME);
                    let is_too_large = matches!(
                        super::super::save_context_store_with_limit(
                            &oversized_path,
                            &store,
                            8,
                        ),
                        Err(StoreError::RecordTooLarge { limit: 8, .. })
                    );
                    prop_assert!(is_too_large);
                    prop_assert!(!missing_parent.exists());

                    let valid_path = dir.path().join("valid-parent").join(CONTEXTS_FILE_NAME);
                    prop_assert_eq!(save_context_store(&valid_path, &store), Ok(()));
                    prop_assert_eq!(load_context_store::<String>(&valid_path), Ok(store));
                }
            }
        }
    }
}

mod context_store_persistence {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn save_then_load_round_trips_exact_entries_and_next_id(
            pairs in prop::collection::btree_map(
                1_u64..=128,
                prop::collection::vec("[a-z]{1,6}", 0..=4),
                0..=8,
            ),
        ) {
            let dir = PropTempDir::new();
            prop_assert!(dir.is_ok());
            if let Ok(dir) = dir {
                let path = dir.path().join(CONTEXTS_FILE_NAME);
                let mut entries: Vec<(ContextId, Context<String>)> = Vec::new();
                for (raw_id, items) in pairs {
                    if let (Some(id), Ok(ctx)) =
                        (ContextId::try_from_u64(raw_id), Context::try_new(items))
                        && !entries.iter().any(|(_, existing)| existing == &ctx)
                    {
                        entries.push((id, ctx));
                    }
                }
                let original = ContextStore::from_entries(entries.clone());
                prop_assert!(original.is_ok());
                if let Ok(store) = original {
                    prop_assert_eq!(save_context_store(&path, &store), Ok(()));
                    let loaded = load_context_store::<String>(&path);
                    prop_assert!(loaded.is_ok());
                    if let Ok(mut restored) = loaded {
                        prop_assert_eq!(restored.entries(), entries.clone());
                        let max_id = entries.iter().map(|(id, _)| id.as_u64()).max().unwrap_or(0);
                        if let Ok(fresh) = Context::try_new(vec!["fresh-item".to_owned()]) {
                            prop_assert_eq!(
                                restored.intern(fresh).map(ContextId::as_u64),
                                Ok(max_id + 1)
                            );
                        }
                    }
                }
            }
        }
    }
}

mod session_persistence {
    use super::*;

    mod open_session_logs {
        use std::io::Write as _;

        use crate::LogTailHealth;

        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(12))]

            #[test]
            fn round_trips_paired_logs_truncates_torn_tails_and_respects_locks(
                seqs in prop::collection::vec(1u64..=32, 0..=6),
                ctx_items in prop::collection::vec("[a-z]{1,6}", 1..=4),
                torn_event in any::<bool>(),
                torn_context in any::<bool>(),
                lock_context in any::<bool>(),
            ) {
                let Ok(dir) = PropTempDir::new() else {
                    return Err(TestCaseError::fail("failed to create temp dir"));
                };
                let Ok(bundle) = SessionPersistence::open(dir.path()) else {
                    return Err(TestCaseError::fail("failed to open SessionPersistence"));
                };
                let Ok((mut ev_store, mut ctx_log, mut ctxs)) =
                    bundle.open_session_logs::<String>()
                else {
                    return Err(TestCaseError::fail("initial open_session_logs failed"));
                };

                let mut expected_rejected = Vec::new();
                for seq in seqs {
                    let Ok(id) = EventId::try_new(2, seq) else {
                        return Err(TestCaseError::fail("invalid EventId"));
                    };
                    prop_assert_eq!(ev_store.persist_rejected(id, "refused"), Ok(()));
                    if !expected_rejected.contains(&id) {
                        expected_rejected.push(id);
                    }
                }
                let Ok(ctx) = Context::try_new(ctx_items) else {
                    return Err(TestCaseError::fail("invalid Context"));
                };
                let interned = ctxs
                    .intern_with_persist(ctx.clone(), |id, c| ctx_log.persist_context(id, c));
                let Ok(Ok(ctx_id)) = interned else {
                    return Err(TestCaseError::fail(format!(
                        "intern_with_persist failed: {interned:?}"
                    )));
                };
                prop_assert_eq!(ctxs.get(ctx_id), Some(&ctx));
                prop_assert_eq!(ctxs.len(), 1);
                drop((ev_store, ctx_log));

                let Ok(ev_clean_bytes) = fs::read(bundle.event_log_path()) else {
                    return Err(TestCaseError::fail("failed to read clean event log"));
                };
                let Ok(ctx_clean_bytes) = fs::read(bundle.context_log_path()) else {
                    return Err(TestCaseError::fail("failed to read clean context log"));
                };

                if torn_event {
                    let Ok(mut f) =
                        fs::OpenOptions::new().append(true).open(bundle.event_log_path())
                    else {
                        return Err(TestCaseError::fail("failed to append torn event tail"));
                    };
                    let wrote = f.write_all(b"{\"kind\":\"rejected\",\"torn").is_ok();
                    prop_assert!(wrote);
                }
                if torn_context {
                    let Ok(mut f) =
                        fs::OpenOptions::new().append(true).open(bundle.context_log_path())
                    else {
                        return Err(TestCaseError::fail("failed to append torn context tail"));
                    };
                    let wrote = f.write_all(b"{\"kind\":\"entry\",\"torn").is_ok();
                    prop_assert!(wrote);
                }
                let expected_health = if torn_context {
                    LogTailHealth::TornTrailingLine
                } else {
                    LogTailHealth::Clean
                };
                prop_assert_eq!(
                    bundle.load_readonly_contexts_with_health::<String>(),
                    Ok((ctxs, expected_health))
                );
                let Ok(ev_before) = fs::read(bundle.event_log_path()) else {
                    return Err(TestCaseError::fail("failed to read pre-lock event log"));
                };
                let Ok(ctx_before) = fs::read(bundle.context_log_path()) else {
                    return Err(TestCaseError::fail("failed to read pre-lock context log"));
                };

                let lock_path = if lock_context {
                    bundle.context_log_path()
                } else {
                    bundle.event_log_path()
                };
                let Ok(holder) =
                    fs::OpenOptions::new().read(true).append(true).open(&lock_path)
                else {
                    return Err(TestCaseError::fail("failed to open lock holder"));
                };
                prop_assert!(holder.try_lock().is_ok());
                prop_assert_eq!(
                    bundle.open_session_logs::<String>().err(),
                    Some(StoreError::LockHeld)
                );
                drop(holder.unlock());
                drop(holder);
                prop_assert_eq!(fs::read(bundle.event_log_path()).ok(), Some(ev_before));
                prop_assert_eq!(fs::read(bundle.context_log_path()).ok(), Some(ctx_before));

                let Ok((ev_after, ctx_log_after, ctx_after)) =
                    bundle.open_session_logs::<String>()
                else {
                    return Err(TestCaseError::fail("reopen open_session_logs failed"));
                };
                prop_assert_eq!(
                    ev_after.load_snapshot().map(|s| s.rejected),
                    Ok(expected_rejected)
                );
                prop_assert_eq!(ctx_after.len(), 1);
                prop_assert_eq!(ctx_after.get(ctx_id), Some(&ctx));
                drop((ev_after, ctx_log_after));

                let Ok(ev_after_bytes) = fs::read(bundle.event_log_path()) else {
                    return Err(TestCaseError::fail("failed to read truncated event log"));
                };
                let Ok(ctx_after_bytes) = fs::read(bundle.context_log_path()) else {
                    return Err(TestCaseError::fail("failed to read truncated context log"));
                };
                prop_assert_eq!(ev_after_bytes, ev_clean_bytes);
                prop_assert_eq!(ctx_after_bytes, ctx_clean_bytes);
            }
        }
    }

    mod load_readonly_event_log_snapshot_with_integrity {
        use super::*;
        use crate::{LogDigestStatus, LogTailHealth};

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn mirrors_event_log_integrity(seq in 1u64..=100) {
                let Ok(dir) = PropTempDir::new() else {
                    return Err(TestCaseError::fail("temp dir"));
                };
                let Ok(bundle) = SessionPersistence::open(dir.path()) else {
                    return Err(TestCaseError::fail("open"));
                };
                let Ok(mut log) = bundle.open_event_log() else {
                    return Err(TestCaseError::fail("open log"));
                };
                let Ok(id) = EventId::try_new(2, seq) else {
                    return Err(TestCaseError::fail("id"));
                };
                prop_assert_eq!(log.persist_rejected(id, "p"), Ok(()));
                drop(log);
                let Ok((snap, int)) = bundle.load_readonly_event_log_snapshot_with_integrity() else {
                    return Err(TestCaseError::fail("ro"));
                };
                prop_assert_eq!(snap.rejected, vec![id]);
                prop_assert_eq!(int.tail_health, LogTailHealth::Clean);
                prop_assert_eq!(int.digest_status, LogDigestStatus::Verified);
            }
        }
    }

    mod load_readonly_contexts_with_integrity {
        use super::*;
        use crate::LogDigestStatus;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn reports_verified_for_v3_log_and_legacy_unchecked_for_snapshot(
                use_log in any::<bool>(),
                item in "[a-z]{1,12}",
            ) {
                let Ok(dir) = PropTempDir::new() else {
                    return Err(TestCaseError::fail("temp dir"));
                };
                let Ok(bundle) = SessionPersistence::open(dir.path()) else {
                    return Err(TestCaseError::fail("open"));
                };
                let Ok((empty, empty_int)) =
                    bundle.load_readonly_contexts_with_integrity::<String>()
                else {
                    return Err(TestCaseError::fail("ro empty"));
                };
                prop_assert!(empty.is_empty());
                prop_assert_eq!(empty_int.digest_status, LogDigestStatus::Verified);

                let Ok(ctx) = Context::try_new(vec![item]) else {
                    return Err(TestCaseError::fail("ctx"));
                };
                if use_log {
                    let Ok((mut log, mut store)) = bundle.open_context_log::<String>() else {
                        return Err(TestCaseError::fail("open log"));
                    };
                    let Ok(id) = store.intern(ctx.clone()) else {
                        return Err(TestCaseError::fail("intern"));
                    };
                    prop_assert_eq!(log.persist_context(id, &ctx), Ok(()));
                    drop(log);
                    let Ok((loaded, int)) = bundle.load_readonly_contexts_with_integrity::<String>()
                    else {
                        return Err(TestCaseError::fail("ro log"));
                    };
                    prop_assert_eq!(loaded.get(id), Some(&ctx));
                    prop_assert_eq!(int.digest_status, LogDigestStatus::Verified);
                } else {
                    let mut store = ContextStore::<String>::new();
                    let Ok(id) = store.intern(ctx.clone()) else {
                        return Err(TestCaseError::fail("intern"));
                    };
                    prop_assert_eq!(bundle.save_contexts(&store), Ok(()));
                    let Ok((loaded, int)) = bundle.load_readonly_contexts_with_integrity::<String>()
                    else {
                        return Err(TestCaseError::fail("ro snap"));
                    };
                    prop_assert_eq!(loaded.get(id), Some(&ctx));
                    prop_assert_eq!(int.digest_status, LogDigestStatus::LegacyUnchecked);
                }
            }
        }
    }

    mod open_session_logs_with_guard {
        use std::io::Write as _;

        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(12))]

            #[test]
            fn refused_guard_preserves_files_and_accepted_guard_sees_exact_snapshot(
                seqs in prop::collection::vec(1u64..=32, 0..=6),
                ctx_items in prop::collection::vec("[a-z]{1,6}", 1..=4),
                accept_guard in any::<bool>(),
                torn_tail in any::<bool>(),
            ) {
                let Ok(dir) = PropTempDir::new() else {
                    return Err(TestCaseError::fail("failed to create temp dir"));
                };
                let Ok(bundle) = SessionPersistence::open(dir.path()) else {
                    return Err(TestCaseError::fail("failed to open SessionPersistence"));
                };

                // Refusing guard on fresh dir creates zero log files.
                let fresh_refused = bundle
                    .open_session_logs_with_guard::<String, StoreError, _>(|snap, ctx| {
                        if snap.is_empty() && ctx.is_empty() {
                            Err(StoreError::Io {
                                op: crate::StoreIoOp::OpenFile,
                                kind: crate::StoreIoErrorKind::PermissionDenied,
                            })
                        } else {
                            Ok(())
                        }
                    });
                prop_assert!(fresh_refused.is_err());
                prop_assert!(!bundle.event_log_path().exists());
                prop_assert!(!bundle.context_log_path().exists());

                let mut expected_rejected = Vec::new();
                let Ok((mut ev_store, mut ctx_log, mut ctxs)) = bundle
                    .open_session_logs_with_guard::<String, StoreError, _>(|_, _| Ok(()))
                else {
                    return Err(TestCaseError::fail("initial guarded open failed"));
                };
                for seq in seqs {
                    let Ok(id) = EventId::try_new(2, seq) else {
                        return Err(TestCaseError::fail("invalid EventId"));
                    };
                    prop_assert_eq!(ev_store.persist_rejected(id, "refused"), Ok(()));
                    if !expected_rejected.contains(&id) {
                        expected_rejected.push(id);
                    }
                }
                let Ok(ctx) = Context::try_new(ctx_items) else {
                    return Err(TestCaseError::fail("invalid Context"));
                };
                let interned = ctxs
                    .intern_with_persist(ctx.clone(), |id, c| ctx_log.persist_context(id, c));
                let Ok(Ok(ctx_id)) = interned else {
                    return Err(TestCaseError::fail(format!(
                        "intern_with_persist failed: {interned:?}"
                    )));
                };
                prop_assert_eq!(ctxs.get(ctx_id), Some(&ctx));
                prop_assert_eq!(ctxs.len(), 1);
                drop((ev_store, ctx_log));

                let Ok(ev_clean_bytes) = fs::read(bundle.event_log_path()) else {
                    return Err(TestCaseError::fail("failed to read clean event log"));
                };

                if torn_tail {
                    let Ok(mut f) =
                        fs::OpenOptions::new().append(true).open(bundle.event_log_path())
                    else {
                        return Err(TestCaseError::fail("failed to append torn tail"));
                    };
                    let wrote = f.write_all(b"{\"kind\":\"rejected\",\"torn").is_ok();
                    prop_assert!(wrote);
                }
                let Ok(ev_before) = fs::read(bundle.event_log_path()) else {
                    return Err(TestCaseError::fail("failed to read pre-guard event log"));
                };

                let mut observed_rejected = None;
                let mut observed_ctx_len = None;
                let mut observed_ctx = None;
                let res = bundle.open_session_logs_with_guard::<String, StoreError, _>(
                    |snap, stored_ctx| {
                        observed_rejected = Some(snap.rejected.clone());
                        observed_ctx_len = Some(stored_ctx.len());
                        observed_ctx = stored_ctx.get(ctx_id).cloned();
                        if accept_guard {
                            Ok(())
                        } else {
                            Err(StoreError::Io {
                                op: crate::StoreIoOp::OpenFile,
                                kind: crate::StoreIoErrorKind::PermissionDenied,
                            })
                        }
                    },
                );
                prop_assert_eq!(observed_rejected, Some(expected_rejected));
                prop_assert_eq!(observed_ctx_len, Some(1));
                prop_assert_eq!(observed_ctx, Some(ctx));
                if accept_guard {
                    prop_assert!(res.is_ok());
                    drop(res);
                    let Ok(ev_after) = fs::read(bundle.event_log_path()) else {
                        return Err(TestCaseError::fail("failed to read post-guard event log"));
                    };
                    prop_assert_eq!(ev_after.as_slice(), ev_clean_bytes.as_slice());
                    if torn_tail {
                        prop_assert!(ev_after.len() < ev_before.len());
                    }
                } else {
                    prop_assert!(res.is_err());
                    let Ok(ev_after) = fs::read(bundle.event_log_path()) else {
                        return Err(TestCaseError::fail("failed to read refused event log"));
                    };
                    prop_assert_eq!(ev_after, ev_before);
                }
            }
        }
    }

    mod open_session_logs_with_commit {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(12))]

            #[test]
            fn rolls_back_only_newly_created_logs_when_commit_fails_and_shares_canonical_dir(
                seqs in prop::collection::vec(1u64..=32, 0..=4),
                preseed in any::<bool>(),
                commit_ok in any::<bool>(),
            ) {
                let Ok(dir) = PropTempDir::new() else {
                    return Err(TestCaseError::fail("failed to create temp dir"));
                };
                let Ok(bundle) = SessionPersistence::open(dir.path()) else {
                    return Err(TestCaseError::fail("failed to open SessionPersistence"));
                };

                let mut expected_rejected = Vec::new();
                let mut preseeded_ev_bytes = None;
                if preseed {
                    let Ok((mut ev_store, ctx_log, _)) = bundle.open_session_logs::<String>()
                    else {
                        return Err(TestCaseError::fail("preseed open_session_logs failed"));
                    };
                    for seq in seqs {
                        let Ok(id) = EventId::try_new(2, seq) else {
                            return Err(TestCaseError::fail("invalid EventId"));
                        };
                        prop_assert_eq!(ev_store.persist_rejected(id, "refused"), Ok(()));
                        if !expected_rejected.contains(&id) {
                            expected_rejected.push(id);
                        }
                    }
                    drop((ev_store, ctx_log));
                    let Ok(bytes) = fs::read(bundle.event_log_path()) else {
                        return Err(TestCaseError::fail("failed to read preseeded event log"));
                    };
                    preseeded_ev_bytes = Some(bytes);
                }

                let mut guard_dir = None;
                let mut commit_dir = None;
                let mut observed_rejected = None;
                let res = bundle.open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                    |canonical_dir, snap, _| {
                        guard_dir = Some(canonical_dir.to_path_buf());
                        observed_rejected = Some(snap.rejected.clone());
                        Ok(())
                    },
                    |canonical_dir, verify_logs| {
                        commit_dir = Some(canonical_dir.to_path_buf());
                        verify_logs()?;
                        if commit_ok {
                            fs::write(canonical_dir.join("commit.marker"), b"ok").map_err(|err| {
                                StoreError::Io {
                                    op: crate::StoreIoOp::WriteFile,
                                    kind: crate::StoreIoErrorKind::from_io_error_kind(err.kind()),
                                }
                            })
                        } else {
                            Err(StoreError::Io {
                                op: crate::StoreIoOp::WriteFile,
                                kind: crate::StoreIoErrorKind::Interrupted,
                            })
                        }
                    },
                    |()| Ok(()),
                );
                prop_assert_eq!(observed_rejected, Some(expected_rejected));
                prop_assert_eq!(guard_dir.as_ref(), commit_dir.as_ref());
                prop_assert!(guard_dir.is_some());

                if commit_ok {
                    let Ok((ev_store, ctx_log, _)) = res else {
                        return Err(TestCaseError::fail("expected commit Ok"));
                    };
                    prop_assert_eq!(Some(ev_store.dir().to_path_buf()), commit_dir.clone());
                    prop_assert_eq!(Some(ctx_log.dir().to_path_buf()), commit_dir);
                    prop_assert!(bundle.dir().join("commit.marker").is_file());
                    drop((ev_store, ctx_log));
                } else {
                    prop_assert!(res.is_err());
                    if let Some(expected_bytes) = preseeded_ev_bytes {
                        let Ok(actual_bytes) = fs::read(bundle.event_log_path()) else {
                            return Err(TestCaseError::fail(
                                "preseeded event log disappeared on commit failure",
                            ));
                        };
                        prop_assert_eq!(actual_bytes, expected_bytes);
                    } else {
                        prop_assert!(!bundle.event_log_path().exists());
                        prop_assert!(!bundle.context_log_path().exists());
                    }
                }
            }

            #[test]
            fn syncs_directory_after_rollback_iff_newly_created_logs_were_unlinked(
                preseed in any::<bool>(),
                fail_rollback_sync in any::<bool>(),
            ) {
                let Ok(dir) = PropTempDir::new() else {
                    return Err(TestCaseError::fail("failed to create temp dir"));
                };
                let Ok(bundle) = SessionPersistence::open(dir.path()) else {
                    return Err(TestCaseError::fail("failed to open SessionPersistence"));
                };
                if preseed {
                    let Ok(opened) = bundle.open_session_logs::<String>() else {
                        return Err(TestCaseError::fail("preseed open failed"));
                    };
                    drop(opened);
                }
                let mut sync_calls = 0usize;
                let res = bundle
                    .open_session_logs_with_commit_ops::<String, StoreError, _, _, _, (), _, _, _, _>(
                        |_, _, _| Ok(()),
                        |_, _| {
                            Err(StoreError::Io {
                                op: crate::StoreIoOp::WriteFile,
                                kind: crate::StoreIoErrorKind::Interrupted,
                            })
                        },
                        |()| Ok(()),
                        super::super::super::PairMaterializeOps {
                            sync_dir: |anchor: &super::super::super::DirAnchor, d: &Path| {
                                sync_calls += 1;
                                if sync_calls == 2 && fail_rollback_sync {
                                    Err(StoreError::Io {
                                        op: crate::StoreIoOp::SyncDirectory,
                                        kind: crate::StoreIoErrorKind::TimedOut,
                                    })
                                } else {
                                    anchor.sync_all(d)
                                }
                            },
                            truncate: super::super::super::truncate_and_sync_file,
                            remove: super::super::super::remove_path,
                        },
                        super::super::super::remove_path,
                    );
                let expected_syncs = if preseed { 1 } else { 2 };
                prop_assert_eq!(sync_calls, expected_syncs);
                if !preseed && fail_rollback_sync {
                    let surfaced = matches!(
                        res,
                        Err(StoreError::RollbackFailed {
                            primary: None,
                            phase: crate::StoreRollbackPhase::DirectorySync,
                        })
                    );
                    prop_assert!(surfaced);
                } else {
                    let primary_only = matches!(
                        res,
                        Err(StoreError::Io {
                            op: crate::StoreIoOp::WriteFile,
                            kind: crate::StoreIoErrorKind::Interrupted,
                        })
                    );
                    prop_assert!(primary_only);
                }
            }

            #[cfg(unix)]
            #[test]
            fn preserves_replacement_session_logs_across_directory_replacement(
                ev_payload in prop::collection::vec(any::<u8>(), 0..=48),
                ctx_payload in prop::collection::vec(any::<u8>(), 0..=48),
                commit_ok in any::<bool>(),
            ) {
                let Ok(root) = PropTempDir::new() else {
                    return Err(TestCaseError::fail("failed to create temp dir"));
                };
                let state = root.parent_path().join("state");
                let old = root.parent_path().join("old");
                let other = root.parent_path().join("other");
                prop_assert!(fs::create_dir_all(&state).is_ok());
                prop_assert!(fs::create_dir_all(&other).is_ok());
                prop_assert!(fs::write(other.join(EVENT_LOG_FILE_NAME), &ev_payload).is_ok());
                prop_assert!(fs::write(other.join(CONTEXT_LOG_FILE_NAME), &ctx_payload).is_ok());

                let Ok(bundle) = SessionPersistence::open(&state) else {
                    return Err(TestCaseError::fail("failed to open SessionPersistence"));
                };
                let mut rollback_commit_calls = 0usize;
                let res = bundle.open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                    |_, _, _| Ok(()),
                    |canonical_dir, _| {
                        fs::rename(canonical_dir, &old)
                            .and_then(|()| fs::rename(&other, canonical_dir))
                            .map_err(|err| StoreError::Io {
                                op: crate::StoreIoOp::RenameFile,
                                kind: crate::StoreIoErrorKind::from_io_error_kind(err.kind()),
                            })?;
                        if commit_ok {
                            Ok(())
                        } else {
                            Err(StoreError::Io {
                                op: crate::StoreIoOp::WriteFile,
                                kind: crate::StoreIoErrorKind::Interrupted,
                            })
                        }
                    },
                    |()| {
                        rollback_commit_calls += 1;
                        Ok(())
                    },
                );
                prop_assert_eq!(rollback_commit_calls, usize::from(commit_ok));
                let failed_closed = matches!(
                    res,
                    Err(StoreError::RollbackFailed {
                        phase: crate::StoreRollbackPhase::DirectoryIdentityCheck,
                        ..
                    })
                );
                prop_assert!(failed_closed);
                prop_assert_eq!(fs::read(state.join(EVENT_LOG_FILE_NAME)).ok(), Some(ev_payload));
                prop_assert_eq!(
                    fs::read(state.join(CONTEXT_LOG_FILE_NAME)).ok(),
                    Some(ctx_payload)
                );
            }
        }
    }
}

mod internal_log_snapshot_and_wire_contracts {
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, BufRead, Read, Write};
    use std::path::Path;

    use proptest::prelude::*;
    use symbiote_context::{Context, ContextId, ContextStore};
    use symbiote_event_log::{Accepted, EventCapacity, EventId, EventLog, Proposal};
    use symbiote_kernel::{Fact, JobId};
    use symbiote_petri::GuardTag;

    use super::super::append_log::AppendLog;
    use super::super::locked::LockedFile;
    use super::super::platform::{
        DirAnchor, OpenReadOnlyRegularError, PathIdentityCheck, classify_dir_and_file_identity,
        dir_identity_check, ensure_dir_identity_matches,
        ensure_locked_file_still_at_path_for_check, finalize_published_locked_file_with,
        locked_file_identity_check, locked_file_matches_path, open_readonly_nonblocking_verified,
        open_readonly_regular_file, sync_dir,
    };
    use super::super::snapshot::{
        encode_context_snapshot, load_context_store_with_limit, read_bounded_reader,
        resolve_context_target, save_context_store_with_limit, save_context_store_with_temp_id,
        write_sync_and_rename_with_remove, write_temp_and_rename,
    };
    use super::super::wire::{
        BoundedLine, ContextLogLine, EventLogLineRef, EventLogReplayLimits, LineChainTip,
        ReplayedContextLog, ReplayedLog, SealedJsonlLine, TrailingLinePolicy,
        check_json_nesting_depth, encode_jsonl_line, encode_jsonl_line_chained,
        encode_rejected_line_bounded, encode_rejected_line_bounded_with, json_nesting_depth,
        parse_context_log_reader, parse_context_log_reader_with_policy, parse_event_log_reader,
        parse_event_log_reader_with_policy, probe_store_format_version, read_bounded_line,
    };
    use super::{PropTempDir, StoreError};
    use crate::domain::{
        CorruptLogReason, FormatVersion, InvalidRecordReason, JobReportCursor, JobReportSeq,
        LogTailHealth, PersistedArtifactKind, StoreCapacityResource, StoreIdentityTarget,
        StoreIoOp, StoreKind, StorePathError, StoreRollbackPhase,
    };
    use crate::temp_id::ManualTempIdPort;

    struct FailingSerialize;

    impl serde::Serialize for FailingSerialize {
        fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("injected serialize failure"))
        }
    }

    struct FailingReader;

    impl Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "injected read failure"))
        }
    }

    impl BufRead for FailingReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "injected fill_buf failure"))
        }

        fn consume(&mut self, _amt: usize) {}
    }

    fn make_accepted_fact(producer: u16, seq: u64, fact: Fact) -> Option<Accepted<Fact>> {
        let id = EventId::try_new(producer, seq).ok()?;
        let mut log = EventLog::<Fact>::new();
        log.admit(Proposal::<Fact, ()>::new(id, fact), |_, _| Ok::<(), ()>(())).ok()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn append_log_cut_guard_rollback_and_poison_invariants(
            payload_a in "[a-z0-9]{1,24}",
            payload_b in "[a-z0-9]{1,24}",
        ) {
            let Ok(dir) = PropTempDir::new() else {
                return Err(TestCaseError::fail("failed to create temp dir"));
            };
            prop_assert!(fs::create_dir_all(dir.path()).is_ok());
            let log_path = dir.path().join("events.jsonl");
            let Ok(rw_file) =
                OpenOptions::new().create(true).truncate(true).read(true).write(true).open(&log_path)
            else {
                return Err(TestCaseError::fail("failed to open rw file"));
            };
            let mut log = AppendLog::new(
                StoreKind::EventLog,
                log_path.clone(),
                LockedFile::unchecked(rw_file),
                0,
                LineChainTip::GENESIS,
            );
            prop_assert_eq!(log.path(), log_path.as_path());
            prop_assert!(!log.is_poisoned());
            prop_assert_eq!(log.ensure_writable(), Ok(()));
            prop_assert_eq!(log.chain_tip(), Ok(LineChainTip::GENESIS));
            prop_assert_eq!(log.as_file().metadata().ok().map(|m| m.len()), Some(0));

            let Ok(line_a) = encode_jsonl_line_chained(&payload_a, LineChainTip::GENESIS, 4096)
            else {
                return Err(TestCaseError::fail("encode line_a"));
            };
            prop_assert_eq!(log.append_sealed(&line_a), Ok(()));
            prop_assert_eq!(log.chain_tip(), Ok(line_a.next_tip()));
            prop_assert_eq!(
                log.as_file().metadata().ok().map(|m| m.len()),
                Some(line_a.bytes().len() as u64)
            );

            // Inject a partial write followed by error: AppendLog must truncate back to durable len without poisoning or advancing chain_tip.
            let Ok(line_b) = encode_jsonl_line_chained(&payload_b, line_a.next_tip(), 4096) else {
                return Err(TestCaseError::fail("encode line_b"));
            };
            let rollback_res = log.append_by(line_b.bytes().len(), |f| {
                f.write_all(line_b.bytes())?;
                Err(io::Error::new(io::ErrorKind::Interrupted, "injected write fail"))
            });
            let is_write_io = matches!(
                rollback_res,
                Err(StoreError::Io { op: StoreIoOp::WriteFile, .. })
            );
            prop_assert!(is_write_io, "expected WriteFile Io error after clean rollback");
            prop_assert!(!log.is_poisoned());
            prop_assert_eq!(log.chain_tip(), Ok(line_a.next_tip()));
            prop_assert_eq!(
                log.as_file().metadata().ok().map(|m| m.len()),
                Some(line_a.bytes().len() as u64)
            );

            // Replace underlying handle with read-only file so both write AND rollback truncate fail -> Poisoned.
            let Ok(ro_file) = File::open(&log_path) else {
                return Err(TestCaseError::fail("failed to open ro file"));
            };
            log.replace_file(LockedFile::unchecked(ro_file));
            prop_assert_eq!(log.append_sealed(&line_b), Err(StoreError::Poisoned(StoreKind::EventLog)));
            prop_assert!(log.is_poisoned());
            prop_assert_eq!(log.ensure_writable(), Err(StoreError::Poisoned(StoreKind::EventLog)));
            prop_assert_eq!(log.chain_tip(), Err(StoreError::Poisoned(StoreKind::EventLog)));
            prop_assert_eq!(log.append_sealed(&line_b), Err(StoreError::Poisoned(StoreKind::EventLog)));
        }

        #[test]
        fn context_snapshot_save_load_atomic_cleanup_and_bounds_invariants(
            item in "[a-z0-9]{1,16}",
            owner_raw in 1u32..=1000,
        ) {
            let Ok(dir) = PropTempDir::new() else {
                return Err(TestCaseError::fail("failed to create temp dir"));
            };
            prop_assert!(fs::create_dir_all(dir.path()).is_ok());

            let mut store = ContextStore::<String>::new();
            let Ok(ctx) = Context::try_new(vec![item]) else {
                return Err(TestCaseError::fail("valid context"));
            };
            prop_assert!(store.intern(ctx).is_ok());

            // resolve_context_target rejects paths without a normal file name.
            prop_assert_eq!(
                resolve_context_target(Path::new("/")),
                Err(StoreError::InvalidPath(StorePathError::InvalidFileName))
            );
            prop_assert_eq!(
                resolve_context_target(Path::new("..")),
                Err(StoreError::InvalidPath(StorePathError::InvalidFileName))
            );

            // save_context_store_with_temp_id & save_context_store_with_limit round-trip and enforce limits.
            let snap_path = dir.path().join("contexts.json");
            let Some(owner_nz) = core::num::NonZeroU32::new(owner_raw) else {
                return Err(TestCaseError::fail("non-zero owner"));
            };
            let temp_port = ManualTempIdPort::new(dir.path(), owner_nz);
            prop_assert_eq!(save_context_store_with_temp_id(&snap_path, &store, &temp_port), Ok(()));
            prop_assert_eq!(load_context_store_with_limit::<String>(&snap_path, 64 * 1024), Ok(store.clone()));
            let too_small_save = save_context_store_with_limit(&snap_path, &store, 4);
            prop_assert!(matches!(too_small_save, Err(StoreError::RecordTooLarge { .. })), "expected RecordTooLarge");
            prop_assert_eq!(
                save_context_store_with_limit(Path::new("/"), &store, 4096),
                Err(StoreError::InvalidPath(StorePathError::InvalidFileName))
            );
            // Parent path that is an existing regular file fails ensure_dir_durable_with (snapshot.rs:116).
            let file_parent = dir.path().join("not_a_dir");
            prop_assert!(fs::write(&file_parent, b"file").is_ok());
            prop_assert!(save_context_store_with_limit(&file_parent.join("contexts.json"), &store, 4096).is_err());

            // encode_context_snapshot error arms: SerializationFailed, RecordTooLarge, JsonNestingDepthExceeded.
            prop_assert_eq!(
                encode_context_snapshot(&FailingSerialize, 4096),
                Err(StoreError::InvalidRecord(InvalidRecordReason::SerializationFailed))
            );
            let deep_val: serde_json::Value = (0..=super::super::MAX_JSON_NESTING_DEPTH).fold(
                serde_json::Value::Null,
                |acc, _| serde_json::Value::Array(vec![acc]),
            );
            prop_assert_eq!(
                encode_context_snapshot(&deep_val, 1024 * 1024),
                Err(StoreError::InvalidRecord(InvalidRecordReason::JsonNestingDepthExceeded))
            );

            // write_temp_and_rename fails with OpenFile when tmp_path already exists.
            let existing_tmp = dir.path().join("existing.tmp");
            prop_assert!(fs::write(&existing_tmp, b"x").is_ok());
            let open_err = write_temp_and_rename(&existing_tmp, &snap_path, b"{}");
            prop_assert!(matches!(open_err, Err(StoreError::Io { op: StoreIoOp::OpenFile, .. })), "expected OpenFile");

            // write_sync_and_rename_with_remove: write failure with Ok cleanup vs failed cleanup.
            let ro_path = dir.path().join("ro.tmp");
            prop_assert!(fs::write(&ro_path, b"r").is_ok());
            if let Ok(ro_f1) = File::open(&ro_path) {
                let w_clean = write_sync_and_rename_with_remove(ro_f1, &ro_path, &snap_path, b"abc", |_| Ok(()));
                prop_assert!(matches!(w_clean, Err(StoreError::Io { op: StoreIoOp::WriteFile, .. })), "expected WriteFile");
            }
            if let Ok(ro_f2) = File::open(&ro_path) {
                let w_dirty = write_sync_and_rename_with_remove(
                    ro_f2,
                    &ro_path,
                    &snap_path,
                    b"abc",
                    |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "rm fail")),
                );
                prop_assert!(
                    matches!(w_dirty, Err(StoreError::RollbackFailed { phase: StoreRollbackPhase::TempFileCleanup, .. })),
                    "expected TempFileCleanup RollbackFailed"
                );
            }

            // write_sync_and_rename_with_remove: rename failure (target is non-empty dir) with Ok cleanup vs failed cleanup.
            let blocking_dir = dir.path().join("target_is_dir");
            prop_assert!(fs::create_dir_all(&blocking_dir).is_ok());
            prop_assert!(fs::write(blocking_dir.join("child"), b"1").is_ok());
            let rw_tmp1 = dir.path().join("ren1.tmp");
            if let Ok(f1) = OpenOptions::new().create_new(true).write(true).open(&rw_tmp1) {
                let r_clean = write_sync_and_rename_with_remove(f1, &rw_tmp1, &blocking_dir, b"{}", |p| fs::remove_file(p));
                prop_assert!(matches!(r_clean, Err(StoreError::Io { op: StoreIoOp::RenameFile, .. })), "expected RenameFile");
            }
            let rw_tmp2 = dir.path().join("ren2.tmp");
            if let Ok(f2) = OpenOptions::new().create_new(true).write(true).open(&rw_tmp2) {
                let r_dirty = write_sync_and_rename_with_remove(
                    f2,
                    &rw_tmp2,
                    &blocking_dir,
                    b"{}",
                    |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "rm fail")),
                );
                prop_assert!(
                    matches!(r_dirty, Err(StoreError::RollbackFailed { phase: StoreRollbackPhase::TempFileCleanup, .. })),
                    "expected TempFileCleanup RollbackFailed on rename"
                );
            }

            // read_bounded_reader: IO error & SnapshotTooLarge.
            let mut fail_rdr = FailingReader;
            let read_io_err = read_bounded_reader(&mut fail_rdr, 64, &snap_path);
            prop_assert!(matches!(read_io_err, Err(StoreError::Io { op: StoreIoOp::ReadFile, .. })), "expected ReadFile");
            let mut big_slice: &[u8] = b"0123456789";
            prop_assert_eq!(
                read_bounded_reader(&mut big_slice, 4, &snap_path),
                Err(StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::ContextSnapshot,
                    reason: CorruptLogReason::SnapshotTooLarge,
                    line: None,
                })
            );

            // load_context_store_with_limit error arms: NotFound, NonRegular (dir), DanglingSymlink,
            // SnapshotTooLarge, UnsupportedFormatVersion, MalformedJson, InvalidContextStore.
            prop_assert_eq!(
                load_context_store_with_limit::<String>(&dir.path().join("absent.json"), 1024),
                Ok(ContextStore::new())
            );
            prop_assert_eq!(
                load_context_store_with_limit::<String>(&blocking_dir, 1024),
                Err(StoreError::InvalidPath(StorePathError::NotARegularFile))
            );
            #[cfg(unix)]
            {
                let dangling = dir.path().join("dangling.json");
                prop_assert!(std::os::unix::fs::symlink(dir.path().join("nowhere"), &dangling).is_ok());
                let dang_err = load_context_store_with_limit::<String>(&dangling, 1024);
                prop_assert!(matches!(dang_err, Err(StoreError::Io { op: StoreIoOp::OpenFile, .. })), "expected OpenFile on dangling symlink");
            }
            let too_big_load = load_context_store_with_limit::<String>(&snap_path, 4);
            prop_assert_eq!(
                too_big_load,
                Err(StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::ContextSnapshot,
                    reason: CorruptLogReason::SnapshotTooLarge,
                    line: None,
                })
            );
            let bad_ver = dir.path().join("bad_ver.json");
            let w_bv = fs::write(&bad_ver, br#"{"format_version":99}"#);
            prop_assert!(w_bv.is_ok(), "write bad_ver");
            let ver_err = load_context_store_with_limit::<String>(&bad_ver, 1024);
            prop_assert!(matches!(ver_err, Err(StoreError::UnsupportedFormatVersion(_))), "expected UnsupportedFormatVersion");

            let bad_json = dir.path().join("bad_json.json");
            let w_bj = fs::write(&bad_json, br#"{"format_version":2,"entries":"bad"}"#);
            prop_assert!(w_bj.is_ok(), "write bad_json");
            prop_assert_eq!(
                load_context_store_with_limit::<String>(&bad_json, 1024),
                Err(StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::ContextSnapshot,
                    reason: CorruptLogReason::MalformedJson,
                    line: None,
                })
            );

            let dup_ids = dir.path().join("dup_ids.json");
            let w_dup = fs::write(
                &dup_ids,
                br#"{"format_version":2,"next_id":2,"entries":[{"id":1,"context":[]},{"id":1,"context":[]}]}"#,
            );
            prop_assert!(w_dup.is_ok(), "write dup_ids");
            prop_assert_eq!(
                load_context_store_with_limit::<String>(&dup_ids, 1024),
                Err(StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::ContextSnapshot,
                    reason: CorruptLogReason::InvalidContextStore,
                    line: None,
                })
            );
        }

        #[test]
        fn wire_codecs_readers_nesting_and_replay_invariants(
            seq_raw in 1u64..=32,
            item in "[a-z0-9]{1,12}",
        ) {
            let dummy_path = Path::new("mem.jsonl");
            let limits = EventLogReplayLimits {
                line_bytes: 64 * 1024,
                rejected_events: EventCapacity::const_new::<8>(),
                rejected_reason_bytes: 1024,
                report_cursor_records: 1,
            };

            // probe_store_format_version covers Ok, Unsupported, InvalidField, and MalformedJson.
            prop_assert_eq!(
                probe_store_format_version(br#"{"format_version":3}"#, PersistedArtifactKind::EventLog, Some(1)),
                Ok(FormatVersion::CURRENT)
            );
            let unsup = probe_store_format_version(br#"{"format_version":99}"#, PersistedArtifactKind::EventLog, Some(1));
            prop_assert!(matches!(unsup, Err(StoreError::UnsupportedFormatVersion(_))), "expected Unsupported");
            prop_assert_eq!(
                probe_store_format_version(br#"{"format_version":"bad"}"#, PersistedArtifactKind::EventLog, Some(2)),
                Err(StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::EventLog,
                    reason: CorruptLogReason::InvalidFormatVersionField,
                    line: Some(2),
                })
            );
            prop_assert_eq!(
                probe_store_format_version(b"{bad", PersistedArtifactKind::EventLog, Some(3)),
                Err(StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::EventLog,
                    reason: CorruptLogReason::MalformedJson,
                    line: Some(3),
                })
            );

            // read_bounded_line: IO error, LineTooLarge, FailClosed TruncatedLine, IgnoreIncomplete.
            let mut fail_br = FailingReader;
            let br_io = read_bounded_line(&mut fail_br, PersistedArtifactKind::EventLog, 64, 1, TrailingLinePolicy::FailClosed);
            prop_assert!(matches!(br_io, Err(StoreError::Io { op: StoreIoOp::ReadFile, .. })), "expected ReadFile");
            let mut too_long: &[u8] = b"0123456789\n";
            prop_assert_eq!(
                read_bounded_line(&mut too_long, PersistedArtifactKind::EventLog, 4, 1, TrailingLinePolicy::FailClosed).err(),
                Some(StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::EventLog,
                    reason: CorruptLogReason::LineTooLarge,
                    line: Some(1),
                })
            );
            let mut no_nl1: &[u8] = b"{\"partial\":1";
            prop_assert_eq!(
                read_bounded_line(&mut no_nl1, PersistedArtifactKind::EventLog, 64, 7, TrailingLinePolicy::FailClosed).err(),
                Some(StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::EventLog,
                    reason: CorruptLogReason::TruncatedLine,
                    line: Some(7),
                })
            );
            let mut no_nl2: &[u8] = b"{\"partial\":1";
            let inc_res = read_bounded_line(&mut no_nl2, PersistedArtifactKind::EventLog, 64, 7, TrailingLinePolicy::IgnoreIncomplete);
            prop_assert!(matches!(inc_res, Ok(BoundedLine::IncompleteTrailing)), "expected IncompleteTrailing");

            // json_nesting_depth ignores braces inside strings including escaped quotes and backslashes.
            let tricky = br#"{"s":"a\"b\\c[{]}","arr":[1,[2,{"k":"\"[[\""}]]}"#;
            prop_assert_eq!(json_nesting_depth(tricky), 4);
            prop_assert_eq!(check_json_nesting_depth(tricky, 4), Ok(()));
            prop_assert_eq!(
                check_json_nesting_depth(tricky, 3),
                Err(StoreError::InvalidRecord(InvalidRecordReason::JsonNestingDepthExceeded))
            );

            // encode_jsonl_line error arms: SerializationFailed, RecordTooLarge, JsonNestingDepthExceeded.
            prop_assert_eq!(
                encode_jsonl_line(&FailingSerialize, 4096),
                Err(StoreError::InvalidRecord(InvalidRecordReason::SerializationFailed))
            );
            let big_line = encode_jsonl_line(&"abcdefghij", 4);
            prop_assert!(matches!(big_line, Err(StoreError::RecordTooLarge { .. })), "expected RecordTooLarge");
            let deep_val: serde_json::Value = (0..=super::super::MAX_JSON_NESTING_DEPTH).fold(
                serde_json::Value::Null,
                |acc, _| serde_json::Value::Array(vec![acc]),
            );
            prop_assert_eq!(
                encode_jsonl_line(&deep_val, 1024 * 1024),
                Err(StoreError::InvalidRecord(InvalidRecordReason::JsonNestingDepthExceeded))
            );

            // encode_rejected_line_bounded & encode_rejected_line_bounded_with:
            // fits, binary search on multi-byte UTF-8, empty-reason too large, and non-RecordTooLarge error propagation.
            let Ok(ev_worker) = EventId::try_new(2, seq_raw) else {
                return Err(TestCaseError::fail("valid worker event id"));
            };
            let Ok(ev_coord) = EventId::try_new(1, seq_raw) else {
                return Err(TestCaseError::fail("valid coord event id"));
            };
            let utf8_reason = "é".repeat(40);
            let empty_len = encode_jsonl_line(
                &EventLogLineRef::Rejected {
                    format_version: FormatVersion::CURRENT,
                    id: ev_worker,
                    reason: "",
                    job_report_cursor: None,
                },
                4096,
            )
            .map_or(0, |b| b.len());
            // ReplayedLog::empty() initializes clean zero-length state (wire.rs:192).
            let empty_ev = ReplayedLog::empty();
            prop_assert_eq!(empty_ev.committed_len, 0);
            prop_assert_eq!(empty_ev.tail_health, LogTailHealth::Clean);

            // Limit allows empty + ~7 multi-byte chars (odd byte budget exercises floor_char_boundary).
            let bounded = encode_rejected_line_bounded(
                ev_worker,
                &utf8_reason,
                None,
                LineChainTip::GENESIS,
                empty_len + 15,
            );
            prop_assert!(bounded.is_ok(), "expected bounded UTF-8 truncation to succeed");
            if let Ok((kept, line)) = bounded {
                prop_assert!(kept.len() <= 15);
                prop_assert!(line.bytes().len() <= empty_len + 15);
            }
            // Single 2-byte UTF-8 char with 1-byte spare budget hits cut == low break,
            // while pure ASCII truncation converges with low == high (wire.rs:510)!
            let bounded_1b = encode_rejected_line_bounded(
                ev_worker,
                "é",
                None,
                LineChainTip::GENESIS,
                empty_len + 1,
            );
            prop_assert!(bounded_1b.is_ok(), "single multi-byte char truncates to empty");
            if let Ok((kept, _)) = bounded_1b {
                prop_assert!(kept.is_empty());
            }
            let bounded_ascii = encode_rejected_line_bounded(
                ev_worker,
                "abcdefgh",
                None,
                LineChainTip::GENESIS,
                empty_len + 4,
            );
            prop_assert!(bounded_ascii.is_ok(), "ASCII truncation converges cleanly");
            if let Ok((kept, _)) = bounded_ascii {
                prop_assert_eq!(kept, "abcd");
            }
            // Limit smaller than empty line fails with RecordTooLarge even on empty or non-empty reason.
            let tiny_nonempty =
                encode_rejected_line_bounded(ev_worker, "abc", None, LineChainTip::GENESIS, 4);
            prop_assert!(matches!(tiny_nonempty, Err(StoreError::RecordTooLarge { .. })), "expected RecordTooLarge");
            let tiny_empty =
                encode_rejected_line_bounded(ev_worker, "", None, LineChainTip::GENESIS, 4);
            prop_assert!(matches!(tiny_empty, Err(StoreError::RecordTooLarge { .. })), "expected RecordTooLarge on empty");
            // Non-RecordTooLarge error mid-search propagates immediately.
            let mut calls = 0usize;
            let mid_err = encode_rejected_line_bounded_with("abcdef", &mut |s| {
                calls += 1;
                match calls {
                    1 => Err(StoreError::RecordTooLarge { actual: 100, limit: 10 }),
                    2 => Ok(SealedJsonlLine::from_raw_for_test(
                        s.as_bytes().to_vec(),
                        LineChainTip::GENESIS,
                    )),
                    _ => Err(StoreError::LockHeld),
                }
            });
            prop_assert!(matches!(mid_err, Err(StoreError::LockHeld)));
            let direct_err = encode_rejected_line_bounded_with("abc", &mut |_| {
                Err(StoreError::LockHeld)
            });
            prop_assert!(matches!(direct_err, Err(StoreError::LockHeld)));

            // parse_event_log_reader & parse_event_log_reader_with_policy:
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let cur1 = JobReportCursor::Next(JobReportSeq::const_new::<2>());
            if let Some(acc_running) = make_accepted_fact(2, seq_raw, Fact::JobRunning { job: j1, causes: Vec::new() })
                && let Ok(line_acc) = encode_jsonl_line_chained(
                    &EventLogLineRef::Accepted {
                        format_version: FormatVersion::CURRENT,
                        event: &acc_running,
                        report_digest: None,
                        expansion_identity: None,
                        resolved_pattern: None,
                        succeeded_outcome: None,
                        job_report_cursor: Some((j1, cur1)),
                    },
                    LineChainTip::GENESIS,
                    64 * 1024,
                )
            {
                // Valid accepted with cursor + torn trailing line -> IgnoreIncomplete sets TornTrailingLine.
                let mut torn_buf = line_acc.bytes().to_vec();
                torn_buf.extend_from_slice(b"{\"kind\":\"truncated");
                if let Ok(replayed) = parse_event_log_reader_with_policy(
                    torn_buf.as_slice(),
                    dummy_path,
                    limits,
                    TrailingLinePolicy::IgnoreIncomplete,
                ) {
                    prop_assert_eq!(replayed.tail_health, LogTailHealth::TornTrailingLine);
                    prop_assert_eq!(replayed.report_cursors.get(j1), Some(cur1));
                }
                // FailClosed rejects torn trailing line.
                let torn_fail = parse_event_log_reader(torn_buf.as_slice(), dummy_path, limits);
                prop_assert!(
                    matches!(torn_fail, Err(StoreError::CorruptLog { reason: CorruptLogReason::TruncatedLine, .. })),
                    "expected TruncatedLine"
                );
                // Duplicate accepted event id (properly chained) -> DuplicateEventId.
                if let Ok(line_acc_dup) = encode_jsonl_line_chained(
                    &EventLogLineRef::Accepted {
                        format_version: FormatVersion::CURRENT,
                        event: &acc_running,
                        report_digest: None,
                        expansion_identity: None,
                        resolved_pattern: None,
                        succeeded_outcome: None,
                        job_report_cursor: Some((j1, cur1)),
                    },
                    line_acc.next_tip(),
                    64 * 1024,
                ) {
                    let mut dup_acc = line_acc.bytes().to_vec();
                    dup_acc.extend_from_slice(line_acc_dup.bytes());
                    let dup_res = parse_event_log_reader(dup_acc.as_slice(), dummy_path, limits);
                    prop_assert_eq!(
                        dup_res.err(),
                        Some(StoreError::CorruptLog {
                            artifact: PersistedArtifactKind::EventLog,
                            reason: CorruptLogReason::DuplicateEventId,
                            line: Some(2),
                        })
                    );
                }
                // Invalid accepted metadata (succeeded_outcome on JobRunning) -> InvalidMetadata.
                if let Ok(bad_meta_line) = encode_jsonl_line(
                    &EventLogLineRef::Accepted {
                        format_version: FormatVersion::CURRENT,
                        event: &acc_running,
                        report_digest: None,
                        expansion_identity: None,
                        resolved_pattern: None,
                        succeeded_outcome: Some(GuardTag::const_new::<1>()),
                        job_report_cursor: None,
                    },
                    64 * 1024,
                ) {
                    prop_assert_eq!(
                        parse_event_log_reader(bad_meta_line.as_slice(), dummy_path, limits).err(),
                        Some(StoreError::CorruptLog {
                            artifact: PersistedArtifactKind::EventLog,
                            reason: CorruptLogReason::InvalidMetadata,
                            line: Some(1),
                        })
                    );
                }
            }
            // Malformed EventLogLine JSON (valid format_version=2, invalid body) and unsupported version (wire.rs:310).
            let unsup_ev = b"{\"format_version\":99}\n";
            let unsup_ev_res = parse_event_log_reader(unsup_ev.as_slice(), dummy_path, limits);
            prop_assert!(matches!(unsup_ev_res, Err(StoreError::UnsupportedFormatVersion(_))), "expected UnsupportedFormatVersion");
            let mal_ev = b"{\"format_version\":2,\"kind\":\"bogus\"}\n";
            prop_assert_eq!(
                parse_event_log_reader(mal_ev.as_slice(), dummy_path, limits).err(),
                Some(StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::EventLog,
                    reason: CorruptLogReason::MalformedJson,
                    line: Some(1),
                })
            );
            // EventLedger replay admission error (wire.rs:342): accepted event with bogus causal dependency!
            let bad_cause_line = b"{\"format_version\":2,\"kind\":\"accepted\",\"event\":{\"id\":{\"producer\":2,\"seq\":1},\"payload\":{\"JobRunning\":{\"job\":1,\"causes\":[{\"producer\":1,\"seq\":99}]}},\"depth\":1}}\n";
            prop_assert!(parse_event_log_reader(bad_cause_line.as_slice(), dummy_path, limits).is_err());
            // Rejected event colliding with already-accepted EventId (wire.rs:394) & reason exceeding limit (wire.rs:401)!
            if let Some(acc_r) = make_accepted_fact(2, seq_raw, Fact::JobRunning { job: j1, causes: Vec::new() })
                && let Ok(la) = encode_jsonl_line_chained(
                    &EventLogLineRef::Accepted {
                        format_version: FormatVersion::CURRENT,
                        event: &acc_r,
                        report_digest: None,
                        expansion_identity: None,
                        resolved_pattern: None,
                        succeeded_outcome: None,
                        job_report_cursor: None,
                    },
                    LineChainTip::GENESIS,
                    64 * 1024,
                )
                && let Ok(lr_conflict) = encode_jsonl_line_chained(
                    &EventLogLineRef::Rejected {
                        format_version: FormatVersion::CURRENT,
                        id: acc_r.id(),
                        reason: "conflict",
                        job_report_cursor: None,
                    },
                    la.next_tip(),
                    64 * 1024,
                )
            {
                let mut conflict_buf = la.into_bytes();
                conflict_buf.extend_from_slice(lr_conflict.bytes());
                prop_assert!(parse_event_log_reader(conflict_buf.as_slice(), dummy_path, limits).is_err());
            }
            if let Ok(lr_oversized) = encode_jsonl_line(
                &EventLogLineRef::Rejected {
                    format_version: FormatVersion::CURRENT,
                    id: ev_worker,
                    reason: &"x".repeat(limits.rejected_reason_bytes + 16),
                    job_report_cursor: None,
                },
                64 * 1024,
            ) {
                prop_assert!(parse_event_log_reader(lr_oversized.as_slice(), dummy_path, limits).is_err());
            }
            // Exceeding limits.rejected_events hits replayed.events.rejected_entry(id)? Err (wire.rs:394)!
            if let Ok(ev_w2) = EventId::try_new(2, seq_raw + 100)
                && let Ok(lr1) = encode_jsonl_line_chained(
                    &EventLogLineRef::Rejected {
                        format_version: FormatVersion::CURRENT,
                        id: ev_worker,
                        reason: "r1",
                        job_report_cursor: None,
                    },
                    LineChainTip::GENESIS,
                    64 * 1024,
                )
                && let Ok(lr2) = encode_jsonl_line_chained(
                    &EventLogLineRef::Rejected {
                        format_version: FormatVersion::CURRENT,
                        id: ev_w2,
                        reason: "r2",
                        job_report_cursor: None,
                    },
                    lr1.next_tip(),
                    64 * 1024,
                )
            {
                let mut rej_cap_buf = lr1.into_bytes();
                rej_cap_buf.extend_from_slice(lr2.bytes());
                let lim_rej1 = EventLogReplayLimits {
                    rejected_events: EventCapacity::const_new::<1>(),
                    ..limits
                };
                prop_assert!(parse_event_log_reader(rej_cap_buf.as_slice(), dummy_path, lim_rej1).is_err());
            }
            // Rejected line with invalid cursor (coordinator producer + cursor) -> InvalidMetadata.
            if let Ok(bad_rej_cur) = encode_jsonl_line(
                &EventLogLineRef::Rejected {
                    format_version: FormatVersion::CURRENT,
                    id: ev_coord,
                    reason: "bad",
                    job_report_cursor: Some((j1, cur1)),
                },
                64 * 1024,
            ) {
                prop_assert_eq!(
                    parse_event_log_reader(bad_rej_cur.as_slice(), dummy_path, limits).err(),
                    Some(StoreError::CorruptLog {
                        artifact: PersistedArtifactKind::EventLog,
                        reason: CorruptLogReason::InvalidMetadata,
                        line: Some(1),
                    })
                );
            }
            // Valid Rejected with worker cursor + DuplicateRejectedEventId (chained).
            if let Ok(ok_rej) = encode_jsonl_line_chained(
                &EventLogLineRef::Rejected {
                    format_version: FormatVersion::CURRENT,
                    id: ev_worker,
                    reason: "refused",
                    job_report_cursor: Some((j1, cur1)),
                },
                LineChainTip::GENESIS,
                64 * 1024,
            ) {
                if let Ok(rep) = parse_event_log_reader(ok_rej.bytes(), dummy_path, limits) {
                    prop_assert_eq!(rep.report_cursors.get(j1), Some(cur1));
                }
                if let Ok(dup_rej_second) = encode_jsonl_line_chained(
                    &EventLogLineRef::Rejected {
                        format_version: FormatVersion::CURRENT,
                        id: ev_worker,
                        reason: "refused",
                        job_report_cursor: Some((j1, cur1)),
                    },
                    ok_rej.next_tip(),
                    64 * 1024,
                ) {
                    let mut dup_rej = ok_rej.bytes().to_vec();
                    dup_rej.extend_from_slice(dup_rej_second.bytes());
                    prop_assert_eq!(
                        parse_event_log_reader(dup_rej.as_slice(), dummy_path, limits).err(),
                        Some(StoreError::CorruptLog {
                            artifact: PersistedArtifactKind::EventLog,
                            reason: CorruptLogReason::DuplicateRejectedEventId,
                            line: Some(2),
                        })
                    );
                }
            }
            // ReportCursor exceeding limits.report_cursor_records (1) -> CapacityExceeded(ReportCursorRecords).
            if let Ok(rc1) = encode_jsonl_line_chained(
                &EventLogLineRef::ReportCursor {
                    format_version: FormatVersion::CURRENT,
                    job: j1,
                    next_expected: cur1,
                },
                LineChainTip::GENESIS,
                64 * 1024,
            ) && let Ok(rc2) = encode_jsonl_line_chained(
                &EventLogLineRef::ReportCursor {
                    format_version: FormatVersion::CURRENT,
                    job: j2,
                    next_expected: cur1,
                },
                rc1.next_tip(),
                64 * 1024,
            ) {
                let mut rc_both = rc1.into_bytes();
                rc_both.extend_from_slice(rc2.bytes());
                prop_assert_eq!(
                    parse_event_log_reader(rc_both.as_slice(), dummy_path, limits).err(),
                    Some(StoreError::CapacityExceeded {
                        resource: StoreCapacityResource::ReportCursorRecords,
                        limit: 1,
                    })
                );
            }

            // ContextLogLine<String> custom Deserialize validation via from_slice (same monomorphization as parse_context_log_reader!).
            let invalid_ctx_lines: &[&str] = &[
                r"[1,2,3]",
                r#"{"kind":123}"#,
                r#"{"kind":"unknown"}"#,
                r#"{"format_version":2,"#,
                r#"{"format_version":"bad","kind":"watermark","next_id":null}"#,
                r#"{"kind":"entry","id":"bad","context":[]}"#,
                r#"{"kind":"entry","id":1,"context":123}"#,
                r#"{"kind":"watermark","next_id":"bad"}"#,
                r#"{"format_version":2,"format_version":2,"kind":"watermark","next_id":null}"#,
                r#"{"kind":"entry","kind":"entry","id":1,"context":[]}"#,
                r#"{"kind":"entry","id":1,"id":2,"context":[]}"#,
                r#"{"kind":"entry","id":1,"context":[],"context":[]}"#,
                r#"{"kind":"watermark","next_id":1,"next_id":2}"#,
                r#"{"kind":"watermark","next_id":1,"extra":true}"#,
                r#"{"id":1,"context":[]}"#,
                r#"{"kind":"entry","id":1,"context":[],"next_id":2}"#,
                r#"{"kind":"entry","context":[]}"#,
                r#"{"kind":"entry","id":1}"#,
                r#"{"kind":"watermark","id":1,"next_id":2}"#,
                r#"{"kind":"watermark","context":[],"next_id":2}"#,
                r#"{"kind":"watermark"}"#,
            ];
            for bad in invalid_ctx_lines {
                prop_assert!(serde_json::from_slice::<ContextLogLine<String>>(bad.as_bytes()).is_err(), "must reject: {bad}");
            }
            let valid_wm_null = serde_json::from_slice::<ContextLogLine<String>>(br#"{"kind":"watermark","next_id":null}"#);
            prop_assert!(matches!(valid_wm_null, Ok(ContextLogLine::Watermark { next_id: None, .. })), "valid null watermark");

            // ReplayedContextLog::empty() & parse_context_log_reader[_with_policy] (all branches on <String>).
            let empty_cl = ReplayedContextLog::<String>::empty();
            prop_assert_eq!(empty_cl.line_count, 0);
            prop_assert_eq!(empty_cl.tail_health, LogTailHealth::Clean);

            let c_entry1 = format!(r#"{{"format_version":2,"kind":"entry","id":1,"context":["{item}"]}}"#);
            let c_entry2 = format!(r#"{{"format_version":2,"kind":"entry","id":2,"context":["{item}-b"]}}"#);
            let c_wm_low = r#"{"format_version":2,"kind":"watermark","next_id":1}"#;
            let c_wm_high = r#"{"format_version":2,"kind":"watermark","next_id":9}"#;

            // Watermark <= max_id clamps next_id to max_id + 1; watermark > max_id preserves watermark.
            let log_wm_low = format!("{c_entry1}\n{c_entry2}\n{c_wm_low}\n");
            if let Ok(rep_low) = parse_context_log_reader::<_, String>(log_wm_low.as_bytes(), dummy_path, 4096, 10, 10) {
                prop_assert_eq!(rep_low.store.next_id(), Some(ContextId::const_new::<3>()));
            }
            let log_wm_hi = format!("{c_entry1}\n{c_wm_high}\n");
            if let Ok(rep_hi) = parse_context_log_reader::<_, String>(log_wm_hi.as_bytes(), dummy_path, 4096, 10, 10) {
                prop_assert_eq!(rep_hi.store.next_id(), Some(ContextId::const_new::<9>()));
            }
            // Torn trailing line with IgnoreIncomplete vs FailClosed.
            let log_torn = format!("{c_entry1}\n{{\"kind\":\"trunc");
            if let Ok(rep_t) = parse_context_log_reader_with_policy::<_, String>(
                log_torn.as_bytes(),
                dummy_path,
                4096,
                10,
                10,
                TrailingLinePolicy::IgnoreIncomplete,
            ) {
                prop_assert_eq!(rep_t.tail_health, LogTailHealth::TornTrailingLine);
            }
            prop_assert!(
                matches!(
                    parse_context_log_reader::<_, String>(log_torn.as_bytes(), dummy_path, 4096, 10, 10),
                    Err(StoreError::CorruptLog { reason: CorruptLogReason::TruncatedLine, .. })
                ),
                "expected TruncatedLine on FailClosed context log"
            );
            // max_lines exceeded -> CapacityExceeded(ContextLogLines).
            let two_lines = format!("{c_entry1}\n{c_entry2}\n");
            prop_assert_eq!(
                parse_context_log_reader::<_, String>(two_lines.as_bytes(), dummy_path, 4096, 10, 1).err(),
                Some(StoreError::CapacityExceeded {
                    resource: StoreCapacityResource::ContextLogLines,
                    limit: 1,
                })
            );
            // max_entries exceeded -> CapacityExceeded(ContextLogEntries).
            prop_assert_eq!(
                parse_context_log_reader::<_, String>(two_lines.as_bytes(), dummy_path, 4096, 1, 10).err(),
                Some(StoreError::CapacityExceeded {
                    resource: StoreCapacityResource::ContextLogEntries,
                    limit: 1,
                })
            );
            // Unsupported format version in context log (wire.rs:790).
            let unsup_ctx = b"{\"format_version\":99}\n";
            let unsup_ctx_res = parse_context_log_reader::<_, String>(unsup_ctx.as_slice(), dummy_path, 4096, 10, 10);
            prop_assert!(matches!(unsup_ctx_res, Err(StoreError::UnsupportedFormatVersion(_))), "expected UnsupportedFormatVersion");
            // Malformed JSON in context log -> CorruptLog(MalformedJson).
            let mal_ctx = b"{\"format_version\":2,\"kind\":\"bad\"}\n";
            prop_assert_eq!(
                parse_context_log_reader::<_, String>(mal_ctx.as_slice(), dummy_path, 4096, 10, 10).err(),
                Some(StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::ContextLog,
                    reason: CorruptLogReason::MalformedJson,
                    line: Some(1),
                })
            );
            // Duplicate ContextId -> CorruptLog(InvalidContextStore).
            let dup_ctx = format!("{c_entry1}\n{c_entry1}\n");
            prop_assert_eq!(
                parse_context_log_reader::<_, String>(dup_ctx.as_bytes(), dummy_path, 4096, 10, 10).err(),
                Some(StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::ContextLog,
                    reason: CorruptLogReason::InvalidContextStore,
                    line: None,
                })
            );
        }

        #[cfg(unix)]
        #[test]
        fn platform_identity_anchor_and_readonly_open_invariants(
            payload in prop::collection::vec(any::<u8>(), 0..=32),
        ) {
            use std::os::unix::fs::PermissionsExt as _;

            let Ok(dir) = PropTempDir::new() else {
                return Err(TestCaseError::fail("failed to create temp dir"));
            };
            prop_assert!(fs::create_dir_all(dir.path()).is_ok());

            let f1_path = dir.path().join("f1.log");
            let f2_path = dir.path().join("f2.log");
            let missing_path = dir.path().join("missing.log");
            prop_assert!(fs::write(&f1_path, &payload).is_ok());
            prop_assert!(fs::write(&f2_path, &payload).is_ok());
            let Ok(f1) = File::open(&f1_path) else {
                return Err(TestCaseError::fail("open f1"));
            };
            let Ok(f2) = File::open(&f2_path) else {
                return Err(TestCaseError::fail("open f2"));
            };

            // locked_file_identity_check covers fd_meta Err, Matches, Mismatch, Missing, and non-NotFound path_meta Err.
            let fd_err = locked_file_identity_check(
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "fd")),
                fs::symlink_metadata(&f1_path),
                &f1_path,
            );
            prop_assert!(matches!(fd_err, Err(StoreError::Io { op: StoreIoOp::InspectFile, .. })), "fd_meta err");
            prop_assert_eq!(
                locked_file_identity_check(f1.metadata(), fs::symlink_metadata(&f1_path), &f1_path),
                Ok(PathIdentityCheck::Matches)
            );
            prop_assert_eq!(
                locked_file_identity_check(f1.metadata(), fs::symlink_metadata(&f2_path), &f2_path),
                Ok(PathIdentityCheck::Mismatch)
            );
            prop_assert_eq!(
                locked_file_identity_check(
                    f1.metadata(),
                    Err(io::Error::new(io::ErrorKind::NotFound, "gone")),
                    &missing_path,
                ),
                Ok(PathIdentityCheck::Missing)
            );
            let path_err = locked_file_identity_check(
                f1.metadata(),
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
                &f1_path,
            );
            prop_assert!(matches!(path_err, Err(StoreError::Io { op: StoreIoOp::InspectFile, .. })), "path_meta err");

            // locked_file_matches_path returns Ok(true) for same file, Ok(false) for different/missing file.
            prop_assert_eq!(locked_file_matches_path(&f1, &f1_path), Ok(true));
            prop_assert_eq!(locked_file_matches_path(&f1, &f2_path), Ok(false));
            prop_assert_eq!(locked_file_matches_path(&f1, &missing_path), Ok(false));

            // classify_dir_and_file_identity covers all combinations.
            let io_e = StoreError::LockHeld;
            prop_assert!(matches!(
                classify_dir_and_file_identity(Ok(PathIdentityCheck::Matches), Ok(PathIdentityCheck::Matches), StoreIdentityTarget::LogFile),
                super::super::platform::FileIdentityOutcome::Matches
            ));
            for bad_check in [PathIdentityCheck::Missing, PathIdentityCheck::Mismatch] {
                prop_assert!(matches!(
                    classify_dir_and_file_identity(Ok(bad_check), Ok(PathIdentityCheck::Matches), StoreIdentityTarget::LogFile),
                    super::super::platform::FileIdentityOutcome::Unowned(StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory))
                ));
                prop_assert!(matches!(
                    classify_dir_and_file_identity(Ok(PathIdentityCheck::Matches), Ok(bad_check), StoreIdentityTarget::LogFile),
                    super::super::platform::FileIdentityOutcome::Unowned(StoreError::IdentityLost(StoreIdentityTarget::LogFile))
                ));
            }
            prop_assert!(matches!(
                classify_dir_and_file_identity(Err(io_e), Ok(PathIdentityCheck::Matches), StoreIdentityTarget::LogFile),
                super::super::platform::FileIdentityOutcome::MetadataError(_)
            ));
            prop_assert!(matches!(
                classify_dir_and_file_identity(Ok(PathIdentityCheck::Matches), Err(io_e), StoreIdentityTarget::LogFile),
                super::super::platform::FileIdentityOutcome::MetadataError(_)
            ));

            // ensure_locked_file_still_at_path_for_check & ensure_dir_identity_matches.
            prop_assert_eq!(ensure_locked_file_still_at_path_for_check(Ok(PathIdentityCheck::Matches), &f1_path), Ok(()));
            prop_assert_eq!(
                ensure_locked_file_still_at_path_for_check(Ok(PathIdentityCheck::Missing), &f1_path),
                Err(StoreError::IdentityLost(StoreIdentityTarget::LogFile))
            );
            prop_assert_eq!(
                ensure_locked_file_still_at_path_for_check(Ok(PathIdentityCheck::Mismatch), &f1_path),
                Err(StoreError::IdentityLost(StoreIdentityTarget::LogFile))
            );
            prop_assert_eq!(ensure_locked_file_still_at_path_for_check(Err(io_e), &f1_path), Err(io_e));

            prop_assert_eq!(ensure_dir_identity_matches(Ok(PathIdentityCheck::Matches), dir.path()), Ok(()));
            prop_assert_eq!(
                ensure_dir_identity_matches(Ok(PathIdentityCheck::Missing), dir.path()),
                Err(StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory))
            );
            prop_assert_eq!(
                ensure_dir_identity_matches(Ok(PathIdentityCheck::Mismatch), dir.path()),
                Err(StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory))
            );
            prop_assert_eq!(ensure_dir_identity_matches(Err(io_e), dir.path()), Err(io_e));

            // dir_identity_check covers Matches, Mismatch, Missing, and Io error.
            let dir_meta = fs::symlink_metadata(dir.path());
            prop_assert_eq!(dir_identity_check((0, 0), dir_meta, dir.path()), Ok(PathIdentityCheck::Mismatch));
            prop_assert_eq!(
                dir_identity_check((0, 0), Err(io::Error::new(io::ErrorKind::NotFound, "nf")), dir.path()),
                Ok(PathIdentityCheck::Missing)
            );
            let dir_io = dir_identity_check((0, 0), Err(io::Error::new(io::ErrorKind::PermissionDenied, "pd")), dir.path());
            prop_assert!(matches!(dir_io, Err(StoreError::Io { op: StoreIoOp::InspectDirectory, .. })), "dir_identity_check io err");

            // DirAnchor: open_with errors, open, arm_lock_error, sync_all_with Ok/Err, and finalize_published_locked_file_with!
            let open_fail = DirAnchor::open_with(
                dir.path(),
                |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "open")),
                File::metadata,
            );
            prop_assert!(matches!(open_fail, Err(StoreError::Io { op: StoreIoOp::OpenDirectory, .. })), "DirAnchor open err");
            let meta_fail = DirAnchor::open_with(
                dir.path(),
                File::open,
                |_| Err(io::Error::new(io::ErrorKind::BrokenPipe, "meta")),
            );
            prop_assert!(matches!(meta_fail, Err(StoreError::Io { op: StoreIoOp::InspectDirectory, .. })), "DirAnchor meta err");

            if let Ok(anchor) = DirAnchor::open(dir.path()) {
                prop_assert_eq!(anchor.sync_all_with(dir.path(), |_| Ok(())), Ok(()));
                let sync_err = anchor.sync_all_with(dir.path(), |_| Err(io::Error::new(io::ErrorKind::BrokenPipe, "sync")));
                prop_assert!(matches!(sync_err, Err(StoreError::Io { op: StoreIoOp::SyncDirectory, .. })), "DirAnchor sync err");

                anchor.arm_lock_error();
                let lock_err = anchor.lock_exclusive(dir.path());
                prop_assert!(matches!(lock_err, Err(StoreError::Io { op: StoreIoOp::LockDirectory, .. })), "DirAnchor lock err");

                // finalize_published_locked_file_with: arm_lock_error, Matches, Unowned, MetadataError!
                anchor.arm_lock_error();
                if let Ok(fh) = File::open(&f1_path) {
                    let fl_lock_err = finalize_published_locked_file_with(
                        &anchor,
                        dir.path(),
                        LockedFile::unchecked(fh),
                        Ok(PathIdentityCheck::Matches),
                        Ok(PathIdentityCheck::Matches),
                        &f1_path,
                        &mut |_| Ok(()),
                        &mut |_, _| Ok(()),
                    );
                    prop_assert!(fl_lock_err.is_err());
                }
                if let Ok(fh) = File::open(&f1_path) {
                    let fl_ok = finalize_published_locked_file_with(
                        &anchor,
                        dir.path(),
                        LockedFile::unchecked(fh),
                        Ok(PathIdentityCheck::Matches),
                        Ok(PathIdentityCheck::Matches),
                        &f1_path,
                        &mut |_| Ok(()),
                        &mut |_, _| Ok(()),
                    );
                    prop_assert!(fl_ok.is_ok());
                }
                if let Ok(fh) = File::open(&f1_path) {
                    let fl_unown = finalize_published_locked_file_with(
                        &anchor,
                        dir.path(),
                        LockedFile::unchecked(fh),
                        Ok(PathIdentityCheck::Matches),
                        Ok(PathIdentityCheck::Mismatch),
                        &f1_path,
                        &mut |_| Ok(()),
                        &mut |_, _| Ok(()),
                    );
                    prop_assert!(matches!(fl_unown, Err(StoreError::IdentityLost(StoreIdentityTarget::LogFile))), "expected IdentityLost");
                }
                let f_rb_path = dir.path().join("rb.log");
                prop_assert!(fs::write(&f_rb_path, b"rb").is_ok());
                if let Ok(fh) = File::open(&f_rb_path) {
                    let fl_meta = finalize_published_locked_file_with(
                        &anchor,
                        dir.path(),
                        LockedFile::unchecked(fh),
                        Ok(PathIdentityCheck::Matches),
                        Err(StoreError::LockHeld),
                        &f_rb_path,
                        &mut |p| fs::remove_file(p),
                        &mut |_, _| Ok(()),
                    );
                    prop_assert_eq!(fl_meta.err(), Some(StoreError::LockHeld));
                }
            }

            // sync_dir on missing dir fails with SyncDirectory.
            let sd_err = sync_dir(&dir.path().join("no_such_dir"));
            prop_assert!(matches!(sd_err, Err(StoreError::Io { op: StoreIoOp::SyncDirectory, .. })), "sync_dir missing err");

            // open_readonly_regular_file & open_readonly_nonblocking_verified cover ALL arms:
            // NotFound, regular file, directory (NonRegular), symlink->file, symlink->dir, dangling symlink, ENOTDIR (Io), permission denied (Io).
            let sub_dir = dir.path().join("subdir");
            prop_assert!(fs::create_dir_all(&sub_dir).is_ok());
            let link_file = dir.path().join("link_f1");
            let link_dir = dir.path().join("link_dir");
            let link_dang = dir.path().join("link_dang");
            prop_assert!(std::os::unix::fs::symlink(&f1_path, &link_file).is_ok());
            prop_assert!(std::os::unix::fs::symlink(&sub_dir, &link_dir).is_ok());
            prop_assert!(std::os::unix::fs::symlink(dir.path().join("absent_target"), &link_dang).is_ok());

            prop_assert!(matches!(open_readonly_regular_file(&missing_path), Err(OpenReadOnlyRegularError::NotFound)));
            prop_assert!(open_readonly_regular_file(&f1_path).is_ok());
            prop_assert!(matches!(open_readonly_regular_file(&sub_dir), Err(OpenReadOnlyRegularError::NonRegular)));
            prop_assert!(open_readonly_regular_file(&link_file).is_ok());
            prop_assert!(matches!(open_readonly_regular_file(&link_dir), Err(OpenReadOnlyRegularError::NonRegular)));
            prop_assert!(matches!(open_readonly_regular_file(&link_dang), Err(OpenReadOnlyRegularError::DanglingSymlink(_))));
            // f1_path/child triggers ENOTDIR -> Io in BOTH open_readonly_regular_file and open_readonly_nonblocking_verified!
            let enotdir_path = f1_path.join("child");
            prop_assert!(matches!(open_readonly_regular_file(&enotdir_path), Err(OpenReadOnlyRegularError::Io(_))));
            prop_assert!(matches!(open_readonly_nonblocking_verified(&missing_path), Err(OpenReadOnlyRegularError::NotFound)));
            prop_assert!(matches!(open_readonly_nonblocking_verified(&sub_dir), Err(OpenReadOnlyRegularError::NonRegular)));
            prop_assert!(matches!(open_readonly_nonblocking_verified(&enotdir_path), Err(OpenReadOnlyRegularError::Io(_))));
            prop_assert!(open_readonly_nonblocking_verified(&f1_path).is_ok());

            // Unreadable file inside chmod 000 directory -> symlink_metadata/metadata/open Io error paths (restore perms immediately!).
            let locked_sub = dir.path().join("locked_sub");
            prop_assert!(fs::create_dir_all(&locked_sub).is_ok());
            let hidden_file = locked_sub.join("secret.log");
            prop_assert!(fs::write(&hidden_file, b"s").is_ok());
            let link_hidden = dir.path().join("link_hidden");
            prop_assert!(std::os::unix::fs::symlink(&hidden_file, &link_hidden).is_ok());
            if fs::set_permissions(&locked_sub, fs::Permissions::from_mode(0o000)).is_ok() {
                let res_link = open_readonly_regular_file(&link_hidden);
                let res_direct = open_readonly_regular_file(&hidden_file);
                drop(fs::set_permissions(&locked_sub, fs::Permissions::from_mode(0o700)));
                prop_assert!(matches!(res_link, Err(OpenReadOnlyRegularError::Io(_))));
                prop_assert!(matches!(res_direct, Err(OpenReadOnlyRegularError::Io(_))));
            }
            drop(f2);
        }
    }
}

#[cfg(unix)]
mod locking_and_file_store_full_contracts {
    use std::fs::{self, File, TryLockError};
    use std::io;
    use std::path::{Path, PathBuf};

    use proptest::prelude::*;
    use symbiote_context::{Context, ContextId, ContextStore};
    use symbiote_event_log::{Accepted, EventId, EventLog, Proposal};
    use symbiote_kernel::{Fact, JobId};

    use super::super::locking::{
        CreateLockedError, LockedFile, MaterializedLogPair, PairMaterializeOps,
        PairMaterializeSpec, canonicalize_and_anchor_dir_with, collect_missing_dir_chain,
        ensure_dir_durable_with, ensure_existing_session_dir, map_sync_file_error,
        map_try_lock_error, remove_owned_locked_file_for_check, remove_path,
        remove_temp_after_link_with_checks, rollback_published_log_error,
        rollback_single_event_error, verify_temp_locked_file_with_recovery,
    };
    use super::super::platform::{DirAnchor, PathIdentityCheck};
    use super::super::wire::ContextLogLine;
    use super::super::{
        CONTEXT_LOG_FILE_NAME, CONTEXTS_FILE_NAME, DurableContextStore, EVENT_LOG_FILE_NAME,
        FileContextLog, FileEventLogStore, SessionPersistence, ensure_round_trip_matches,
        truncate_torn_log_tail, verify_context_entry_round_trip,
    };
    use super::{PropTempDir, StoreError};
    use crate::domain::{
        FormatVersion, InvalidRecordReason, JobReportCursor, JobReportSeq, LogTailHealth,
        StoreCapacityResource, StoreIdentityTarget, StoreIoErrorKind, StoreIoOp, StoreKind,
        StorePathError, StoreRollbackPhase,
    };
    use crate::event_store::{
        AcceptedReportMetadata, ContextStoreSink as _, EventLogStore as _,
        StoreContextIntegrityError,
    };
    use crate::sync_probe::truncate_and_sync_file;
    use crate::temp_id::ManualTempIdPort;

    fn make_accepted(producer: u16, seq: u64, fact: Fact) -> Option<Accepted<Fact>> {
        let id = EventId::try_new(producer, seq).ok()?;
        let mut log = EventLog::<Fact>::new();
        log.admit(Proposal::<Fact, ()>::new(id, fact), |_, _| Ok::<(), ()>(())).ok()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn locking_pair_materialization_and_rollback_invariants(
            owner_raw in 1u32..=1000,
        ) {
            let Ok(root) = PropTempDir::new() else {
                return Err(TestCaseError::fail("temp dir"));
            };
            let Some(owner_nz) = core::num::NonZeroU32::new(owner_raw) else {
                return Err(TestCaseError::fail("non-zero owner"));
            };
            prop_assert!(fs::create_dir_all(root.path()).is_ok());

            // map_try_lock_error & map_sync_file_error.
            prop_assert_eq!(map_try_lock_error(TryLockError::WouldBlock), StoreError::LockHeld);
            let lock_io = map_try_lock_error(TryLockError::Error(io::Error::new(io::ErrorKind::BrokenPipe, "lk")));
            prop_assert!(matches!(lock_io, StoreError::Io { op: StoreIoOp::LockFile, .. }), "lock io");
            let sync_io = map_sync_file_error(io::Error::new(io::ErrorKind::BrokenPipe, "sy"));
            prop_assert!(matches!(sync_io, StoreError::Io { op: StoreIoOp::SyncFile, .. }), "sync io");

            // remove_owned_locked_file_for_check covers Matches(Ok, NotFound, Err), Missing, Mismatch, Err.
            let p_rm = root.path().join("rm.log");
            prop_assert_eq!(remove_owned_locked_file_for_check(Ok(PathIdentityCheck::Matches), &p_rm, &mut |_| Ok(())), Ok(true));
            prop_assert_eq!(
                remove_owned_locked_file_for_check(
                    Ok(PathIdentityCheck::Matches),
                    &p_rm,
                    &mut |_| Err(io::Error::new(io::ErrorKind::NotFound, "nf")),
                ),
                Ok(false)
            );
            let rm_err = remove_owned_locked_file_for_check(
                Ok(PathIdentityCheck::Matches),
                &p_rm,
                &mut |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "pd")),
            );
            prop_assert!(matches!(rm_err, Err(StoreError::Io { op: StoreIoOp::RemoveFile, .. })), "remove err");
            prop_assert_eq!(remove_owned_locked_file_for_check(Ok(PathIdentityCheck::Missing), &p_rm, &mut |_| Ok(())), Ok(false));
            prop_assert_eq!(
                remove_owned_locked_file_for_check(Ok(PathIdentityCheck::Mismatch), &p_rm, &mut |_| Ok(())),
                Err(StoreError::IdentityLost(StoreIdentityTarget::LogFile))
            );
            prop_assert_eq!(
                remove_owned_locked_file_for_check(Err(StoreError::LockHeld), &p_rm, &mut |_| Ok(())),
                Err(StoreError::LockHeld)
            );

            // canonicalize_and_anchor_dir_with: missing dir, anchor_fn err, Ok.
            prop_assert!(canonicalize_and_anchor_dir_with(&root.path().join("absent"), DirAnchor::open).is_err());
            prop_assert_eq!(
                canonicalize_and_anchor_dir_with(root.path(), |_| Err(StoreError::LockHeld)).err(),
                Some(StoreError::LockHeld)
            );
            let Ok((canon_dir, anchor)) = canonicalize_and_anchor_dir_with(root.path(), DirAnchor::open) else {
                return Err(TestCaseError::fail("canonicalize_and_anchor_dir_with"));
            };

            // verify_temp_locked_file_with_recovery & remove_temp_after_link_with_checks!
            let tmp_p = canon_dir.join("vtmp.log");
            prop_assert!(fs::write(&tmp_p, b"t").is_ok());
            if let Ok(tf) = File::open(&tmp_p) {
                anchor.arm_lock_error();
                prop_assert!(verify_temp_locked_file_with_recovery(
                    &anchor, &canon_dir, &tf, Ok(PathIdentityCheck::Matches), Ok(PathIdentityCheck::Matches), &tmp_p, &mut |_| Ok(())
                ).is_err());
                prop_assert_eq!(
                    verify_temp_locked_file_with_recovery(
                        &anchor, &canon_dir, &tf, Ok(PathIdentityCheck::Matches), Ok(PathIdentityCheck::Matches), &tmp_p, &mut |_| Ok(())
                    ),
                    Ok(())
                );
                prop_assert_eq!(
                    verify_temp_locked_file_with_recovery(
                        &anchor, &canon_dir, &tf, Ok(PathIdentityCheck::Matches), Ok(PathIdentityCheck::Missing), &tmp_p, &mut |_| Ok(())
                    ),
                    Err(StoreError::IdentityLost(StoreIdentityTarget::TempFile))
                );
                prop_assert_eq!(
                    verify_temp_locked_file_with_recovery(
                        &anchor, &canon_dir, &tf, Ok(PathIdentityCheck::Matches), Err(StoreError::LockHeld), &tmp_p, &mut |_| Ok(())
                    ),
                    Err(StoreError::LockHeld)
                );
                let vt_rb = verify_temp_locked_file_with_recovery(
                    &anchor, &canon_dir, &tf, Ok(PathIdentityCheck::Matches), Err(StoreError::LockHeld), &tmp_p,
                    &mut |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "rm")),
                );
                prop_assert!(matches!(vt_rb, Err(StoreError::RollbackFailed { phase: StoreRollbackPhase::TempFileCleanup, .. })), "vt rollback");

                // remove_temp_after_link_with_checks: lock err, dir Missing/Mismatch, dir Err (cleanup ok/err), file Ok, file Err (cleanup ok/err)!
                anchor.arm_lock_error();
                prop_assert!(remove_temp_after_link_with_checks(
                    &anchor, &canon_dir, &tf, Ok(PathIdentityCheck::Matches), Ok(PathIdentityCheck::Matches), &tmp_p, &mut |_| Ok(())
                ).is_err());
                prop_assert_eq!(
                    remove_temp_after_link_with_checks(
                        &anchor, &canon_dir, &tf, Ok(PathIdentityCheck::Mismatch), Ok(PathIdentityCheck::Matches), &tmp_p, &mut |_| Ok(())
                    ),
                    Err(StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory))
                );
                prop_assert_eq!(
                    remove_temp_after_link_with_checks(
                        &anchor, &canon_dir, &tf, Err(StoreError::LockHeld), Ok(PathIdentityCheck::Matches), &tmp_p, &mut |_| Ok(())
                    ),
                    Err(StoreError::LockHeld)
                );
                let rt_dir_rb = remove_temp_after_link_with_checks(
                    &anchor, &canon_dir, &tf, Err(StoreError::LockHeld), Ok(PathIdentityCheck::Matches), &tmp_p,
                    &mut |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "rm")),
                );
                prop_assert!(matches!(rt_dir_rb, Err(StoreError::RollbackFailed { phase: StoreRollbackPhase::TempFileCleanup, .. })), "rt dir rb");
                prop_assert_eq!(
                    remove_temp_after_link_with_checks(
                        &anchor, &canon_dir, &tf, Ok(PathIdentityCheck::Matches), Ok(PathIdentityCheck::Matches), &tmp_p, &mut |_| Ok(())
                    ),
                    Ok(true)
                );
                prop_assert_eq!(
                    remove_temp_after_link_with_checks(
                        &anchor, &canon_dir, &tf, Ok(PathIdentityCheck::Matches), Err(StoreError::LockHeld), &tmp_p, &mut |_| Ok(())
                    ),
                    Err(StoreError::LockHeld)
                );
                let rt_file_rb = remove_temp_after_link_with_checks(
                    &anchor, &canon_dir, &tf, Ok(PathIdentityCheck::Matches), Err(StoreError::LockHeld), &tmp_p,
                    &mut |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "rm")),
                );
                prop_assert!(matches!(rt_file_rb, Err(StoreError::RollbackFailed { phase: StoreRollbackPhase::TempFileCleanup, .. })), "rt file rb");
            }

            // rollback_single_event_error & rollback_published_log_error (all 5 branches each!).
            let rb_p = canon_dir.join("rb_single.log");
            prop_assert!(fs::write(&rb_p, b"s").is_ok());
            if let Ok(rbf) = File::open(&rb_p) {
                anchor.arm_lock_error();
                let r1 = rollback_single_event_error(&anchor, &canon_dir, &rbf, &rb_p, StoreError::LockHeld, &mut |_| Ok(()), &mut |_, _| Ok(()));
                prop_assert!(matches!(r1, StoreError::RollbackFailed { phase: StoreRollbackPhase::LockDirectory, .. }), "single lock");
                let r2 = rollback_single_event_error(&anchor, &canon_dir, &rbf, &rb_p, StoreError::LockHeld, &mut |_| Ok(()), &mut |_, _| Ok(()));
                prop_assert_eq!(r2, StoreError::LockHeld);
                let r3 = rollback_single_event_error(&anchor, &canon_dir, &rbf, &rb_p, StoreError::LockHeld, &mut |_| Ok(()), &mut |_, _| Err(StoreError::LockHeld));
                prop_assert!(matches!(r3, StoreError::RollbackFailed { phase: StoreRollbackPhase::DirectorySync, .. }), "single sync");
                let r4 = rollback_single_event_error(
                    &anchor, &canon_dir, &rbf, &rb_p, StoreError::LockHeld,
                    &mut |_| Err(io::Error::new(io::ErrorKind::NotFound, "gone")),
                    &mut |_, _| Ok(()),
                );
                prop_assert_eq!(r4, StoreError::LockHeld);
                let r5 = rollback_single_event_error(
                    &anchor, &canon_dir, &rbf, &rb_p, StoreError::LockHeld,
                    &mut |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "pd")),
                    &mut |_, _| Ok(()),
                );
                prop_assert!(matches!(r5, StoreError::RollbackFailed { phase: StoreRollbackPhase::LogRollback, .. }), "single rm");
                let r_dir = rollback_single_event_error(
                    &anchor, &canon_dir.join("wrong_dir"), &rbf, &rb_p, StoreError::LockHeld, &mut |_| Ok(()), &mut |_, _| Ok(()),
                );
                prop_assert!(matches!(r_dir, StoreError::RollbackFailed { phase: StoreRollbackPhase::DirectoryIdentityCheck, .. }), "single dir");

                // Same 5 branches for rollback_published_log_error!
                anchor.arm_lock_error();
                let p1 = rollback_published_log_error(&anchor, &canon_dir, &rbf, &rb_p, StoreError::LockHeld, &mut |_| Ok(()), &mut |_, _| Ok(()));
                prop_assert!(matches!(p1, StoreError::RollbackFailed { phase: StoreRollbackPhase::LockDirectory, .. }), "pub lock");
                let p2 = rollback_published_log_error(&anchor, &canon_dir, &rbf, &rb_p, StoreError::LockHeld, &mut |_| Ok(()), &mut |_, _| Ok(()));
                prop_assert_eq!(p2, StoreError::LockHeld);
                let p3 = rollback_published_log_error(&anchor, &canon_dir, &rbf, &rb_p, StoreError::LockHeld, &mut |_| Ok(()), &mut |_, _| Err(StoreError::LockHeld));
                prop_assert!(matches!(p3, StoreError::RollbackFailed { phase: StoreRollbackPhase::DirectorySync, .. }), "pub sync");
                let p4 = rollback_published_log_error(
                    &anchor, &canon_dir, &rbf, &rb_p, StoreError::LockHeld,
                    &mut |_| Err(io::Error::new(io::ErrorKind::NotFound, "gone")),
                    &mut |_, _| Ok(()),
                );
                prop_assert_eq!(p4, StoreError::LockHeld);
                let p5 = rollback_published_log_error(
                    &anchor, &canon_dir, &rbf, &rb_p, StoreError::LockHeld,
                    &mut |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "pd")),
                    &mut |_, _| Ok(()),
                );
                prop_assert!(matches!(p5, StoreError::RollbackFailed { phase: StoreRollbackPhase::LogRollback, .. }), "pub rm");
                let p_dir = rollback_published_log_error(
                    &anchor, &canon_dir.join("wrong_dir"), &rbf, &rb_p, StoreError::LockHeld, &mut |_| Ok(()), &mut |_, _| Ok(()),
                );
                prop_assert!(matches!(p_dir, StoreError::RollbackFailed { phase: StoreRollbackPhase::DirectoryIdentityCheck, .. }), "pub dir");
            }

            // MaterializedLogPair::verify_identities & rollback_created_with (all branches).
            let ev_p = canon_dir.join("pair_ev.log");
            let ctx_p = canon_dir.join("pair_ctx.log");
            prop_assert!(fs::write(&ev_p, b"e").is_ok());
            prop_assert!(fs::write(&ctx_p, b"c").is_ok());
            if let Ok(ef) = File::open(&ev_p) && let Ok(cf) = File::open(&ctx_p) {
                let mut pair = MaterializedLogPair {
                    event_file: LockedFile::unchecked(ef),
                    context_file: LockedFile::unchecked(cf),
                    created_event: false,
                    created_context: false,
                };
                prop_assert_eq!(pair.verify_identities(&anchor, &canon_dir, &ev_p, &ctx_p), Ok(()));
                prop_assert!(pair.verify_identities(&anchor, &canon_dir.join("wrong"), &ev_p, &ctx_p).is_err());
                prop_assert!(pair.verify_identities(&anchor, &canon_dir, &canon_dir.join("missing"), &ctx_p).is_err());
                prop_assert!(pair.verify_identities(&anchor, &canon_dir, &ev_p, &canon_dir.join("missing")).is_err());
                prop_assert_eq!(
                    pair.rollback_created_with(&anchor, &canon_dir, &ev_p, &ctx_p, &mut |_| Ok(()), &mut |_, _| Ok(())),
                    Ok(())
                );
                pair.created_event = true;
                pair.created_context = true;
                anchor.arm_lock_error();
                prop_assert_eq!(
                    pair.rollback_created_with(&anchor, &canon_dir, &ev_p, &ctx_p, &mut |_| Ok(()), &mut |_, _| Ok(())),
                    Err(StoreRollbackPhase::LockDirectory)
                );
                // Directory mismatch on both -> DirectoryIdentityCheck!
                prop_assert_eq!(
                    pair.rollback_created_with(&anchor, &canon_dir.join("wrong"), &ev_p, &ctx_p, &mut |_| Ok(()), &mut |_, _| Ok(())),
                    Err(StoreRollbackPhase::DirectoryIdentityCheck)
                );
                // Remove fails on both -> LogRollback!
                prop_assert_eq!(
                    pair.rollback_created_with(
                        &anchor, &canon_dir, &ev_p, &ctx_p,
                        &mut |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "rm")),
                        &mut |_, _| Ok(()),
                    ),
                    Err(StoreRollbackPhase::LogRollback)
                );
                // Remove succeeds, sync fails -> DirectorySync!
                prop_assert_eq!(
                    pair.rollback_created_with(&anchor, &canon_dir, &ev_p, &ctx_p, &mut |_| Ok(()), &mut |_, _| Err(StoreError::LockHeld)),
                    Err(StoreRollbackPhase::DirectorySync)
                );
                // Only created_context fails -> exercises context Err branch when first_failure is None!
                pair.created_event = false;
                prop_assert_eq!(
                    pair.rollback_created_with(
                        &anchor, &canon_dir, &ev_p, &ctx_p,
                        &mut |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "rm")),
                        &mut |_, _| Ok(()),
                    ),
                    Err(StoreRollbackPhase::LogRollback)
                );
            }

            // LockedFile: try_open_existing_locked_with_hook (non-NotFound OpenFile err, replace-loop -> IdentityLost, single-retry -> Ok).
            let dir_as_file = canon_dir.join("dir_as_file");
            prop_assert!(fs::create_dir_all(&dir_as_file).is_ok());
            let open_dir_err = LockedFile::try_open_existing_locked_with_hook(&dir_as_file, || {});
            prop_assert!(matches!(open_dir_err, Err(StoreError::Io { op: StoreIoOp::OpenFile, .. })), "open dir err");

            let race_p = canon_dir.join("race.log");
            prop_assert!(fs::write(&race_p, b"v0").is_ok());
            let lost_res = LockedFile::try_open_existing_locked_with_hook(&race_p, || {
                drop(fs::remove_file(&race_p));
                drop(fs::write(&race_p, b"v1"));
            });
            prop_assert_eq!(lost_res.err(), Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile)));

            let mut once = false;
            let retry_ok = LockedFile::try_open_existing_locked_with_hook(&race_p, || {
                if !once {
                    once = true;
                    drop(fs::remove_file(&race_p));
                    drop(fs::write(&race_p, b"v2"));
                }
            });
            prop_assert!(retry_ok.is_ok());

            // LockedFile::create_new_locked* & open_or_create_locked* error/rollback/race arms!
            let cr_p = canon_dir.join("created.log");
            prop_assert!(LockedFile::create_new_locked(&cr_p).is_ok());
            // AlreadyExists via create_new_locked_result_with_ops!
            let ae_res = LockedFile::create_new_locked_result_with_ops(
                &cr_p, |_| {}, LockedFile::lock_ref, super::super::locking::hard_link_path, remove_path,
            );
            prop_assert!(matches!(ae_res, Err(CreateLockedError::AlreadyExists(_))), "expected AlreadyExists");
            // lock_fn fails: (a) clean remove -> primary, (b) remove fails -> TempFileCleanup, (c) arm_lock_error -> LockDirectory, (d) dir mismatch -> DirectoryIdentityCheck!
            let lk_target = canon_dir.join("lk_target.log");
            prop_assert_eq!(
                LockedFile::create_new_locked_with_ops(&lk_target, |_| {}, |_, _| Err(StoreError::LockHeld), remove_path).err(),
                Some(StoreError::LockHeld)
            );
            let lk_rm_fail = LockedFile::create_new_locked_with_ops(
                &lk_target,
                |_| {},
                |_, _| Err(StoreError::LockHeld),
                |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "rm")),
            );
            prop_assert!(matches!(lk_rm_fail, Err(StoreError::RollbackFailed { phase: StoreRollbackPhase::TempFileCleanup, .. })), "lk rm fail");
            let port_lk = ManualTempIdPort::new(&canon_dir, owner_nz);
            anchor.arm_lock_error();
            let lk_dir_lock = LockedFile::create_new_locked_in_dir_result_with_ops(
                &anchor, &canon_dir, &lk_target, &port_lk, &mut |_| {},
                &mut |_, _| Err(StoreError::LockHeld),
                &mut super::super::locking::hard_link_path, &mut remove_path,
            );
            prop_assert!(matches!(lk_dir_lock.err().map(CreateLockedError::into_store_error), Some(StoreError::RollbackFailed { phase: StoreRollbackPhase::LockDirectory, .. })), "lk dir lock");
            // before_publish arms lock error -> dir_anchor.lock_exclusive Err!
            let lk_bp_lock = LockedFile::create_new_locked_in_dir_result_with_ops(
                &anchor, &canon_dir, &lk_target, &port_lk,
                &mut |_| anchor.arm_lock_error(),
                &mut LockedFile::lock_ref, &mut super::super::locking::hard_link_path, &mut remove_path,
            );
            prop_assert!(lk_bp_lock.is_err());
            // before_publish deletes temp -> verify_temp_locked_file_with_recovery returns IdentityLost(TempFile)!
            let lk_bp_rm = LockedFile::create_new_locked_with_hook(&lk_target, |tmp| {
                drop(fs::remove_file(tmp));
            });
            prop_assert_eq!(lk_bp_rm.err(), Some(StoreError::IdentityLost(StoreIdentityTarget::TempFile)));
            // link_res=Ok + unlink_res=Err (remove fails) -> rollback_published_log_error_locked!
            let lk_unlk = canon_dir.join("lk_unlk.log");
            let lk_unlk_res = LockedFile::create_new_locked_with_ops(
                &lk_unlk,
                |_| {},
                LockedFile::lock_ref,
                |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "rm")),
            );
            prop_assert!(matches!(lk_unlk_res, Err(StoreError::RollbackFailed { phase: StoreRollbackPhase::LogRollback, .. })), "unlink rollback");
            // link_res=Err(AlreadyExists) + removed_tmp=false (remove returns NotFound) -> IdentityLost(TempFile)!
            let lk_ae_gone = LockedFile::create_new_locked_result_with_ops(
                &lk_target,
                |_| {},
                LockedFile::lock_ref,
                |_, _| Err(io::Error::new(io::ErrorKind::AlreadyExists, "ae")),
                |_| Err(io::Error::new(io::ErrorKind::NotFound, "nf")),
            );
            prop_assert_eq!(lk_ae_gone.err().map(CreateLockedError::into_store_error), Some(StoreError::IdentityLost(StoreIdentityTarget::TempFile)));
            // link_res=Err(PermissionDenied) + removed_tmp=true -> Fatal(LinkFile)!
            let lk_link_pd = LockedFile::create_new_locked_result_with_ops(
                &lk_target,
                |_| {},
                LockedFile::lock_ref,
                |_, _| Err(io::Error::new(io::ErrorKind::PermissionDenied, "pd")),
                remove_path,
            );
            prop_assert!(matches!(lk_link_pd.err().map(CreateLockedError::into_store_error), Some(StoreError::Io { op: StoreIoOp::LinkFile, .. })), "link pd");
            // link_res=Err + unlink_res=Err -> RollbackFailed(TempFileCleanup)!
            let lk_both_err = LockedFile::create_new_locked_result_with_ops(
                &lk_target,
                |_| {},
                LockedFile::lock_ref,
                |_, _| Err(io::Error::new(io::ErrorKind::PermissionDenied, "pd")),
                |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "rm")),
            );
            prop_assert!(matches!(lk_both_err.err().map(CreateLockedError::into_store_error), Some(StoreError::RollbackFailed { phase: StoreRollbackPhase::TempFileCleanup, .. })), "both err");

            // open_or_create_locked_with_hook: AlreadyExists race -> opens existing; AlreadyExists + missing -> returns create_err; Fatal -> returns fatal!
            let ooc_p = canon_dir.join("ooc.log");
            let ooc_ok = LockedFile::open_or_create_locked_with_hook(&ooc_p, |_| {
                drop(fs::write(&ooc_p, b"raced"));
            });
            prop_assert!(ooc_ok.is_ok());
            let ooc_miss = LockedFile::open_or_create_locked_with_ops(
                &canon_dir.join("ooc_miss.log"),
                || {},
                |_| {},
                LockedFile::lock_ref,
                |_, _| Err(io::Error::new(io::ErrorKind::AlreadyExists, "ae")),
                remove_path,
            );
            prop_assert!(matches!(ooc_miss, Err(StoreError::Io { op: StoreIoOp::LinkFile, .. })), "ooc miss");
            let ooc_fatal = LockedFile::open_or_create_locked_with_ops(
                &canon_dir.join("ooc_fatal.log"),
                || {},
                |_| {},
                |_, _| Err(StoreError::LockHeld),
                super::super::locking::hard_link_path,
                remove_path,
            );
            prop_assert_eq!(ooc_fatal.err(), Some(StoreError::LockHeld));

            // LockedFile::materialize_and_repair_pair_with_ops_dyn error/rollback/torn-tail arms!
            let pair_sub = canon_dir.join("mat_pair");
            prop_assert!(fs::create_dir_all(&pair_sub).is_ok());
            if let Ok(p_anchor) = DirAnchor::open(&pair_sub) {
                let p_ev = pair_sub.join(EVENT_LOG_FILE_NAME);
                let p_ctx = pair_sub.join(CONTEXT_LOG_FILE_NAME);
                let spec_base = PairMaterializeSpec {
                    dir: &pair_sub,
                    event_path: &p_ev,
                    context_path: &p_ctx,
                    event_truncate_len: None,
                    context_truncate_len: None,
                };
                // (a) event create fails (p_ev is a dir)
                prop_assert!(fs::create_dir_all(&p_ev).is_ok());
                let ev_cr_fail = LockedFile::materialize_and_repair_pair_with_ops_dyn(
                    &spec_base, &p_anchor, &port_lk, None, None, &mut |_| {},
                    &mut DirAnchor::sync_all, &mut truncate_and_sync_file, &mut remove_path,
                );
                prop_assert!(ev_cr_fail.is_err(), "event create fails on dir");
                drop(fs::remove_dir_all(&p_ev));
                // (b) context create fails when created_event=true -> rollback_single_event_error!
                let ctx_cr_fail = LockedFile::materialize_and_repair_pair_with_ops_dyn(
                    &spec_base, &p_anchor, &port_lk, None, None,
                    &mut |_| { drop(fs::create_dir_all(&p_ctx)); },
                    &mut DirAnchor::sync_all, &mut truncate_and_sync_file, &mut remove_path,
                );
                prop_assert!(ctx_cr_fail.is_err(), "context create fails with rollback");
                drop(fs::remove_dir_all(&p_ctx));
                // (c) context create fails when created_event=false (event_existing=Some)!
                prop_assert!(fs::write(&p_ev, b"").is_ok());
                prop_assert!(fs::create_dir_all(&p_ctx).is_ok());
                if let Ok(ef) = File::open(&p_ev) {
                    let ctx_cr_ex = LockedFile::materialize_and_repair_pair_with_ops_dyn(
                        &spec_base, &p_anchor, &port_lk, Some(LockedFile::unchecked(ef)), None, &mut |_| {},
                        &mut DirAnchor::sync_all, &mut truncate_and_sync_file, &mut remove_path,
                    );
                    prop_assert!(ctx_cr_ex.is_err(), "context create fails with existing event");
                }
                drop(fs::remove_dir_all(&p_ctx));
                drop(fs::remove_file(&p_ev));
                // (d) sync_dir fails -> rollback_pair_error!
                prop_assert_eq!(
                    LockedFile::materialize_and_repair_pair_with_ops_dyn(
                        &spec_base, &p_anchor, &port_lk, None, None, &mut |_| {},
                        &mut |_, _| Err(StoreError::LockHeld), &mut truncate_and_sync_file, &mut remove_path,
                    ).err().map(|e| e.kind()),
                    Some(crate::StoreErrorKind::RollbackFailed)
                );
                // (e) torn tails: event truncate err, context truncate err, identity lost before & between truncates!
                let spec_both_torn = PairMaterializeSpec {
                    event_truncate_len: Some(0),
                    context_truncate_len: Some(0),
                    ..spec_base
                };
                // Event truncate fails -> rollback_pair_error!
                let ev_tr_err = LockedFile::materialize_and_repair_pair_with_ops_dyn(
                    &spec_both_torn, &p_anchor, &port_lk, None, None, &mut |_| {},
                    &mut DirAnchor::sync_all,
                    &mut |_, _| Err(io::Error::new(io::ErrorKind::BrokenPipe, "tr")),
                    &mut remove_path,
                );
                prop_assert!(matches!(ev_tr_err, Err(StoreError::Io { op: StoreIoOp::TruncateFile, .. })), "ev trunc err");
                // Context truncate fails on 2nd call -> rollback_pair_error!
                let mut tr_n = 0usize;
                let ctx_tr_err = LockedFile::materialize_and_repair_pair_with_ops_dyn(
                    &spec_both_torn, &p_anchor, &port_lk, None, None, &mut |_| {},
                    &mut DirAnchor::sync_all,
                    &mut |f, len| {
                        tr_n += 1;
                        if tr_n == 1 {
                            truncate_and_sync_file(f, len)
                        } else {
                            Err(io::Error::new(io::ErrorKind::BrokenPipe, "tr2"))
                        }
                    },
                    &mut remove_path,
                );
                prop_assert!(matches!(ctx_tr_err, Err(StoreError::Io { op: StoreIoOp::TruncateFile, .. })), "ctx trunc err");
                // Identity lost between event truncate and context truncate!
                let mut tr_m = 0usize;
                let mid_lost = LockedFile::materialize_and_repair_pair_with_ops_dyn(
                    &spec_both_torn, &p_anchor, &port_lk, None, None, &mut |_| {},
                    &mut DirAnchor::sync_all,
                    &mut |f, len| {
                        tr_m += 1;
                        let r = truncate_and_sync_file(f, len);
                        if tr_m == 1 {
                            drop(fs::remove_file(&p_ctx));
                        }
                        r
                    },
                    &mut remove_path,
                );
                prop_assert_eq!(mid_lost.err(), Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile)));
                // Identity lost before first truncate (inside sync_dir)!
                let pre_lost = LockedFile::materialize_and_repair_pair_with_ops_dyn(
                    &spec_both_torn, &p_anchor, &port_lk, None, None, &mut |_| {},
                    &mut |_, _| {
                        drop(fs::remove_file(&p_ev));
                        Ok(())
                    },
                    &mut truncate_and_sync_file,
                    &mut remove_path,
                );
                prop_assert_eq!(pre_lost.err(), Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile)));
                // Final verify_identities fails after clean context truncate!
                let mut tr_k = 0usize;
                let post_lost = LockedFile::materialize_and_repair_pair_with_ops_dyn(
                    &spec_both_torn, &p_anchor, &port_lk, None, None, &mut |_| {},
                    &mut DirAnchor::sync_all,
                    &mut |f, len| {
                        tr_k += 1;
                        let r = truncate_and_sync_file(f, len);
                        if tr_k == 2 {
                            drop(fs::remove_file(&p_ev));
                        }
                        r
                    },
                    &mut remove_path,
                );
                prop_assert_eq!(post_lost.err(), Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile)));
            }

            // collect_missing_dir_chain (relative single component -> "."), ensure_dir_durable_with errors, ensure_existing_session_dir!
            let (rel_missing, rel_parent) = collect_missing_dir_chain(Path::new("symbiote_nonexistent_rel_chain_xyz"));
            prop_assert_eq!(rel_missing.len(), 1);
            prop_assert_eq!(rel_parent, PathBuf::from("."));
            prop_assert_eq!(
                ensure_dir_durable_with(Path::new(""), |_| Ok(())),
                Err(StoreError::InvalidPath(StorePathError::EmptyPath))
            );
            let nested_new = canon_dir.join("new_sub_a").join("new_sub_b");
            prop_assert_eq!(
                ensure_dir_durable_with(&nested_new, |_| Err(StoreError::LockHeld)),
                Err(StoreError::LockHeld)
            );
            let nested_new2 = canon_dir.join("new_sub_c");
            let mut sync_c = 0usize;
            prop_assert_eq!(
                ensure_dir_durable_with(&nested_new2, |_| {
                    sync_c += 1;
                    if sync_c == 1 { Ok(()) } else { Err(StoreError::LockHeld) }
                }),
                Err(StoreError::LockHeld)
            );
            prop_assert_eq!(
                ensure_existing_session_dir(Path::new("")),
                Err(StoreError::InvalidPath(StorePathError::EmptyPath))
            );
            prop_assert_eq!(
                ensure_existing_session_dir(&canon_dir.join("no_such_session")),
                Err(StoreError::InvalidPath(StorePathError::DirectoryMissingOrInvalid))
            );
            prop_assert_eq!(
                ensure_existing_session_dir(&cr_p),
                Err(StoreError::InvalidPath(StorePathError::DirectoryMissingOrInvalid))
            );
            prop_assert_eq!(ensure_existing_session_dir(&canon_dir), Ok(()));
        }

        #[test]
        fn file_event_context_durable_and_session_persistence_full_contracts(
            item in "[a-z0-9]{1,12}",
            owner_raw in 1u32..=1000,
        ) {
            let Ok(root) = PropTempDir::new() else {
                return Err(TestCaseError::fail("temp dir"));
            };
            let Some(owner_nz) = core::num::NonZeroU32::new(owner_raw) else {
                return Err(TestCaseError::fail("non-zero owner"));
            };
            prop_assert!(fs::create_dir_all(root.path()).is_ok());

            // 1. truncate_torn_log_tail error on read-only file, ensure_round_trip_matches & verify_context_entry_round_trip!
            let ro_p = root.path().join("ro_trunc.log");
            prop_assert!(fs::write(&ro_p, b"abc").is_ok());
            if let Ok(mut ro_f) = File::open(&ro_p) {
                let tr_err = truncate_torn_log_tail(&mut ro_f, 0);
                prop_assert!(matches!(tr_err, Err(StoreError::Io { op: StoreIoOp::TruncateFile, .. })), "ro trunc err");
            }
            prop_assert_eq!(ensure_round_trip_matches(true), Ok(()));
            prop_assert_eq!(
                ensure_round_trip_matches(false),
                Err(StoreError::InvalidRecord(InvalidRecordReason::RoundTripMismatch))
            );
            let Ok(ctx_val) = Context::try_new(vec![item.clone()]) else {
                return Err(TestCaseError::fail("ctx"));
            };
            let cid1 = ContextId::const_new::<1>();
            let cid2 = ContextId::const_new::<2>();
            prop_assert_eq!(
                verify_context_entry_round_trip(
                    Ok((
                        ContextLogLine::Entry {
                            format_version: FormatVersion::CURRENT,
                            id: cid1,
                            context: ctx_val.clone(),
                        },
                        crate::LogDigestStatus::Verified,
                        crate::file_store::LineChainTip::GENESIS,
                    )),
                    cid1,
                    &ctx_val,
                ),
                Ok(())
            );
            prop_assert_eq!(
                verify_context_entry_round_trip(
                    Ok((
                        ContextLogLine::Watermark {
                            format_version: FormatVersion::CURRENT,
                            next_id: Some(cid2),
                        },
                        crate::LogDigestStatus::Verified,
                        crate::file_store::LineChainTip::GENESIS,
                    )),
                    cid1,
                    &ctx_val,
                ),
                Err(StoreError::InvalidRecord(InvalidRecordReason::RoundTripMismatch))
            );
            prop_assert_eq!(
                verify_context_entry_round_trip::<String>(
                    Err(StoreError::CorruptLog {
                        artifact: crate::PersistedArtifactKind::ContextLog,
                        reason: crate::CorruptLogReason::MalformedJson,
                        line: Some(1),
                    }),
                    cid1,
                    &ctx_val,
                ),
                Err(StoreError::InvalidRecord(InvalidRecordReason::RoundTripDecodeFailed))
            );

            // 2. FileEventLogStore: open_with_ops, load_snapshot_readonly[_with_health] errors, accessors, EventLogStore errors!
            let ev_dir = root.path().join("ev_store");
            prop_assert!(fs::create_dir_all(&ev_dir).is_ok());
            // Readonly on missing event_log.jsonl -> NotFound.
            prop_assert_eq!(
                FileEventLogStore::load_snapshot_readonly(&ev_dir),
                Err(StoreError::Io { op: StoreIoOp::OpenFile, kind: StoreIoErrorKind::NotFound })
            );
            // Readonly when event_log.jsonl is a directory -> NotARegularFile.
            let ev_file = ev_dir.join(EVENT_LOG_FILE_NAME);
            prop_assert!(fs::create_dir_all(&ev_file).is_ok());
            prop_assert_eq!(
                FileEventLogStore::load_snapshot_readonly(&ev_dir),
                Err(StoreError::InvalidPath(StorePathError::NotARegularFile))
            );
            drop(fs::remove_dir_all(&ev_file));
            // Readonly when event_log.jsonl is a dangling symlink -> OpenFile Io.
            prop_assert!(std::os::unix::fs::symlink(ev_dir.join("nowhere"), &ev_file).is_ok());
            let ev_dang = FileEventLogStore::load_snapshot_readonly(&ev_dir);
            prop_assert!(matches!(ev_dang, Err(StoreError::Io { op: StoreIoOp::OpenFile, .. })), "ev dangling");
            drop(fs::remove_file(&ev_file));
            // open_with_ops sync_dir err & before_finish unlink on torn tail!
            prop_assert_eq!(
                FileEventLogStore::open_with_ops(&ev_dir, |_, _| Err(StoreError::LockHeld), |_| {}).err(),
                Some(StoreError::LockHeld)
            );
            let w_ev_t = fs::write(&ev_file, b"{\"torn\":1");
            prop_assert!(w_ev_t.is_ok(), "write torn ev_file");
            let ev_bf_lost = FileEventLogStore::open_with_ops(&ev_dir, DirAnchor::sync_all, |d| {
                drop(fs::remove_file(d.join(EVENT_LOG_FILE_NAME)));
            });
            prop_assert_eq!(ev_bf_lost.err(), Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile)));
            // Clean open, accessors, and every EventLogStore error/edge branch!
            if let Ok(mut ev_store) = FileEventLogStore::open(&ev_dir) {
                prop_assert_eq!(ev_store.dir(), ev_dir.as_path());
                prop_assert_eq!(ev_store.path(), ev_file.as_path());
                prop_assert!(ev_store.accepted().is_empty());
                prop_assert!(ev_store.rejected_reasons().is_empty());
                prop_assert!(ev_store.is_empty());
                prop_assert!(!ev_store.is_poisoned());
                let j1 = JobId::const_new::<1>();
                let cur1 = JobReportCursor::Next(JobReportSeq::const_new::<2>());
                let cur2 = JobReportCursor::Next(JobReportSeq::const_new::<5>());
                if let Some(acc1) = make_accepted(2, 1, Fact::JobRunning { job: j1, causes: Vec::new() }) {
                    prop_assert_eq!(ev_store.persist_accepted(&acc1), Ok(()));
                    prop_assert_eq!(ev_store.accepted().len(), 1);
                    prop_assert!(!ev_store.is_empty());
                    prop_assert_eq!(ev_store.accepted_report_metadata(acc1.id()), None);
                    // Duplicate accepted -> DuplicateEvent.
                    prop_assert_eq!(ev_store.persist_accepted(&acc1), Err(StoreError::DuplicateEvent(acc1.id())));
                    // persist_rejected on already accepted -> DuplicateEvent.
                    prop_assert_eq!(ev_store.persist_rejected(acc1.id(), "dup"), Err(StoreError::DuplicateEvent(acc1.id())));
                    // Invalid metadata on non-succeeded fact -> InvalidRecord.
                    let bad_meta = AcceptedReportMetadata {
                        succeeded_outcome: Some(symbiote_petri::GuardTag::const_new::<1>()),
                        ..AcceptedReportMetadata::default()
                    };
                    prop_assert!(matches!(
                        ev_store.persist_accepted_with_metadata(&acc1, &bad_meta),
                        Err(StoreError::InvalidRecord(_))
                    ));
                }
                if let Ok(rej_id) = EventId::try_new(2, 2) {
                    prop_assert_eq!(ev_store.persist_rejected(rej_id, "r1"), Ok(()));
                    prop_assert_eq!(ev_store.rejected_reasons().len(), 1);
                    // AlreadyRejected with None -> Ok(()) idempotent; with Some(cursor) -> persists cursor!
                    prop_assert_eq!(ev_store.persist_rejected_with_cursor(rej_id, "r1", None), Ok(()));
                    prop_assert_eq!(ev_store.persist_rejected_with_cursor(rej_id, "r1", Some((j1, cur1))), Ok(()));
                    // Already covered cursor -> Ok(()) no-op; higher cursor -> persists!
                    prop_assert_eq!(ev_store.persist_job_report_cursor(j1, cur1), Ok(()));
                    prop_assert_eq!(ev_store.persist_job_report_cursor(j1, cur2), Ok(()));
                    let cursors = ev_store.job_report_cursors();
                    prop_assert_eq!(cursors.get(&j1), Some(&cur2));
                }
                // Invalid rejected cursor (coordinator producer).
                if let Ok(coord_id) = EventId::try_new(1, 3) {
                    prop_assert!(matches!(
                        ev_store.persist_rejected_with_cursor(coord_id, "bad", Some((j1, cur1))),
                        Err(StoreError::InvalidRecord(_))
                    ));
                }
                // RecordTooLarge on cursor & accepted via tight max_line_bytes!
                let saved_max = ev_store.max_line_bytes;
                ev_store.max_line_bytes = 4;
                if let Some(acc2) = make_accepted(2, 4, Fact::JobRunning { job: j1, causes: Vec::new() }) {
                    prop_assert!(matches!(ev_store.persist_accepted(&acc2), Err(StoreError::RecordTooLarge { .. })), "ev acc too large");
                }
                let cur3 = JobReportCursor::Next(JobReportSeq::const_new::<9>());
                prop_assert!(matches!(ev_store.persist_job_report_cursor(j1, cur3), Err(StoreError::RecordTooLarge { .. })), "ev cur too large");
                ev_store.max_line_bytes = saved_max;
                // ReportCursorRecords capacity exceeded via limited ReportCursors!
                ev_store.report_cursors = crate::report_cursors::ReportCursors::with_max_records(0);
                prop_assert_eq!(
                    ev_store.persist_job_report_cursor(JobId::const_new::<2>(), cur1),
                    Err(StoreError::CapacityExceeded {
                        resource: StoreCapacityResource::ReportCursorRecords,
                        limit: 0,
                    })
                );
                // Poison ev_store by replacing underlying handle with read-only file!
                if let Ok(ro_ev) = File::open(&ev_file) {
                    ev_store.log.replace_file(LockedFile::unchecked(ro_ev));
                    if let Ok(rej_p) = EventId::try_new(2, 50) {
                        prop_assert_eq!(ev_store.persist_rejected(rej_p, "p"), Err(StoreError::Poisoned(StoreKind::EventLog)));
                        prop_assert!(ev_store.is_poisoned());
                        prop_assert_eq!(ev_store.persist_rejected(rej_p, "p"), Err(StoreError::Poisoned(StoreKind::EventLog)));
                        prop_assert_eq!(ev_store.persist_job_report_cursor(j1, cur3), Err(StoreError::Poisoned(StoreKind::EventLog)));
                    }
                }
            }

            // 3. FileContextLog<String> & DurableContextStore<String>: open_with_ops, load_readonly errors, accessors, watermark, limits, integrity!
            let ctx_dir = root.path().join("ctx_store");
            prop_assert!(fs::create_dir_all(&ctx_dir).is_ok());
            // Readonly when contexts.jsonl absent -> Ok((empty, Clean)).
            prop_assert_eq!(
                FileContextLog::<String>::load_readonly_with_health(&ctx_dir),
                Ok((ContextStore::new(), LogTailHealth::Clean))
            );
            let ctx_file = ctx_dir.join(CONTEXT_LOG_FILE_NAME);
            prop_assert!(fs::create_dir_all(&ctx_file).is_ok());
            prop_assert_eq!(
                FileContextLog::<String>::load_readonly(&ctx_dir),
                Err(StoreError::InvalidPath(StorePathError::NotARegularFile))
            );
            drop(fs::remove_dir_all(&ctx_file));
            prop_assert!(std::os::unix::fs::symlink(ctx_dir.join("nowhere"), &ctx_file).is_ok());
            let ctx_dang = FileContextLog::<String>::load_readonly(&ctx_dir);
            prop_assert!(matches!(ctx_dang, Err(StoreError::Io { op: StoreIoOp::OpenFile, .. })), "ctx dangling");
            drop(fs::remove_file(&ctx_file));
            prop_assert_eq!(
                FileContextLog::<String>::open_with_ops(&ctx_dir, |_, _| Err(StoreError::LockHeld), |_| {}).err(),
                Some(StoreError::LockHeld)
            );
            let w_ctx_t = fs::write(&ctx_file, b"{\"torn\":1");
            prop_assert!(w_ctx_t.is_ok(), "write torn ctx_file");
            let ctx_bf_lost = FileContextLog::<String>::open_with_ops(&ctx_dir, DirAnchor::sync_all, |d| {
                drop(fs::remove_file(d.join(CONTEXT_LOG_FILE_NAME)));
            });
            prop_assert_eq!(ctx_bf_lost.err(), Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile)));

            // DurableContextStore<String> full API!
            let dur_dir = root.path().join("dur_ctx");
            if let Ok(mut dcs) = DurableContextStore::<String>::open(&dur_dir) {
                prop_assert!(dcs.is_empty());
                prop_assert_eq!(dcs.len(), 0);
                prop_assert_eq!(dcs.next_id(), Some(cid1));
                prop_assert_eq!(dcs.get(cid1), None);
                prop_assert_eq!(dcs.find_id(&ctx_val), None);
                prop_assert_eq!(dcs.contexts().len(), 0);
                prop_assert_eq!(dcs.log().dir(), dur_dir.as_path());
                let expected_ctx_path = dur_dir.join(CONTEXT_LOG_FILE_NAME);
                prop_assert_eq!(dcs.log().path(), expected_ctx_path.as_path());
                prop_assert!(dcs.log().is_empty());
                prop_assert_eq!(dcs.log().len(), 0);
                prop_assert!(!dcs.log().is_poisoned());
                prop_assert_eq!(dcs.intern(ctx_val.clone()), Ok(Ok(cid1)));
                prop_assert_eq!(dcs.intern(ctx_val.clone()), Ok(Ok(cid1)));
                prop_assert_eq!(dcs.find_id(&ctx_val), Some(cid1));
                prop_assert_eq!(dcs.get(cid1), Some(&ctx_val));
                prop_assert_eq!(dcs.len(), 1);
                prop_assert!(!dcs.is_empty());
                let (mut clog, cstore) = dcs.into_parts();
                prop_assert_eq!(cstore.len(), 1);
                // ensure_persisted: exact match, mismatch, missing!
                prop_assert_eq!(clog.ensure_persisted(cid1, &ctx_val), Ok(()));
                if let Ok(ctx_other) = Context::try_new(vec![format!("{item}-other")]) {
                    prop_assert_eq!(
                        clog.ensure_persisted(cid1, &ctx_other),
                        Err(StoreError::ContextIntegrity(StoreContextIntegrityError::ContextMismatch(cid1)))
                    );
                    prop_assert_eq!(
                        clog.ensure_persisted(cid2, &ctx_other),
                        Err(StoreError::ContextIntegrity(StoreContextIntegrityError::MissingDurableContext(cid2)))
                    );
                    // Duplicate id, duplicate value, max_entries, max_lines, watermark, max_line_bytes, poison!
                    prop_assert_eq!(
                        clog.persist_context(cid1, &ctx_other),
                        Err(StoreError::ContextIntegrity(StoreContextIntegrityError::DuplicateContextId(cid1)))
                    );
                    prop_assert_eq!(
                        clog.persist_context(cid2, &ctx_val),
                        Err(StoreError::ContextIntegrity(StoreContextIntegrityError::DuplicateContextValue { existing: cid1 }))
                    );
                    let saved_me = clog.max_entries;
                    clog.max_entries = 1;
                    prop_assert_eq!(
                        clog.persist_context(cid2, &ctx_other),
                        Err(StoreError::CapacityExceeded { resource: StoreCapacityResource::ContextLogEntries, limit: 1 })
                    );
                    clog.max_entries = saved_me;
                    let saved_ml = clog.max_lines;
                    clog.max_lines = clog.line_count;
                    prop_assert_eq!(
                        clog.persist_watermark(Some(cid2)),
                        Err(StoreError::CapacityExceeded { resource: StoreCapacityResource::ContextLogLines, limit: clog.line_count })
                    );
                    prop_assert_eq!(
                        clog.persist_context(cid2, &ctx_other),
                        Err(StoreError::CapacityExceeded { resource: StoreCapacityResource::ContextLogLines, limit: clog.line_count })
                    );
                    clog.max_lines = saved_ml;
                    let saved_mlb = clog.max_line_bytes;
                    clog.max_line_bytes = 4;
                    prop_assert!(matches!(clog.persist_watermark(Some(cid2)), Err(StoreError::RecordTooLarge { .. })), "wm too large");
                    prop_assert!(matches!(clog.persist_context(cid2, &ctx_other), Err(StoreError::RecordTooLarge { .. })), "ctx too large");
                    clog.max_line_bytes = saved_mlb;
                    prop_assert_eq!(clog.persist_watermark(Some(cid2)), Ok(()));
                    // Poison context log with read-only file!
                    if let Ok(ro_c) = File::open(dur_dir.join(CONTEXT_LOG_FILE_NAME)) {
                        clog.log.replace_file(LockedFile::unchecked(ro_c));
                        prop_assert_eq!(clog.persist_watermark(None), Err(StoreError::Poisoned(StoreKind::ContextLog)));
                        prop_assert!(clog.is_poisoned());
                        prop_assert_eq!(clog.ensure_persisted(cid1, &ctx_val), Err(StoreError::Poisoned(StoreKind::ContextLog)));
                    }
                }
            }

            // 4. SessionPersistence full API, accessors, readonly fallback, open_session_logs_with_hook_and_ops, commit/rollback!
            let sess_dir = root.path().join("sess_bundle");
            let port_sp = std::sync::Arc::new(ManualTempIdPort::new(root.path(), owner_nz));
            prop_assert!(SessionPersistence::open_readonly(&sess_dir).is_err());
            let Ok(sp) = SessionPersistence::open_with_temp_id(&sess_dir, std::sync::Arc::clone(&port_sp)) else {
                return Err(TestCaseError::fail("SessionPersistence::open_with_temp_id"));
            };
            prop_assert_eq!(sp.dir(), sess_dir.as_path());
            let _ = sp.temp_id();
            prop_assert_eq!(sp.event_log_path(), sess_dir.join(EVENT_LOG_FILE_NAME));
            prop_assert_eq!(sp.contexts_path(), sess_dir.join(CONTEXTS_FILE_NAME));
            prop_assert_eq!(sp.context_log_path(), sess_dir.join(CONTEXT_LOG_FILE_NAME));
            prop_assert_eq!(sp.artifacts_dir(), sess_dir.join(super::super::ARTIFACTS_DIR_NAME));
            prop_assert!(SessionPersistence::open_readonly(&sess_dir).is_ok());
            prop_assert!(SessionPersistence::open_readonly_with_temp_id(&sess_dir, port_sp).is_ok());
            prop_assert!(sp.open_artifact_store().is_ok());
            let ro_art = sp.open_readonly_artifact_store();
            prop_assert!(ro_art.is_read_only());

            // Save legacy contexts.json -> load_readonly_contexts falls back to contexts.json when contexts.jsonl absent!
            let mut cs_snap = ContextStore::<String>::new();
            let _ = cs_snap.intern(ctx_val.clone());
            prop_assert_eq!(sp.save_contexts(&cs_snap), Ok(()));
            prop_assert_eq!(sp.load_contexts::<String>(), Ok(cs_snap.clone()));
            prop_assert_eq!(sp.load_readonly_contexts::<String>(), Ok(cs_snap));

            // open_event_log, open_context_log, open_durable_context_store, open_session_logs, readonly snapshot & contexts!
            prop_assert!(sp.open_event_log().is_ok());
            prop_assert!(sp.open_context_log::<String>().is_ok());
            prop_assert!(sp.open_durable_context_store::<String>().is_ok());
            prop_assert!(sp.open_session_logs::<String>().is_ok());
            prop_assert!(sp.load_readonly_event_log_snapshot().is_ok());
            prop_assert!(sp.load_readonly_event_log_snapshot_with_health().is_ok());
            // Now contexts.jsonl exists -> load_readonly_contexts reads contexts.jsonl!
            prop_assert!(sp.load_readonly_contexts::<String>().is_ok());

            // open_session_logs_with_guard (guard Err leaves logs untouched) + open_session_logs_with_hook_and_ops
            // (identity lost on existing event/context log inside guard)!
            let guard_dir = root.path().join("guard_sess");
            if let Ok(g_sp) = SessionPersistence::open(&guard_dir) {
                prop_assert_eq!(
                    g_sp.open_session_logs_with_guard::<String, StoreError, _>(|_, _| Err(StoreError::LockHeld)).err(),
                    Some(StoreError::LockHeld)
                );
                // Pre-create torn event & context logs, then guard unlinks event log -> materialize identity check fails!
                let w_ge = fs::write(g_sp.event_log_path(), b"{\"torn\":1");
                let w_gc = fs::write(g_sp.context_log_path(), b"{\"torn\":1");
                prop_assert!(w_ge.is_ok(), "write torn guard event log");
                prop_assert!(w_gc.is_ok(), "write torn guard context log");
                let ev_gone_in_guard = g_sp.open_session_logs_with_hook_and_ops::<String, StoreError, _, _, _, _, _>(
                    |cdir, _, _| {
                        drop(fs::remove_file(cdir.join(EVENT_LOG_FILE_NAME)));
                        Ok(())
                    },
                    |_| {},
                    PairMaterializeOps { sync_dir: DirAnchor::sync_all, truncate: truncate_and_sync_file, remove: remove_path },
                );
                prop_assert_eq!(ev_gone_in_guard.err(), Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile)));
                prop_assert!(fs::write(g_sp.event_log_path(), b"").is_ok());
                let ctx_gone_in_guard = g_sp.open_session_logs_with_hook_and_ops::<String, StoreError, _, _, _, _, _>(
                    |cdir, _, _| {
                        drop(fs::remove_file(cdir.join(CONTEXT_LOG_FILE_NAME)));
                        Ok(())
                    },
                    |_| {},
                    PairMaterializeOps { sync_dir: DirAnchor::sync_all, truncate: truncate_and_sync_file, remove: remove_path },
                );
                prop_assert_eq!(ctx_gone_in_guard.err(), Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile)));
            }

            // open_session_logs_with_commit_ops: run all 4 commit/rollback outcomes through ONE
            // concrete closure instantiation so every branch in open_session_logs_with_commit_ops_for_dir
            // is covered within a single monomorphization:
            //   0: happy path calling verify_logs inside commit
            //   1: post-commit verify fails + rollback_commit Ok + commit_remove Ok
            //   2: post-commit verify fails + rollback_commit Err (CommitRollback)
            //   3: commit fails + commit_remove Err (LogRollback)
            for mode in 0u8..=3u8 {
                let c_dir = root.path().join(format!("commit_sess_{mode}"));
                if let Ok(c_sp) = SessionPersistence::open(&c_dir) {
                    let res = c_sp.open_session_logs_with_commit_ops::<String, StoreError, _, _, _, (), _, _, _, _>(
                        |_, _, _| Ok(()),
                        |cdir, verify| match mode {
                            0 => verify(),
                            1 | 2 => {
                                drop(fs::remove_file(cdir.join(EVENT_LOG_FILE_NAME)));
                                Ok(())
                            }
                            _ => Err(StoreError::LockHeld),
                        },
                        |()| {
                            if mode == 2 {
                                Err(StoreError::LockHeld)
                            } else {
                                Ok(())
                            }
                        },
                        PairMaterializeOps {
                            sync_dir: DirAnchor::sync_all,
                            truncate: truncate_and_sync_file,
                            remove: remove_path,
                        },
                        |p| {
                            if mode == 3 {
                                Err(io::Error::new(io::ErrorKind::PermissionDenied, "rm"))
                            } else {
                                remove_path(p)
                            }
                        },
                    );
                    match mode {
                        0 => prop_assert!(res.is_ok(), "mode 0 commit should succeed"),
                        1 => prop_assert_eq!(
                            res.err(),
                            Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile))
                        ),
                        2 => prop_assert!(
                            matches!(
                                res,
                                Err(StoreError::RollbackFailed {
                                    phase: StoreRollbackPhase::CommitRollback,
                                    ..
                                })
                            ),
                            "mode 2 should yield CommitRollback"
                        ),
                        _ => prop_assert!(
                            matches!(
                                res,
                                Err(StoreError::RollbackFailed {
                                    phase: StoreRollbackPhase::LogRollback,
                                    ..
                                })
                            ),
                            "mode 3 should yield LogRollback"
                        ),
                    }
                }
            }

            // 5. Final locking.rs & file_store.rs edge contracts (NotFound unlink, partial pair rollback,
            // directory identity drift, pre-existing temp collision, bare parent_dir_or_dot, corrupt/poisoned
            // standalone and paired store paths).
            {
                use std::os::unix::fs::PermissionsExt as _;

                use symbiote_event_log::EventCapacity;

                use crate::file_store::locking::{
                    hard_link_path, parent_dir_or_dot, remove_file_ignoring_not_found_with,
                };
                use crate::file_store::snapshot::next_temp_path_with;
                use crate::file_store::{
                    materialize_prepared_session_logs_for_dir,
                    open_and_replay_existing_session_logs_for_dir,
                };
                use crate::temp_id::OsTempIdPort;

                let j1 = JobId::const_new::<1>();
                let Ok(ctx_val2) = Context::try_new(vec![format!("{item}_2")]) else {
                    return Err(TestCaseError::fail("ctx2"));
                };

                // locking.rs:241 NotFound ignored on unlink.
                let nf_res =
                    remove_file_ignoring_not_found_with(&root.path().join("nf_unlink"), |_| {
                        Err(io::Error::from(io::ErrorKind::NotFound))
                    });
                prop_assert!(nf_res.is_ok(), "NotFound unlink must be ignored");
                // locking.rs:1027 bare filename -> ".".
                prop_assert_eq!(parent_dir_or_dot(Path::new("bare.jsonl")), Path::new("."));
                // locking.rs:845 missing parent directory in open_or_create_locked_with_ops.
                let no_parent_res = LockedFile::open_or_create_locked_with_ops(
                    &root.path().join("no_parent_dir/log.jsonl"),
                    || {},
                    |_| {},
                    LockedFile::lock_ref,
                    hard_link_path,
                    remove_path,
                );
                prop_assert!(no_parent_res.is_err(), "missing parent must fail");

                // locking.rs:309,323 MaterializedLogPair rollback when only created_event is true.
                let rb_ev_only = root.path().join("rb_ev_only");
                prop_assert!(fs::create_dir_all(&rb_ev_only).is_ok());
                if let Ok(rb_anc) = DirAnchor::open(&rb_ev_only) {
                    let ev_p = rb_ev_only.join(EVENT_LOG_FILE_NAME);
                    let ctx_p = rb_ev_only.join(CONTEXT_LOG_FILE_NAME);
                    if let (Ok(ef), Ok(cf)) = (
                        LockedFile::open_or_create_locked_in_dir(&rb_anc, &rb_ev_only, &ev_p, &OsTempIdPort::new()),
                        LockedFile::open_or_create_locked_in_dir(&rb_anc, &rb_ev_only, &ctx_p, &OsTempIdPort::new()),
                    ) {
                        let pair_ev_only = MaterializedLogPair {
                            event_file: ef,
                            context_file: cf,
                            created_event: true,
                            created_context: false,
                        };
                        let mut rm_fn = remove_path;
                        let mut sd_fn = DirAnchor::sync_all;
                        prop_assert_eq!(
                            pair_ev_only.rollback_created_with(
                                &rb_anc, &rb_ev_only, &ev_p, &ctx_p, &mut rm_fn, &mut sd_fn
                            ),
                            Ok(())
                        );
                        prop_assert!(!ev_p.exists());
                        prop_assert!(ctx_p.exists());
                    }
                }

                // Helper to swap a directory with a fresh directory at the same path.
                let swap_dir = |dir: &Path, suffix: &str| {
                    let moved = root.path().join(suffix);
                    drop(fs::rename(dir, &moved));
                    drop(fs::create_dir_all(dir));
                };

                // locking.rs:506,515,516 try_open_existing_locked_in_dir_with_hook dir drift & locked_file_matches_path Err.
                let lk_d1 = root.path().join("lk_try_open");
                prop_assert!(fs::create_dir_all(&lk_d1).is_ok());
                let lk_f1 = lk_d1.join("a.jsonl");
                prop_assert!(fs::write(&lk_f1, b"").is_ok());
                if let Ok(anc1) = DirAnchor::open(&lk_d1) {
                    // (a) before_lock chmods parent_dir 0o000 -> ensure_matches Ok, locked_file_matches_path Err (516)!
                    let mut chmod_once = false;
                    let res_516 = LockedFile::try_open_existing_locked_in_dir_with_hook(
                        &anc1,
                        &lk_d1,
                        &lk_f1,
                        &mut || {
                            if !chmod_once {
                                chmod_once = true;
                                drop(fs::set_permissions(&lk_d1, fs::Permissions::from_mode(0o000)));
                            }
                        },
                    );
                    drop(fs::set_permissions(&lk_d1, fs::Permissions::from_mode(0o755)));
                    prop_assert!(res_516.is_err());

                    // (b) before_lock swaps parent_dir -> second ensure_matches fails (515)!
                    let mut swapped_515 = false;
                    let res_515 = LockedFile::try_open_existing_locked_in_dir_with_hook(
                        &anc1,
                        &lk_d1,
                        &lk_f1,
                        &mut || {
                            if !swapped_515 {
                                swapped_515 = true;
                                swap_dir(&lk_d1, "lk_try_open_old1");
                            }
                        },
                    );
                    prop_assert_eq!(res_515.err(), Some(StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory)));

                    // (c) Now anc1 is already stale -> first ensure_matches fails (506) and create_new fails (557)!
                    prop_assert_eq!(
                        LockedFile::try_open_existing_locked_in_dir_with_hook(&anc1, &lk_d1, &lk_f1, &mut || {}).err(),
                        Some(StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory))
                    );
                    let stale_create = LockedFile::create_new_locked_in_dir_result_with_ops(
                        &anc1,
                        &lk_d1,
                        &lk_f1,
                        &OsTempIdPort::new(),
                        &mut |_| {},
                        &mut LockedFile::lock_ref,
                        &mut hard_link_path,
                        &mut remove_path,
                    );
                    prop_assert!(
                        matches!(
                            stale_create,
                            Err(CreateLockedError::Fatal(StoreError::IdentityLost(
                                StoreIdentityTarget::SessionDirectory
                            )))
                        ),
                        "expected stale dir identity lost"
                    );
                }

                // locking.rs:562-563 pre-existing temp file collision on create_new!
                let lk_d2 = root.path().join("lk_tmp_col");
                prop_assert!(fs::create_dir_all(&lk_d2).is_ok());
                if let Ok(anc2) = DirAnchor::open(&lk_d2) {
                    let target2 = lk_d2.join("col.jsonl");
                    let tid_probe = ManualTempIdPort::new(&lk_d2, owner_nz);
                    let expected_tmp = next_temp_path_with(&lk_d2, "col.jsonl", &tid_probe);
                    prop_assert!(fs::write(&expected_tmp, b"held").is_ok());
                    let tid_live = ManualTempIdPort::new(&lk_d2, owner_nz);
                    let col_res = LockedFile::create_new_locked_in_dir_result_with_ops(
                        &anc2,
                        &lk_d2,
                        &target2,
                        &tid_live,
                        &mut |_| {},
                        &mut LockedFile::lock_ref,
                        &mut hard_link_path,
                        &mut remove_path,
                    );
                    prop_assert!(
                        matches!(
                            col_res,
                            Err(CreateLockedError::Fatal(StoreError::Io { op: StoreIoOp::OpenFile, .. }))
                        ),
                        "expected OpenFile on temp collision"
                    );
                }

                // locking.rs:576 lock_fn swaps parent_dir and fails -> DirectoryIdentityCheck rollback phase!
                let lk_d3 = root.path().join("lk_lock_swap");
                prop_assert!(fs::create_dir_all(&lk_d3).is_ok());
                if let Ok(anc3) = DirAnchor::open(&lk_d3) {
                    let target3 = lk_d3.join("s.jsonl");
                    let lock_swap_res = LockedFile::create_new_locked_in_dir_result_with_ops(
                        &anc3,
                        &lk_d3,
                        &target3,
                        &OsTempIdPort::new(),
                        &mut |_| {},
                        &mut |_, _| {
                            swap_dir(&lk_d3, "lk_lock_swap_old");
                            Err(StoreError::LockHeld)
                        },
                        &mut hard_link_path,
                        &mut remove_path,
                    );
                    prop_assert!(
                        matches!(
                            lock_swap_res,
                            Err(CreateLockedError::Fatal(StoreError::RollbackFailed {
                                phase: StoreRollbackPhase::DirectoryIdentityCheck,
                                ..
                            }))
                        ),
                        "expected DirectoryIdentityCheck rollback phase"
                    );
                }

                // locking.rs:667 link AlreadyExists + remove_fn removes tmp AND swaps parent_dir!
                let lk_d4 = root.path().join("lk_ae_swap");
                prop_assert!(fs::create_dir_all(&lk_d4).is_ok());
                if let Ok(anc4) = DirAnchor::open(&lk_d4) {
                    let target4 = lk_d4.join("ae.jsonl");
                    let ae_swap_res = LockedFile::create_new_locked_in_dir_result_with_ops(
                        &anc4,
                        &lk_d4,
                        &target4,
                        &OsTempIdPort::new(),
                        &mut |_| {},
                        &mut LockedFile::lock_ref,
                        &mut |_, _| Err(io::Error::from(io::ErrorKind::AlreadyExists)),
                        &mut |p| {
                            let res = remove_path(p);
                            swap_dir(&lk_d4, "lk_ae_swap_old");
                            res
                        },
                    );
                    prop_assert!(
                        matches!(
                            ae_swap_res,
                            Err(CreateLockedError::Fatal(StoreError::IdentityLost(
                                StoreIdentityTarget::SessionDirectory
                            )))
                        ),
                        "expected SessionDirectory identity lost after AlreadyExists"
                    );
                }

                // locking.rs:809 open_or_create_locked_in_dir_with_ops_dyn fallback try_open fails after AlreadyExists!
                let lk_d5 = root.path().join("lk_ae_reopen_err");
                prop_assert!(fs::create_dir_all(&lk_d5).is_ok());
                {
                    let target5 = lk_d5.join("re.jsonl");
                    let created_in_link = core::cell::Cell::new(false);
                    prop_assert_eq!(
                        LockedFile::open_or_create_locked_with_ops(
                            &target5,
                            || {
                                if created_in_link.get() {
                                    swap_dir(&lk_d5, "lk_ae_reopen_old");
                                }
                            },
                            |_| {},
                            LockedFile::lock_ref,
                            |_, dst| {
                                created_in_link.set(true);
                                drop(fs::write(dst, b""));
                                Err(io::Error::from(io::ErrorKind::AlreadyExists))
                            },
                            remove_path,
                        )
                        .err(),
                        Some(StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory))
                    );
                }

                // file_store.rs:135,249 FileEventLogStore::open_with_ops dir swap on clean log!
                let ev_clean_swap = root.path().join("ev_clean_swap");
                prop_assert!(fs::create_dir_all(&ev_clean_swap).is_ok());
                prop_assert_eq!(
                    FileEventLogStore::open_with_ops(&ev_clean_swap, DirAnchor::sync_all, |cdir| {
                        let moved = root.path().join("ev_clean_swap_old");
                        drop(fs::rename(cdir, &moved));
                        drop(fs::create_dir_all(cdir));
                    })
                    .err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory))
                );

                // file_store.rs:221,587,1054 canonicalize_and_anchor_dir failure on 0o000 existing dir!
                let no_open_dir = root.path().join("no_open_dir");
                prop_assert!(fs::create_dir_all(&no_open_dir).is_ok());
                if fs::set_permissions(&no_open_dir, fs::Permissions::from_mode(0o000)).is_ok() {
                    let r_ev = FileEventLogStore::open(&no_open_dir);
                    let r_ctx = FileContextLog::<String>::open(&no_open_dir);
                    let r_pair = open_and_replay_existing_session_logs_for_dir::<String>(&no_open_dir);
                    drop(fs::set_permissions(&no_open_dir, fs::Permissions::from_mode(0o755)));
                    prop_assert!(r_ev.is_err());
                    prop_assert!(r_ctx.is_err());
                    prop_assert!(r_pair.is_err());
                }

                // file_store.rs:241,312,341,604,612,684,1082,1093 corrupt/absent standalone & paired logs!
                let bad_ev_dir = root.path().join("bad_ev_dir");
                prop_assert!(fs::create_dir_all(&bad_ev_dir).is_ok());
                prop_assert!(fs::write(bad_ev_dir.join(EVENT_LOG_FILE_NAME), b"not-json\n").is_ok());
                prop_assert!(FileEventLogStore::open(&bad_ev_dir).is_err());
                prop_assert!(FileEventLogStore::load_snapshot_readonly(&bad_ev_dir).is_err());
                prop_assert!(open_and_replay_existing_session_logs_for_dir::<String>(&bad_ev_dir).is_err());
                prop_assert!(FileEventLogStore::load_snapshot_readonly(root.path().join("no_such_ev_dir")).is_err());

                let bad_ctx_dir = root.path().join("bad_ctx_dir");
                prop_assert!(fs::create_dir_all(&bad_ctx_dir).is_ok());
                prop_assert!(fs::write(bad_ctx_dir.join(CONTEXT_LOG_FILE_NAME), b"not-json\n").is_ok());
                prop_assert!(FileContextLog::<String>::open(&bad_ctx_dir).is_err());
                prop_assert!(open_and_replay_existing_session_logs_for_dir::<String>(&bad_ctx_dir).is_err());
                prop_assert!(FileContextLog::<String>::load_readonly(root.path().join("no_such_ctx_dir")).is_err());

                let ctx_clean_rm = root.path().join("ctx_clean_rm");
                prop_assert_eq!(
                    FileContextLog::<String>::open_with_ops(&ctx_clean_rm, DirAnchor::sync_all, |cdir| {
                        drop(fs::remove_file(cdir.join(CONTEXT_LOG_FILE_NAME)));
                    })
                    .err(),
                    Some(StoreError::IdentityLost(StoreIdentityTarget::LogFile))
                );

                // file_store.rs:586,884,1038,1053,1328 empty session dir errors (matching concrete &PathBuf instantiations!).
                let empty_pb = PathBuf::new();
                prop_assert!(FileContextLog::<String>::open(&empty_pb).is_err());
                prop_assert!(DurableContextStore::<String>::open(&empty_pb).is_err());
                prop_assert!(SessionPersistence::open(&empty_pb).is_err());
                prop_assert!(
                    SessionPersistence::open_with_temp_id(
                        &empty_pb,
                        std::sync::Arc::new(ManualTempIdPort::new(&empty_pb, owner_nz)),
                    )
                    .is_err()
                );
                prop_assert!(open_and_replay_existing_session_logs_for_dir::<String>(&empty_pb).is_err());

                // file_store.rs:402,456,469,470 FileEventLogStore caps & poisoned persist_accepted!
                let cap_ev_dir = root.path().join("cap_ev_dir");
                if let Ok(mut cap_ev) = FileEventLogStore::open(&cap_ev_dir) {
                    // 469: encode_rejected_line_bounded RecordTooLarge
                    let orig_max = cap_ev.max_line_bytes;
                    cap_ev.max_line_bytes = 4;
                    if let Ok(eid_big) = EventId::try_new(2, 1) {
                        prop_assert!(matches!(cap_ev.persist_rejected(eid_big, "r"), Err(StoreError::RecordTooLarge { .. })), "rej too large");
                    }
                    cap_ev.max_line_bytes = orig_max;
                    // 470: fresh.reserve reason byte cap exceeded
                    cap_ev.events = crate::event_ledger::EventLedger::with_limits(EventCapacity::const_new::<4>(), 1);
                    if let Ok(eid_bytes) = EventId::try_new(2, 2) {
                        prop_assert!(matches!(
                            cap_ev.persist_rejected(eid_bytes, "exceeds-1-byte"),
                            Err(StoreError::CapacityExceeded { resource: StoreCapacityResource::RejectedReasonBytes, .. })
                        ), "rej reason bytes cap");
                    }
                    // 456: rejected_entry count cap exceeded
                    cap_ev.events = crate::event_ledger::EventLedger::with_limits(EventCapacity::const_new::<1>(), 64);
                    if let (Ok(eid_c1), Ok(eid_c2)) = (EventId::try_new(2, 3), EventId::try_new(2, 4)) {
                        prop_assert_eq!(cap_ev.persist_rejected(eid_c1, "ok"), Ok(()));
                        prop_assert!(matches!(
                            cap_ev.persist_rejected(eid_c2, "cap"),
                            Err(StoreError::CapacityExceeded { resource: StoreCapacityResource::RejectedEvents, .. })
                        ), "rej count cap");
                    }
                    // 402: poisoned persist_accepted (reset cap first so persist_rejected reaches log.append and poisons!)
                    cap_ev.events = crate::event_ledger::EventLedger::with_limits(EventCapacity::const_new::<4>(), 64);
                    if let Ok(ro_cap_ev) = File::open(cap_ev.path()) {
                        cap_ev.log.replace_file(LockedFile::unchecked(ro_cap_ev));
                        if let Ok(eid_p) = EventId::try_new(2, 99) {
                            prop_assert_eq!(cap_ev.persist_rejected(eid_p, "p"), Err(StoreError::Poisoned(StoreKind::EventLog)));
                        }
                        prop_assert!(cap_ev.is_poisoned());
                        if let Some(acc_p) = make_accepted(2, 100, Fact::JobRunning { job: j1, causes: Vec::new() }) {
                            prop_assert_eq!(cap_ev.persist_accepted(&acc_p), Err(StoreError::Poisoned(StoreKind::EventLog)));
                        }
                    }
                }

                // file_store.rs:736,789,822 poisoned FileContextLog on persist_context & persist_watermark!
                let p_ctx_dir = root.path().join("poison_ctx_dir");
                if let Ok((mut p_ctx, _)) = FileContextLog::<String>::open(&p_ctx_dir)
                    && let Ok(ro_ctx) = File::open(p_ctx.path())
                {
                    p_ctx.log.replace_file(LockedFile::unchecked(ro_ctx));
                    prop_assert_eq!(
                        p_ctx.persist_context(cid1, &ctx_val),
                        Err(StoreError::Poisoned(StoreKind::ContextLog))
                    );
                    prop_assert_eq!(
                        p_ctx.persist_watermark(Some(cid2)),
                        Err(StoreError::Poisoned(StoreKind::ContextLog))
                    );
                    prop_assert_eq!(
                        p_ctx.persist_context(cid2, &ctx_val2),
                        Err(StoreError::Poisoned(StoreKind::ContextLog))
                    );
                }

                // file_store.rs:1127,1158 materialize_prepared_session_logs_for_dir dir drift & materialize failure!
                let mat_dir = root.path().join("mat_drift");
                if let Ok(rep1) = open_and_replay_existing_session_logs_for_dir::<String>(&mat_dir) {
                    let cdir = rep1.canonical_dir.clone();
                    let moved = root.path().join("mat_drift_old");
                    drop(fs::rename(&cdir, &moved));
                    drop(fs::create_dir_all(&cdir));
                    prop_assert_eq!(
                        materialize_prepared_session_logs_for_dir(
                            rep1,
                            &OsTempIdPort::new(),
                            &mut |_| {},
                            &mut DirAnchor::sync_all,
                            &mut truncate_and_sync_file,
                            &mut remove_path,
                        )
                        .err(),
                        Some(StoreError::IdentityLost(StoreIdentityTarget::SessionDirectory))
                    );
                }
                let mat_dir2 = root.path().join("mat_sync_fail");
                if let Ok(rep2) = open_and_replay_existing_session_logs_for_dir::<String>(&mat_dir2) {
                    prop_assert_eq!(
                        materialize_prepared_session_logs_for_dir(
                            rep2,
                            &OsTempIdPort::new(),
                            &mut |_| {},
                            &mut |_, _| Err(StoreError::LockHeld),
                            &mut truncate_and_sync_file,
                            &mut remove_path,
                        )
                        .err(),
                        Some(StoreError::RollbackFailed {
                            primary: Some(crate::StoreErrorKind::LockHeld),
                            phase: StoreRollbackPhase::DirectorySync,
                        })
                    );
                }
            }
        }
    }
}
