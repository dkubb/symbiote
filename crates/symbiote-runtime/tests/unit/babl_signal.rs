use symbiote_babl::{
    CausalParents, ClaimStatus, CrateName, FormatVersion as BablFormatVersion, GitOid,
    RequirementTag, SignalLog, SignalSource, WorkStratum,
};
use symbiote_event_log::{EventCapacity, EventId};

use super::{
    BABL_SIGNAL_LOG_FILE_NAME, BablSignalLogError, EventLogSoftLimitObserver,
    FALLBACK_COMMIT_OID_HEX, InMemorySignalLogStore, RUN_PLAN_TELEMETRY_PRODUCER_ID,
    SOFT_LIMIT_PRODUCER_ID, SignalLogStore as _, allocate_next_signal_id, build_signal_subgraph,
    build_soft_limit_signal_event, resolve_commit_oid, soft_limit_subgraph,
    soft_limit_subgraph_spec,
};
use crate::domain::LogTailHealth;
use crate::soft_limit::{BoundedResourceKind, SoftLimitCrossing, SoftLimitObserver};

#[cfg(feature = "serde")]
use std::fs::{self, TryLockError};
#[cfg(feature = "serde")]
use std::io;
#[cfg(feature = "serde")]
use std::path::Path;
#[cfg(feature = "serde")]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(feature = "serde")]
use super::{
    BablSignalLogRecord, FileSignalLogStore, append_bytes_and_sync, decode_babl_signal_log,
    decode_babl_signal_log_with_limits, decode_babl_signal_record, encode_babl_signal_record,
    ensure_signal_parent_dir, map_signal_try_lock_error, sync_signal_file, truncate_signal_tail,
};

