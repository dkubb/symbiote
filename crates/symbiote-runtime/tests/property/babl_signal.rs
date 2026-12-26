use proptest::prelude::*;
use symbiote_babl::{
    CausalParents, ClaimStatus, FormatVersion as BablFormatVersion, SignalLog, SignalSource,
    WorkStratum,
};
use symbiote_event_log::EventCapacity;

use super::{
    EventLogSoftLimitObserver, FALLBACK_COMMIT_OID_HEX, build_signal_subgraph,
    build_soft_limit_signal_event, resolve_commit_oid, soft_limit_subgraph,
    soft_limit_subgraph_spec,
};
use crate::soft_limit::{BoundedResourceKind, SoftLimitCrossing, SoftLimitObserver as _};

#[cfg(feature = "serde")]
use std::fs;
#[cfg(feature = "serde")]
use std::path::Path;
#[cfg(feature = "serde")]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(feature = "serde")]
use super::{
    BablSignalLogError, BablSignalLogRecord, FileSignalLog, RUN_PLAN_TELEMETRY_PRODUCER_ID,
    SOFT_LIMIT_PRODUCER_ID, append_bytes_and_sync, decode_babl_signal_log,
    decode_babl_signal_log_with_limits, decode_babl_signal_record, encode_babl_signal_record,
    ensure_signal_parent_dir,
};

#[cfg(feature = "serde")]
static PROP_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

mod babl_signal {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn soft_limit_observer_records_observed_subgraph_bound_events_for_every_resource(
            kind_idx in 0usize..7,
            delta in 1u32..=16,
            hex in "[0-9a-f]{40}",
            use_explicit in any::<bool>(),
        ) {
            let resource = BoundedResourceKind::members()[kind_idx];
            let candidate = if use_explicit { Some(hex.as_str()) } else { None };
            let resolved = resolve_commit_oid(candidate);
            prop_assert!(resolved.is_some());
            let Some(oid) = resolved else {
                return Err(TestCaseError::fail("resolved oid"));
            };
            if use_explicit {
                prop_assert_eq!(oid.as_str(), hex.as_str());
            } else {
                prop_assert_eq!(oid.as_str(), FALLBACK_COMMIT_OID_HEX);
            }

            let (raw_crates, raw_tags) = soft_limit_subgraph_spec(resource);
            let (crates, tags) = soft_limit_subgraph(resource);
            prop_assert_eq!(crates.len(), raw_crates.len());
            prop_assert_eq!(tags.len(), raw_tags.len());

            // Exercise invalid/duplicate filtering in build_signal_subgraph.
            let (empty_c, empty_t) = build_signal_subgraph(
                &["-invalid", "symbiote-runtime", "symbiote-runtime"],
                &["invalid", "@BABL-09", "@BABL-09"],
            );
            prop_assert!(empty_c.is_empty());
            prop_assert!(empty_t.is_empty());

            let soft = resource.expected_worst_case();
            let hard = resource.hard_ceiling();
            let obs_val = soft.saturating_add(delta.min(hard - soft));
            let Some(crossing) = SoftLimitCrossing::check(resource, obs_val) else {
                return Err(TestCaseError::fail("expected crossing"));
            };
            let Some(direct_ev) =
                build_soft_limit_signal_event(crossing, oid.clone(), CausalParents::empty())
            else {
                return Err(TestCaseError::fail("expected signal event"));
            };
            prop_assert_eq!(direct_ev.format_version(), BablFormatVersion::V1);
            prop_assert_eq!(direct_ev.source(), SignalSource::SoftLimit);
            prop_assert_eq!(direct_ev.stratum(), WorkStratum::L2);
            prop_assert_eq!(direct_ev.status(), ClaimStatus::Observed);

            let mut obs = EventLogSoftLimitObserver::in_memory(oid.clone());
            prop_assert!(obs.is_empty());
            prop_assert_eq!(obs.len(), 0);
            prop_assert_eq!(obs.get(resource), None);
            obs.observe_soft_limit(crossing);
            prop_assert!(!obs.is_empty());
            prop_assert_eq!(obs.len(), 1);
            prop_assert_eq!(obs.get(resource), Some(crossing));
            prop_assert_eq!(obs.crossings(), vec![crossing]);
            prop_assert_eq!(obs.signal_log().len(), 1);

            // Second observation advances causal depth to 1.
            obs.observe_soft_limit(crossing);
            prop_assert_eq!(obs.signal_log().len(), 2);
            prop_assert_eq!(obs.signal_log().accepted()[1].depth().as_u16(), 1);

            // Capacity-1 in-memory log stays bounded.
            let mut small = EventLogSoftLimitObserver::in_memory_with_log(
                oid,
                SignalLog::new(EventCapacity::const_new::<1>(), EventCapacity::const_new::<1>()),
            );
            small.observe_soft_limit(crossing);
            small.observe_soft_limit(crossing);
            prop_assert_eq!(small.signal_log().len(), 1);
        }

