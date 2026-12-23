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