#[cfg(feature = "serde")]
static UNIT_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "serde")]
fn fresh_temp_dir(label: &str) -> std::path::PathBuf {
    let n = UNIT_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir()
        .join(format!("symbiote-babl-signal-unit-{label}-{}-{n}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    dir
}

mod subgraph_and_commit_oid {
    use super::*;

    #[test]
    fn resolves_valid_or_fallback_commit_oid_and_maps_every_soft_limit_resource() {
        assert_eq!(BABL_SIGNAL_LOG_FILE_NAME, "babl_signals.jsonl");
        assert_eq!(SOFT_LIMIT_PRODUCER_ID, 10);
        assert_eq!(RUN_PLAN_TELEMETRY_PRODUCER_ID, 11);

        let explicit_hex = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            resolve_commit_oid(Some(explicit_hex)).as_ref().map(GitOid::as_str),
            Some(explicit_hex)
        );
        assert_eq!(
            resolve_commit_oid(Some("not-a-valid-oid")).as_ref().map(GitOid::as_str),
            Some(FALLBACK_COMMIT_OID_HEX)
        );
        assert_eq!(
            resolve_commit_oid(None).as_ref().map(GitOid::as_str),
            Some(FALLBACK_COMMIT_OID_HEX)
        );

        let (bad_crates, bad_tags) = build_signal_subgraph(
            &["-bad", "symbiote-runtime", "symbiote-runtime"],
            &["bad", "@BABL-09", "@BABL-09"],
        );
        assert!(bad_crates.is_empty());
        assert!(bad_tags.is_empty());

        for &resource in BoundedResourceKind::members() {
            let (raw_crates, raw_tags) = soft_limit_subgraph_spec(resource);
            assert_ne!(raw_crates.len(), 0);
            assert_ne!(raw_tags.len(), 0);
            let (crates, tags) = soft_limit_subgraph(resource);
            assert_eq!(crates.len(), raw_crates.len());
            assert_eq!(tags.len(), raw_tags.len());
            let Some(oid) = resolve_commit_oid(None) else {
                assert!(resolve_commit_oid(None).is_some());
                return;
            };
            let Some(crossing) =
                SoftLimitCrossing::check(resource, resource.expected_worst_case() + 1)
            else {
                assert!(
                    SoftLimitCrossing::check(resource, resource.expected_worst_case() + 1)
                        .is_some()
                );
                return;
            };
            let event = build_soft_limit_signal_event(crossing, oid, CausalParents::empty());
            assert!(event.is_some());
            if let Some(ev) = event {
                assert_eq!(ev.format_version(), BablFormatVersion::V1);
                assert_eq!(ev.source(), SignalSource::SoftLimit);
                assert_eq!(ev.stratum(), WorkStratum::L2);
                assert_eq!(ev.status(), ClaimStatus::Observed);
                assert_eq!(ev.affected_crates(), &crates);
                assert_eq!(ev.linked_tags(), &tags);
            }
        }
    }
}

mod in_memory_signal_log_store {
    use super::*;

    #[test]
    fn enforces_monotonic_sequencing_capacity_and_with_log_head_derivation() {
        assert!(matches!(
            allocate_next_signal_id(0, 1, 0),
            Err(BablSignalLogError::CausalAdmission { line: 1, .. })
        ));
        assert!(allocate_next_signal_id(0, 1, SOFT_LIMIT_PRODUCER_ID).is_ok());

        let mut store = InMemorySignalLogStore::default();
        assert_eq!(store.tail_health(), LogTailHealth::Clean);
        assert_eq!(store.next_seq_for(SOFT_LIMIT_PRODUCER_ID), 1);
        assert_eq!(store.last_event_for(SOFT_LIMIT_PRODUCER_ID), None);

        let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
            assert!(resolve_commit_oid(None).is_some());
            return;
        };
        let Some(c1) = SoftLimitCrossing::check(BoundedResourceKind::AcceptedEvents, 32_769) else {
            assert!(
                SoftLimitCrossing::check(BoundedResourceKind::AcceptedEvents, 32_769).is_some()
            );
            return;
        };
        if let Some(ev1) = build_soft_limit_signal_event(c1, oid.clone(), CausalParents::empty()) {
            assert!(matches!(
                store.append_next(0, ev1.clone()),
                Err(BablSignalLogError::CausalAdmission { .. })
            ));
            let acc = store.append_next(SOFT_LIMIT_PRODUCER_ID, ev1);
            assert!(acc.is_ok());
            assert_eq!(store.next_seq_for(SOFT_LIMIT_PRODUCER_ID), 2);
            assert!(store.last_event_for(SOFT_LIMIT_PRODUCER_ID).is_some());

            // with_log reconstructs per-producer heads from an existing SignalLog.
            let rebuilt = InMemorySignalLogStore::with_log(store.signal_log().clone());
            assert_eq!(rebuilt.next_seq_for(SOFT_LIMIT_PRODUCER_ID), 2);
            assert_eq!(
                rebuilt.last_event_for(SOFT_LIMIT_PRODUCER_ID),
                store.last_event_for(SOFT_LIMIT_PRODUCER_ID)
            );
        }

        let mut cap = InMemorySignalLogStore::with_capacity(
            EventCapacity::const_new::<1>(),
            EventCapacity::const_new::<1>(),
        );
        if let Some(ev) = build_soft_limit_signal_event(c1, oid, CausalParents::empty()) {
            assert!(cap.append_next(SOFT_LIMIT_PRODUCER_ID, ev.clone()).is_ok());
            assert!(matches!(
                cap.append_next(SOFT_LIMIT_PRODUCER_ID, ev),
                Err(BablSignalLogError::CausalAdmission { .. })
            ));
        }
    }
}

mod event_log_soft_limit_observer {
    use super::*;

    #[test]
    fn records_in_memory_crossings_as_observed_causal_chain_and_preserves_queries() {
        let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
            assert!(resolve_commit_oid(None).is_some());
            return;
        };
        let mut observer = EventLogSoftLimitObserver::in_memory(oid.clone());
        assert!(observer.is_empty());
        assert_eq!(observer.len(), 0);
        assert_eq!(observer.get(BoundedResourceKind::AcceptedEvents), None);
        assert_eq!(observer.tail_health(), LogTailHealth::Clean);
        assert_eq!(observer.last_persist_error(), None);
        assert!(observer.signal_log().is_empty());

        for &resource in BoundedResourceKind::members() {
            if let Some(crossing) =
                SoftLimitCrossing::check(resource, resource.expected_worst_case() + 1)
            {
                observer.observe_soft_limit(crossing);
            }
        }
        assert!(!observer.is_empty());
        assert_eq!(observer.len(), BoundedResourceKind::members().len());
        assert_eq!(observer.crossings().len(), BoundedResourceKind::members().len());
        assert!(observer.get(BoundedResourceKind::AcceptedEvents).is_some());
        assert_eq!(observer.signal_log().len(), BoundedResourceKind::members().len());