        #[cfg(feature = "serde")]
        #[test]
        fn durable_file_signal_log_persists_replays_and_fails_closed_on_tampering(
            kind_a in 0usize..7,
            kind_b in 0usize..7,
            hex in "[0-9a-f]{40}",
            bad_ver in 2u8..=10,
        ) {
            let n = PROP_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "symbiote-babl-signal-prop-{}-{n}",
                std::process::id()
            ));
            drop(fs::remove_dir_all(&dir));

            let res_a = BoundedResourceKind::members()[kind_a];
            let res_b = BoundedResourceKind::members()[kind_b];
            let Some(oid) = resolve_commit_oid(Some(&hex)) else {
                return Err(TestCaseError::fail("valid oid"));
            };
            let Some(c_a) = SoftLimitCrossing::check(res_a, res_a.expected_worst_case() + 1) else {
                return Err(TestCaseError::fail("crossing a"));
            };
            let Some(c_b) = SoftLimitCrossing::check(res_b, res_b.expected_worst_case() + 1) else {
                return Err(TestCaseError::fail("crossing b"));
            };

            let log_path = dir.join("babl_signals.jsonl");
            prop_assert!(ensure_signal_parent_dir(Path::new("")).is_ok());
            prop_assert!(ensure_signal_parent_dir(Path::new("bare.jsonl")).is_ok());

            let opened = EventLogSoftLimitObserver::open(&log_path, oid.clone());
            prop_assert!(opened.is_ok());
            if let Ok(mut obs) = opened {
                prop_assert_eq!(obs.last_persist_error(), None);
                obs.observe_soft_limit(c_a);
                obs.observe_soft_limit(c_b);
                prop_assert_eq!(obs.signal_log().len(), 2);
                let first = &obs.signal_log().accepted()[0];
                let rec = BablSignalLogRecord::from_accepted(first);
                prop_assert_eq!(rec.format_version(), BablFormatVersion::V1);
                prop_assert_eq!(rec.event_id(), first.id());
                prop_assert_eq!(rec.depth(), first.depth());
                prop_assert_eq!(rec.event(), first.payload());
                let enc = encode_babl_signal_record(first);
                prop_assert_eq!(decode_babl_signal_record(&enc, 1), Ok(rec));
            }

            // Reopen and verify continuation & error handling.
            let reopened = FileSignalLog::open(&log_path);
            prop_assert!(reopened.is_ok());
            if let Ok(mut flog) = reopened {
                prop_assert_eq!(flog.path(), log_path.as_path());
                prop_assert_eq!(flog.next_seq_for(SOFT_LIMIT_PRODUCER_ID), 3);
                prop_assert!(flog.last_event_for(SOFT_LIMIT_PRODUCER_ID).is_some());
                prop_assert_eq!(flog.next_seq_for(RUN_PLAN_TELEMETRY_PRODUCER_ID), 1);
                prop_assert_eq!(flog.last_event_for(RUN_PLAN_TELEMETRY_PRODUCER_ID), None);
                if let Some(ev) =
                    build_soft_limit_signal_event(c_a, oid.clone(), CausalParents::empty())
                {
                    let bad_prod = matches!(
                        flog.append_next(0, ev),
                        Err(BablSignalLogError::CausalAdmission { .. })
                    );
                    prop_assert!(bad_prod);
                }
            }

            let ro = FileSignalLog::load_readonly(&log_path);
            prop_assert!(ro.is_ok());
            if let Ok(log) = ro {
                prop_assert_eq!(log.len(), 2);
            }

            // Tamper checks: blank line, line too long, bad version, depth mismatch, duplicate ID.
            if let Ok(raw) = fs::read_to_string(&log_path) {
                let with_blank = format!("\n{raw}\n");
                prop_assert!(decode_babl_signal_log(&with_blank).is_ok());
                let too_long = matches!(
                    decode_babl_signal_log_with_limits(
                        &raw,
                        8,
                        EventCapacity::MAX,
                        EventCapacity::MAX,
                    ),
                    Err(BablSignalLogError::LineTooLong { line: 1, max: 8 })
                );
                prop_assert!(too_long);
                let tampered_ver = raw.replacen(
                    "\"format_version\":1",
                    &format!("\"format_version\":{bad_ver}"),
                    1,
                );
                let bad_ver_err = matches!(
                    decode_babl_signal_log(&tampered_ver),
                    Err(BablSignalLogError::InvalidLine { line: 1, .. })
                );
                prop_assert!(bad_ver_err);
                let tampered_depth = raw.replacen("\"depth\":0", "\"depth\":5", 1);
                let bad_depth_err = matches!(
                    decode_babl_signal_log(&tampered_depth),
                    Err(BablSignalLogError::DepthMismatch { line: 1, recorded: 5, computed: 0 })
                );
                prop_assert!(bad_depth_err);
                let first_line = raw.lines().next().unwrap_or_default();
                let dup = format!("{first_line}\n{first_line}\n");
                let dup_err = matches!(
                    decode_babl_signal_log(&dup),
                    Err(BablSignalLogError::CausalAdmission { line: 2, .. })
                );
                prop_assert!(dup_err);
            }

            // Durable capacity-1 error capture.
            let cap_path = dir.join("cap1.jsonl");
            if let Ok(flog) = FileSignalLog::open_with_capacity(
                &cap_path,
                EventCapacity::const_new::<1>(),
                EventCapacity::const_new::<1>(),
            ) {
                let mut obs = EventLogSoftLimitObserver::from_file_log(flog, oid.clone());
                obs.observe_soft_limit(c_a);
                obs.observe_soft_limit(c_b);
                let cap_err = matches!(
                    obs.last_persist_error(),
                    Some(BablSignalLogError::CausalAdmission { .. })
                );
                prop_assert!(cap_err);
            }

            // Corrupt JSONL file fails during FileSignalLog::open replay.
            let corrupt_path = dir.join("corrupt.jsonl");
            let wrote_corrupt = fs::write(&corrupt_path, "{bad-json\n").is_ok();
            prop_assert!(wrote_corrupt);
            let corrupt_err = matches!(
                FileSignalLog::open(&corrupt_path),
                Err(BablSignalLogError::InvalidLine { line: 1, .. })
            );
            prop_assert!(corrupt_err);

            // I/O errors: blocker file parent, directory open, invalid UTF-8, missing file, read-only write.
            let blocker = dir.join("blocker");
            prop_assert!(fs::write(&blocker, b"x").is_ok());
            let dir_err = matches!(
                FileSignalLog::open(blocker.join("child.jsonl")),
                Err(BablSignalLogError::Io { op: "create_dir_all", .. })
            );
            prop_assert!(dir_err);
            let open_err = matches!(
                FileSignalLog::open(&dir),
                Err(BablSignalLogError::Io { op: "open", .. })
            );
            prop_assert!(open_err);
            let bad_utf8 = dir.join("bad_utf8.jsonl");
            prop_assert!(fs::write(&bad_utf8, [0xff_u8, 0xfe_u8]).is_ok());
            let read_err = matches!(
                FileSignalLog::open(&bad_utf8),
                Err(BablSignalLogError::Io { op: "read", .. })
            );
            prop_assert!(read_err);
            let absent_err = matches!(
                FileSignalLog::load_readonly(dir.join("absent.jsonl")),
                Err(BablSignalLogError::Io { op: "read", .. })
            );
            prop_assert!(absent_err);
            if let Ok(mut ro_file) = fs::File::open(&blocker) {
                let write_err = matches!(
                    append_bytes_and_sync(&mut ro_file, b"x\n"),
                    Err(BablSignalLogError::Io { op: "write", .. })
                );
                prop_assert!(write_err);
            }
            if let Ok(mut flog) = FileSignalLog::open(dir.join("ro_append.jsonl"))
                && let Ok(ro_handle) = fs::File::open(&blocker)
                && let Some(ev) = build_soft_limit_signal_event(c_a, oid, CausalParents::empty())
            {
                flog.replace_file(ro_handle);
                let append_io_err = matches!(
                    flog.append_next(SOFT_LIMIT_PRODUCER_ID, ev),
                    Err(BablSignalLogError::Io { op: "write", .. })
                );
                prop_assert!(append_io_err);
            }

            drop(fs::remove_dir_all(&dir));
        }
    }
}
