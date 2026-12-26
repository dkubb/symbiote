use symbiote_babl::{
    CausalParents, ClaimStatus, CrateName, FormatVersion as BablFormatVersion, GitOid,
    RequirementTag, SignalLog, SignalSource, WorkStratum,
};
use symbiote_event_log::EventCapacity;

use super::{
    BABL_SIGNAL_LOG_FILE_NAME, EventLogSoftLimitObserver, FALLBACK_COMMIT_OID_HEX,
    RUN_PLAN_TELEMETRY_PRODUCER_ID, SOFT_LIMIT_PRODUCER_ID, build_signal_subgraph,
    build_soft_limit_signal_event, resolve_commit_oid, soft_limit_subgraph,
    soft_limit_subgraph_spec,
};
use crate::soft_limit::{BoundedResourceKind, SoftLimitCrossing, SoftLimitObserver};

#[cfg(feature = "serde")]
use std::fs;
#[cfg(feature = "serde")]
use std::path::Path;
#[cfg(feature = "serde")]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(feature = "serde")]
use super::{
    BablSignalLogError, BablSignalLogRecord, FileSignalLog, append_bytes_and_sync,
    decode_babl_signal_log, decode_babl_signal_log_with_limits, decode_babl_signal_record,
    encode_babl_signal_record, ensure_signal_parent_dir,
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

        // Small-capacity in-memory observer handles admission refusal without panicking.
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
    }
}

#[cfg(feature = "serde")]
mod durable_file_signal_log {
    use super::*;

    #[test]
    fn persists_replays_chains_and_rejects_corrupt_or_oversized_jsonl() {
        let dir = fresh_temp_dir("durable");
        let log_path = dir.join(BABL_SIGNAL_LOG_FILE_NAME);
        let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
            assert!(resolve_commit_oid(None).is_some());
            return;
        };

        // Test parent-dir helper edge cases directly.
        assert!(ensure_signal_parent_dir(Path::new("")).is_ok());
        assert!(ensure_signal_parent_dir(Path::new("bare.jsonl")).is_ok());
        assert!(ensure_signal_parent_dir(&log_path).is_ok());

        // Open durable observer, record two crossings, verify replay & reopen continuation.
        let opened = EventLogSoftLimitObserver::open(&log_path, oid.clone());
        assert!(opened.is_ok());
        if let Ok(mut observer) = opened {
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

        // Reopen existing log and append a 3rd crossing; sequence and causal depth continue cleanly.
        let reopened = FileSignalLog::open(&log_path);
        assert!(reopened.is_ok());
        if let Ok(mut file_log) = reopened {
            assert_eq!(file_log.path(), log_path.as_path());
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

            let mut obs2 = EventLogSoftLimitObserver::from_file_log(file_log, oid.clone());
            if let Some(c3) = SoftLimitCrossing::check(BoundedResourceKind::StoredRefusalsOfJob, 17)
            {
                obs2.observe_soft_limit(c3);
            }
            assert_eq!(obs2.signal_log().len(), 3);
            assert_eq!(obs2.signal_log().accepted()[2].depth().as_u16(), 2);
        }

        // Read-only replay matches persisted 3-event causal log.
        let readonly = FileSignalLog::load_readonly(&log_path);
        assert!(readonly.is_ok());
        if let Ok(log) = readonly {
            assert_eq!(log.len(), 3);
        }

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

        if let Ok(mut obs) = EventLogSoftLimitObserver::open(&log_path, oid.clone())
            && let Some(c1) = SoftLimitCrossing::check(BoundedResourceKind::AcceptedEvents, 32_769)
        {
            obs.observe_soft_limit(c1);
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
        let cap_log = FileSignalLog::open_with_capacity(
            &cap_path,
            EventCapacity::const_new::<1>(),
            EventCapacity::const_new::<1>(),
        );
        assert!(cap_log.is_ok());
        if let Ok(file_log) = cap_log {
            let mut obs = EventLogSoftLimitObserver::from_file_log(file_log, oid.clone());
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

        // Corrupt JSONL file fails during FileSignalLog::open replay.
        let corrupt = dir.join("corrupt.jsonl");
        assert!(fs::write(&corrupt, "{not-valid-json\n").is_ok());
        assert!(matches!(
            FileSignalLog::open(&corrupt),
            Err(BablSignalLogError::InvalidLine { line: 1, .. })
        ));

        drop(fs::remove_dir_all(&dir));
    }

    #[test]
    fn rejects_io_and_write_errors_fail_closed() {
        let dir = fresh_temp_dir("io_errors");
        let Some(oid) = resolve_commit_oid(Some("0123456789abcdef0123456789abcdef01234567")) else {
            assert!(resolve_commit_oid(None).is_some());
            return;
        };
        assert!(fs::create_dir_all(&dir).is_ok());

        // I/O failure paths: parent is a regular file, opening a directory, invalid UTF-8 file,
        // missing readonly file, and write failure inside FileSignalLog::append_event.
        let regular_file = dir.join("blocker");
        assert!(fs::write(&regular_file, b"x").is_ok());
        assert!(matches!(
            FileSignalLog::open(regular_file.join("nested.jsonl")),
            Err(BablSignalLogError::Io { op: "create_dir_all", .. })
        ));
        assert!(matches!(
            FileSignalLog::open(&dir),
            Err(BablSignalLogError::Io { op: "open", .. })
        ));
        let non_utf8 = dir.join("non_utf8.jsonl");
        assert!(fs::write(&non_utf8, [0xff_u8, 0xfe_u8]).is_ok());
        assert!(matches!(
            FileSignalLog::open(&non_utf8),
            Err(BablSignalLogError::Io { op: "read", .. })
        ));
        assert!(matches!(
            FileSignalLog::load_readonly(dir.join("missing.jsonl")),
            Err(BablSignalLogError::Io { op: "read", .. })
        ));
        if let Ok(mut ro_file) = fs::File::open(&regular_file) {
            assert!(matches!(
                append_bytes_and_sync(&mut ro_file, b"denied\n"),
                Err(BablSignalLogError::Io { op: "write", .. })
            ));
        }
        if let Ok(mut flog) = FileSignalLog::open(dir.join("ro_append.jsonl"))
            && let Ok(ro_handle) = fs::File::open(&regular_file)
            && let Some(c) = SoftLimitCrossing::check(BoundedResourceKind::AcceptedEvents, 32_769)
            && let Some(ev) = build_soft_limit_signal_event(c, oid, CausalParents::empty())
        {
            flog.replace_file(ro_handle);
            assert!(matches!(
                flog.append_next(SOFT_LIMIT_PRODUCER_ID, ev),
                Err(BablSignalLogError::Io { op: "write", .. })
            ));
        }

        drop(fs::remove_dir_all(&dir));
    }
}