        let rt_crate = CrateName::try_new("symbiote-runtime".to_owned());
        let babl_tag = RequirementTag::parse("@BABL-09");
        if let (Ok(krate), Ok(tag)) = (rt_crate, babl_tag) {
            assert_eq!(
                observer.signal_log().events_for_crate(&krate).count(),
                BoundedResourceKind::members().len()
            );
            assert_eq!(
                observer.signal_log().events_for_tag(&tag).count(),
                BoundedResourceKind::members().len()
            );
        }

        // Verify causal chaining advances depth strictly by 1 per observation.
        for (idx, accepted) in observer.signal_log().accepted().iter().enumerate() {
            assert_eq!(usize::from(accepted.depth().as_u16()), idx);
            assert_eq!(accepted.payload().status(), ClaimStatus::Observed);
            assert_eq!(accepted.payload().source(), SignalSource::SoftLimit);
        }

        // Small-capacity in-memory observer captures refusal in last_persist_error without panicking.
        let small =
            SignalLog::new(EventCapacity::const_new::<1>(), EventCapacity::const_new::<1>());
        let mut bounded_obs = EventLogSoftLimitObserver::in_memory_with_log(oid, small);
        if let (Some(c1), Some(c2)) = (
            SoftLimitCrossing::check(BoundedResourceKind::AcceptedEvents, 32_769),
            SoftLimitCrossing::check(BoundedResourceKind::TransitionOutputs, 33),
        ) {
            bounded_obs.observe_soft_limit(c1);
            bounded_obs.observe_soft_limit(c2);
        }
        assert_eq!(bounded_obs.signal_log().len(), 1);
        assert!(matches!(
            bounded_obs.last_persist_error(),
            Some(BablSignalLogError::CausalAdmission { .. })
        ));
    }
}

#[cfg(feature = "serde")]
mod durable_file_signal_log_store {
    use super::*;

    #[test]
    fn persists_replays_chains_locks_and_recovers_torn_tails() {
        let dir = fresh_temp_dir("durable");
        let log_path = dir.join(BABL_SIGNAL_LOG_FILE_NAME);
        let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
            assert!(resolve_commit_oid(None).is_some());
            return;
        };

        // Test parent-dir and lock error mapping helpers directly.
        assert!(ensure_signal_parent_dir(Path::new("")).is_ok());
        assert!(ensure_signal_parent_dir(Path::new("bare.jsonl")).is_ok());
        assert!(ensure_signal_parent_dir(&log_path).is_ok());
        assert_eq!(
            map_signal_try_lock_error(TryLockError::WouldBlock),
            BablSignalLogError::LockHeld
        );
        assert!(matches!(
            map_signal_try_lock_error(TryLockError::Error(io::Error::other("lock err"))),
            BablSignalLogError::Io { op: "lock", .. }
        ));

        // Open durable store, verify single-writer lock contention, record two crossings.
        let opened = FileSignalLogStore::open(&log_path);
        assert!(opened.is_ok());
        if let Ok(store) = opened {
            assert!(!store.is_poisoned());
            assert_eq!(store.tail_health(), LogTailHealth::Clean);
            // Concurrent second writer fails closed with LockHeld.
            assert_eq!(
                FileSignalLogStore::open(&log_path).err(),
                Some(BablSignalLogError::LockHeld)
            );

            let mut observer = EventLogSoftLimitObserver::from_store(Box::new(store), oid.clone());
            assert_eq!(observer.last_persist_error(), None);
            if let (Some(c1), Some(c2)) = (
                SoftLimitCrossing::check(BoundedResourceKind::AcceptedEvents, 32_769),
                SoftLimitCrossing::check(BoundedResourceKind::TransitionOutputs, 33),
            ) {
                observer.observe_soft_limit(c1);
                observer.observe_soft_limit(c2);
            }
            assert_eq!(observer.last_persist_error(), None);
            assert_eq!(observer.signal_log().len(), 2);
            let first = &observer.signal_log().accepted()[0];
            let rec = BablSignalLogRecord::from_accepted(first);
            assert_eq!(rec.format_version(), BablFormatVersion::V1);
            assert_eq!(rec.event_id(), first.id());
            assert_eq!(rec.depth(), first.depth());
            assert_eq!(rec.event(), first.payload());
            let encoded = encode_babl_signal_record(first);
            assert_eq!(decode_babl_signal_record(&encoded, 1), Ok(rec));
        }

        // Append an uncommitted torn trailing line (without '\n'); read-only ignores it,
        // and reopening truncates and syncs it before continuing cleanly.
        if let Ok(mut raw_bytes) = fs::read(&log_path) {
            raw_bytes.extend_from_slice(b"{\"format_version\":1,\"truncated");
            assert!(fs::write(&log_path, &raw_bytes).is_ok());
        }
        let ro_torn = FileSignalLogStore::load_readonly_with_health(&log_path);
        assert!(ro_torn.is_ok());
        if let Ok((log, health)) = ro_torn {
            assert_eq!(log.len(), 2);
            assert_eq!(health, LogTailHealth::TornTrailingLine);
        }

        let reopened = FileSignalLogStore::open(&log_path);
        assert!(reopened.is_ok());
        if let Ok(mut file_log) = reopened {
            assert_eq!(file_log.path(), log_path.as_path());
            assert_eq!(file_log.tail_health(), LogTailHealth::TornTrailingLine);
            assert_eq!(file_log.next_seq_for(SOFT_LIMIT_PRODUCER_ID), 3);
            assert!(file_log.last_event_for(SOFT_LIMIT_PRODUCER_ID).is_some());
            assert_eq!(file_log.next_seq_for(RUN_PLAN_TELEMETRY_PRODUCER_ID), 1);
            assert_eq!(file_log.last_event_for(RUN_PLAN_TELEMETRY_PRODUCER_ID), None);

            // Producer 0 fails closed in append_next.
            if let Some(c) = SoftLimitCrossing::check(BoundedResourceKind::StoredRefusalsOfJob, 17)
                && let Some(ev) =
                    build_soft_limit_signal_event(c, oid.clone(), CausalParents::empty())
            {
                assert!(matches!(
                    file_log.append_next(0, ev),
                    Err(BablSignalLogError::CausalAdmission { .. })
                ));
            }

            let mut obs2 = EventLogSoftLimitObserver::from_store(Box::new(file_log), oid);
            if let Some(c3) = SoftLimitCrossing::check(BoundedResourceKind::StoredRefusalsOfJob, 17)
            {
                obs2.observe_soft_limit(c3);
            }
            assert_eq!(obs2.signal_log().len(), 3);
            assert_eq!(obs2.signal_log().accepted()[2].depth().as_u16(), 2);
        }

        // Read-only replay after clean reopen + append shows Clean tail health and 3 events.
        let readonly = FileSignalLogStore::load_readonly(&log_path);
        assert!(readonly.is_ok());
        if let Ok(log) = readonly {
            assert_eq!(log.len(), 3);
        }
        let ro_clean = FileSignalLogStore::load_readonly_with_health(&log_path);
        assert!(matches!(ro_clean, Ok((_, LogTailHealth::Clean))));

        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn rejects_corrupt_oversized_capacity_and_io_errors_fail_closed() {
        let dir = fresh_temp_dir("errors");
        let log_path = dir.join(BABL_SIGNAL_LOG_FILE_NAME);
        let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
            assert!(resolve_commit_oid(None).is_some());
            return;
        };

        if let Ok(store) = FileSignalLogStore::open(&log_path) {
            let mut obs = EventLogSoftLimitObserver::from_store(Box::new(store), oid.clone());
            if let Some(c1) = SoftLimitCrossing::check(BoundedResourceKind::AcceptedEvents, 32_769)
            {
                obs.observe_soft_limit(c1);
            }
        }

        // Blank lines are ignored; over-length, invalid JSON, bad format_version, duplicate ID,
        // and tampered depth all fail closed.
        if let Ok(raw) = fs::read_to_string(&log_path) {
            let with_blank = format!("\n{raw}\n");
            assert!(decode_babl_signal_log(&with_blank).is_ok());

            assert!(matches!(
                decode_babl_signal_log_with_limits(
                    &raw,
                    16,
                    EventCapacity::MAX,
                    EventCapacity::MAX,
                ),
                Err(BablSignalLogError::LineTooLong { line: 1, max: 16 })
            ));

            let bad_ver = raw.replacen("\"format_version\":1", "\"format_version\":2", 1);
            assert!(matches!(
                decode_babl_signal_log(&bad_ver),
                Err(BablSignalLogError::InvalidLine { line: 1, .. })
            ));

            let bad_depth = raw.replacen("\"depth\":0", "\"depth\":9", 1);
            assert!(matches!(
                decode_babl_signal_log(&bad_depth),
                Err(BablSignalLogError::DepthMismatch { line: 1, recorded: 9, computed: 0 })
            ));

            let first_line = raw.lines().next().unwrap_or_default();
            let dup = format!("{first_line}\n{first_line}\n");
            assert!(matches!(
                decode_babl_signal_log(&dup),
                Err(BablSignalLogError::CausalAdmission { line: 2, .. })
            ));
        }

        // Capacity-1 durable observer captures persistence error in last_persist_error.
        let cap_path = dir.join("cap1.jsonl");
        let cap_log = FileSignalLogStore::open_with_capacity(
            &cap_path,
            EventCapacity::const_new::<1>(),
            EventCapacity::const_new::<1>(),
        );
        assert!(cap_log.is_ok());
        if let Ok(file_log) = cap_log {
            let mut obs = EventLogSoftLimitObserver::from_store(Box::new(file_log), oid);
            if let (Some(c1), Some(c2)) = (
                SoftLimitCrossing::check(BoundedResourceKind::AcceptedEvents, 32_769),
                SoftLimitCrossing::check(BoundedResourceKind::TransitionOutputs, 33),
            ) {
                obs.observe_soft_limit(c1);
                obs.observe_soft_limit(c2);
            }
            assert!(matches!(
                obs.last_persist_error(),
                Some(BablSignalLogError::CausalAdmission { .. })
            ));
        }

        // Corrupt JSONL file fails during FileSignalLogStore::open replay.
        let corrupt = dir.join("corrupt.jsonl");
        assert!(fs::write(&corrupt, "{not-valid-json\n").is_ok());
        assert!(matches!(
            FileSignalLogStore::open(&corrupt),
            Err(BablSignalLogError::InvalidLine { line: 1, .. })
        ));

        // Complete line containing invalid UTF-8 fails closed with InvalidLine.
        let non_utf8 = dir.join("non_utf8.jsonl");
        assert!(fs::write(&non_utf8, [0xff_u8, 0xfe_u8, b'\n']).is_ok());
        assert!(matches!(
            FileSignalLogStore::open(&non_utf8),
            Err(BablSignalLogError::InvalidLine { line: 1, .. })
        ));

        drop(fs::remove_dir_all(&dir));
    }

    struct FailReader;
    impl io::Read for FailReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("read err"))
        }
    }

    #[test]
    fn rejects_io_write_rollback_and_poisoned_store_fail_closed() {
        let dir = fresh_temp_dir("io_errors");
        assert!(fs::create_dir_all(&dir).is_ok());

        let regular_file = dir.join("blocker");
        assert!(fs::write(&regular_file, b"x").is_ok());
        assert!(matches!(
            FileSignalLogStore::open(regular_file.join("nested.jsonl")),
            Err(BablSignalLogError::Io { op: "create_dir_all", .. })
        ));
        assert!(matches!(
            FileSignalLogStore::open(&dir),
            Err(BablSignalLogError::Io { op: "open", .. })
        ));
        assert!(matches!(
            FileSignalLogStore::load_readonly(dir.join("missing.jsonl")),
            Err(BablSignalLogError::Io { op: "read", .. })
        ));
        if let Ok(mut ro_file) = fs::File::open(&regular_file) {
            assert!(matches!(
                append_bytes_and_sync(&mut ro_file, b"denied\n"),
                Err(BablSignalLogError::Io { op: "write", .. })
            ));
            assert!(matches!(
                truncate_signal_tail(&mut ro_file, 0),
                Err(BablSignalLogError::Io { op: "truncate", .. })
            ));
        }
        if let Ok(dev_dir) = fs::File::open(&dir) {
            drop(sync_signal_file(&dev_dir));
        }
        assert!(matches!(
            crate::babl_signal::map_sync_err(Err(io::Error::other("sync err"))),
            Err(BablSignalLogError::Io { op: "sync", .. })
        ));
        assert!(matches!(
            crate::babl_signal::decode_babl_signal_reader_with_limits(
                &mut FailReader,
                1024,
                EventCapacity::MAX,
                EventCapacity::MAX,
            ),
            Err(BablSignalLogError::Io { op: "read", .. })
        ));
        let ops_path = dir.join("ops_torn.jsonl");
        assert!(fs::write(&ops_path, b"{\"partial").is_ok());
        assert!(matches!(
            FileSignalLogStore::open_path_with_ops(
                &ops_path,
                EventCapacity::MAX,
                EventCapacity::MAX,
                &mut |_| Err(BablSignalLogError::Io { op: "sync", detail: "fail".to_owned() }),
                &mut truncate_signal_tail,
            ),
            Err(BablSignalLogError::Io { op: "sync", .. })
        ));
        assert!(matches!(
            FileSignalLogStore::open_path_with_ops(
                &ops_path,
                EventCapacity::MAX,
                EventCapacity::MAX,
                &mut sync_signal_file,
                &mut |_, _| Err(BablSignalLogError::Io {
                    op: "truncate",
                    detail: "fail".to_owned(),
                }),
            ),
            Err(BablSignalLogError::Io { op: "truncate", .. })
        ));
        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn rejects_write_rollback_and_poisoned_store_fail_closed() {
        let dir = fresh_temp_dir("io_rollback");
        let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
            assert!(resolve_commit_oid(None).is_some());
            return;
        };
        assert!(fs::create_dir_all(&dir).is_ok());
        let regular_file = dir.join("blocker");
        assert!(fs::write(&regular_file, b"x").is_ok());

        // Transient write failure on a writable handle rolls back cleanly without poisoning.
        if let Ok(mut flog) = FileSignalLogStore::open(dir.join("rollback.jsonl"))
            && let Some(c) = SoftLimitCrossing::check(BoundedResourceKind::AcceptedEvents, 32_769)
            && let Some(ev) = build_soft_limit_signal_event(c, oid.clone(), CausalParents::empty())
            && let Ok(id) = EventId::try_new(SOFT_LIMIT_PRODUCER_ID, 1)
        {
            let err = flog.append_event_by(id, ev.clone(), |_, _| {
                Err(BablSignalLogError::Io { op: "write", detail: "injected write err".to_owned() })
            });
            assert!(matches!(err, Err(BablSignalLogError::Io { op: "write", .. })));
            assert!(!flog.is_poisoned());
            assert!(flog.signal_log().is_empty());
            // Subsequent real append succeeds cleanly.
            assert!(flog.append_event(id, ev).is_ok());
            assert_eq!(flog.signal_log().len(), 1);
        }

        // Write failure plus rollback failure on a read-only handle poisons the store fail-closed.
        if let Ok(mut flog) = FileSignalLogStore::open(dir.join("ro_append.jsonl"))
            && let Ok(ro_handle) = fs::File::open(&regular_file)
            && let Some(c) = SoftLimitCrossing::check(BoundedResourceKind::AcceptedEvents, 32_769)
            && let Some(ev) = build_soft_limit_signal_event(c, oid, CausalParents::empty())
        {
            flog.replace_file(ro_handle);
            assert_eq!(
                flog.append_next(SOFT_LIMIT_PRODUCER_ID, ev.clone()),
                Err(BablSignalLogError::Poisoned)
            );
            assert!(flog.is_poisoned());
            assert_eq!(
                flog.append_next(SOFT_LIMIT_PRODUCER_ID, ev),
                Err(BablSignalLogError::Poisoned)
            );
        }

        drop(fs::remove_dir_all(&dir));
    }
}

mod allocate_next_signal_id {
    use super::*;

    #[test]
    fn allocates_valid_id_and_rejects_zero_producer_or_seq_fail_closed() {
        let id = allocate_next_signal_id(0, 1, 7);
        assert_eq!(id, EventId::try_new(7, 1).map_err(|_| BablSignalLogError::LockHeld));
        assert!(matches!(
            allocate_next_signal_id(3, 1, 0),
            Err(BablSignalLogError::CausalAdmission { line: 4, .. })
        ));
        assert!(matches!(
            allocate_next_signal_id(5, 0, 7),
            Err(BablSignalLogError::CausalAdmission { line: 6, .. })
        ));
    }
}
