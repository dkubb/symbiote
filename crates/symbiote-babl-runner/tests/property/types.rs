use core::num::{NonZeroU16, NonZeroU32};
use core::str::FromStr as _;
use std::fs::{self, OpenOptions};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;
use symbiote_babl_runner::{
    LockedAppendOps, LockedAppendOutcome, LockedAppendResult, LockedAppendSettlement,
    LockedTailRepairOps, OutputFormat, PlanPath, PollIntervalMs, RunnerError, SeedCount,
    append_locked_file, append_locked_file_with_io, committed_jsonl_prefix_len,
    committed_jsonl_prefix_utf8, load_and_repair_locked_jsonl, lock_exclusive_file,
    lock_signal_log_file, map_signal_log_lock_error, read_and_repair_locked_jsonl,
    read_and_repair_locked_jsonl_with_io, read_locked_jsonl_prefix, write_locked_bytes,
};
use symbiote_runtime::LogTailHealth;

static TYPES_PROP_TMP: AtomicU64 = AtomicU64::new(0);

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn shared_domains_and_exclusive_lock_enforce_bounds(
        poll_raw in 1u16..=60_000,
        seed_raw in 1u32..=100_000,
    ) {
        prop_assert_eq!(OutputFormat::from_str("text"), Ok(OutputFormat::Text));
        prop_assert_eq!(OutputFormat::from_str("json"), Ok(OutputFormat::Json));
        for &member in LockedAppendOutcome::members() {
            prop_assert_eq!(LockedAppendOutcome::from_str(member.as_str()), Ok(member));
        }
        prop_assert!(LockedAppendOutcome::from_str("unknown").is_err());
        prop_assert!(PlanPath::try_new("plan.yaml".to_owned()).is_ok());

        if let Some(nz) = NonZeroU16::new(poll_raw)
            && let Ok(p) = PollIntervalMs::try_new(nz)
        {
            prop_assert_eq!(p.as_u16(), poll_raw);
            prop_assert_eq!(p.as_u64(), u64::from(poll_raw));
            prop_assert_eq!(PollIntervalMs::from_str(&poll_raw.to_string()).ok(), Some(p));
            prop_assert!(PollIntervalMs::from_str("0").is_err());
        }
        if let Some(nz) = NonZeroU32::new(seed_raw)
            && let Ok(s) = SeedCount::try_new(nz)
        {
            prop_assert_eq!(s.as_u32(), seed_raw);
            prop_assert_eq!(s.as_u64(), u64::from(seed_raw));
            prop_assert_eq!(SeedCount::from_str(&seed_raw.to_string()).ok(), Some(s));
            prop_assert!(SeedCount::from_str("0").is_err());
        }

        let n = TYPES_PROP_TMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-babl-runner-types-prop-{}-{n}.lock", std::process::id()));
        if let (Ok(first), Ok(second), Ok(third)) = (
            OpenOptions::new().create(true).read(true).append(true).open(&path),
            OpenOptions::new().create(true).read(true).append(true).open(&path),
            OpenOptions::new().create(true).read(true).append(true).open(&path),
        ) {
            let g1 = lock_exclusive_file(first, "lock prop");
            prop_assert!(g1.is_ok());
            if let Ok(mut guard) = g1 {
                prop_assert!(guard.file().metadata().is_ok());
                prop_assert!(guard.file_mut().metadata().is_ok());
                let contended = matches!(
                    lock_exclusive_file(second, "lock prop"),
                    Err(RunnerError::Io { operation: "lock prop", .. })
                );
                prop_assert!(contended);
                drop(guard);
            }
            prop_assert!(lock_exclusive_file(third, "lock prop").is_ok());
        }
        drop(fs::remove_file(&path));
    }
}

mod lock_exclusive_file {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn rejects_concurrent_lock_and_allows_reacquire_after_drop(tag in 1u16..1000) {
            let n = TYPES_PROP_TMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "symbiote-babl-runner-lock-prop-{}-{tag}-{n}.lock",
                std::process::id()
            ));
            if let (Ok(f1), Ok(f2), Ok(f3)) = (
                OpenOptions::new().create(true).read(true).append(true).open(&path),
                OpenOptions::new().create(true).read(true).append(true).open(&path),
                OpenOptions::new().create(true).read(true).append(true).open(&path),
            ) {
                let g1 = symbiote_babl_runner::lock_exclusive_file(f1, "prop-rti-lock");
                prop_assert!(g1.is_ok());
                if let Ok(mut guard) = g1 {
                    prop_assert!(guard.file().metadata().is_ok());
                    prop_assert!(guard.file_mut().metadata().is_ok());
                    let contended = matches!(
                        symbiote_babl_runner::lock_exclusive_file(f2, "prop-rti-lock"),
                        Err(RunnerError::Io { operation: "prop-rti-lock", ref detail })
                            if !detail.is_empty()
                    );
                    prop_assert!(contended);
                    drop(guard);
                }
                prop_assert!(
                    symbiote_babl_runner::lock_exclusive_file(f3, "prop-rti-lock").is_ok()
                );
            }
            drop(fs::remove_file(&path));
        }
    }
}

mod locked_append_result {
    use super::*;

    mod outcome {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn projects_each_result_variant_to_closed_outcome(kind in 0u8..3) {
                match kind {
                    0 => prop_assert_eq!(
                        LockedAppendResult::Committed.outcome(),
                        LockedAppendOutcome::Committed
                    ),
                    1 => prop_assert_eq!(
                        LockedAppendResult::RolledBack(RunnerError::Io {
                            operation: "sync",
                            detail: "x".to_owned(),
                        })
                        .outcome(),
                        LockedAppendOutcome::RolledBack
                    ),
                    _ => prop_assert_eq!(
                        LockedAppendResult::RollbackFailed(RunnerError::Io {
                            operation: "rollback",
                            detail: "y".to_owned(),
                        })
                        .outcome(),
                        LockedAppendOutcome::RollbackFailed
                    ),
                }
            }
        }
    }

    mod settle_cursor {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(24))]

            #[test]
            fn mutates_cursor_only_when_committed(
                prior in 0u64..10_000,
                delta in 1u64..50,
                kind in 0u8..3,
            ) {
                let candidate = prior + delta;
                let mut seq = prior;
                match kind {
                    0 => {
                        let res = LockedAppendResult::Committed.settle_cursor(&mut seq, candidate);
                        prop_assert_eq!(
                            res,
                            Ok(LockedAppendSettlement {
                                outcome: LockedAppendOutcome::Committed,
                                next_seq: candidate,
                                file_matches_cursor: true,
                            })
                        );
                        prop_assert_eq!(seq, candidate);
                    }
                    1 => {
                        let err = RunnerError::Io { operation: "sync", detail: "rb".to_owned() };
                        prop_assert_eq!(
                            LockedAppendResult::RolledBack(err.clone())
                                .settle_cursor(&mut seq, candidate),
                            Err(err)
                        );
                        prop_assert_eq!(seq, prior);
                    }
                    _ => {
                        let err = RunnerError::Io { operation: "rollback", detail: "rf".to_owned() };
                        prop_assert_eq!(
                            LockedAppendResult::RollbackFailed(err.clone())
                                .settle_cursor(&mut seq, candidate),
                            Err(err)
                        );
                        prop_assert_eq!(seq, prior);
                    }
                }
            }
        }
    }

    mod into_result {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn returns_ok_only_for_committed(kind in 0u8..3) {
                match kind {
                    0 => prop_assert_eq!(LockedAppendResult::Committed.into_result(), Ok(())),
                    1 => {
                        let err = RunnerError::Io { operation: "sync", detail: "rb".to_owned() };
                        prop_assert_eq!(
                            LockedAppendResult::RolledBack(err.clone()).into_result(),
                            Err(err)
                        );
                    }
                    _ => {
                        let err = RunnerError::Io { operation: "rollback", detail: "rf".to_owned() };
                        prop_assert_eq!(
                            LockedAppendResult::RollbackFailed(err.clone()).into_result(),
                            Err(err)
                        );
                    }
                }
            }
        }
    }
}

mod write_locked_bytes {
    use std::io;

    use super::*;

    struct PropFailWriter;

    impl io::Write for PropFailWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("prop write fail"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn writes_bytes_or_maps_error(payload in "[a-z0-9]{1,24}") {
            let mut buf = Vec::new();
            prop_assert_eq!(write_locked_bytes(&mut buf, payload.as_bytes(), "prop op"), Ok(()));
            prop_assert_eq!(buf, payload.as_bytes());

            let mut fail = PropFailWriter;
            let mapped = matches!(
                write_locked_bytes(&mut fail, payload.as_bytes(), "prop op"),
                Err(RunnerError::Io { operation: "prop op", ref detail })
                    if detail.contains("prop write fail")
            );
            prop_assert!(mapped);
        }
    }
}

mod append_locked_file_with_io {
    use std::io::{self, Write as _};

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn exercises_every_commit_rollback_and_failure_branch(
            seed in "[a-z]{1,8}",
            payload in "[0-9]{1,8}",
            tag in 1u16..10_000,
        ) {
            let ops = LockedAppendOps {
                inspect: "prop inspect",
                sync: "prop sync",
                rollback: "prop rollback",
            };
            let n = TYPES_PROP_TMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "symbiote-babl-runner-append-io-prop-{}-{tag}-{n}.jsonl",
                std::process::id()
            ));
            let initial = format!("{seed}\n");
            if fs::write(&path, initial.as_bytes()).is_ok()
                && let Ok(mut file) = OpenOptions::new().read(true).append(true).open(&path)
            {
                let inspect_err = append_locked_file_with_io(
                    &mut file,
                    ops,
                    &mut |_| Err(io::Error::other("stat err")),
                    &mut |_| Ok(()),
                    &mut |_| Ok(()),
                    &mut |_, _| Ok(()),
                );
                let is_inspect_err = matches!(
                    inspect_err,
                    Err(RunnerError::Io { operation: "prop inspect", .. })
                );
                prop_assert!(is_inspect_err);

                let committed = append_locked_file_with_io(
                    &mut file,
                    ops,
                    &mut |f| f.metadata().map(|m| m.len()),
                    &mut |f| write_locked_bytes(f, format!("{payload}\n").as_bytes(), "prop write"),
                    &mut |_| Ok(()),
                    &mut std::fs::File::set_len,
                );
                prop_assert_eq!(committed, Ok(LockedAppendResult::Committed));
                let after_commit = format!("{initial}{payload}\n");
                prop_assert_eq!(fs::read_to_string(&path).ok(), Some(after_commit.clone()));

                let write_rb = append_locked_file_with_io(
                    &mut file,
                    ops,
                    &mut |f| f.metadata().map(|m| m.len()),
                    &mut |f| {
                        drop(f.write_all(b"partial"));
                        Err(RunnerError::Io { operation: "prop write", detail: "wfail".to_owned() })
                    },
                    &mut |_| Ok(()),
                    &mut std::fs::File::set_len,
                );
                let is_write_rb = matches!(
                    write_rb,
                    Ok(LockedAppendResult::RolledBack(RunnerError::Io {
                        operation: "prop write",
                        ..
                    }))
                );
                prop_assert!(is_write_rb);
                prop_assert_eq!(fs::read_to_string(&path).ok(), Some(after_commit.clone()));

                let mut sync_calls = 0usize;
                let sync_rb = append_locked_file_with_io(
                    &mut file,
                    ops,
                    &mut |f| f.metadata().map(|m| m.len()),
                    &mut |f| write_locked_bytes(f, b"unsynced\n", "prop write"),
                    &mut |_| {
                        sync_calls += 1;
                        if sync_calls == 1 { Err(io::Error::other("sfail")) } else { Ok(()) }
                    },
                    &mut std::fs::File::set_len,
                );
                let is_sync_rb = matches!(
                    sync_rb,
                    Ok(LockedAppendResult::RolledBack(RunnerError::Io {
                        operation: "prop sync",
                        ..
                    }))
                );
                prop_assert!(is_sync_rb);
                prop_assert_eq!(sync_calls, 2);
                prop_assert_eq!(fs::read_to_string(&path).ok(), Some(after_commit.clone()));

                let trunc_fail = append_locked_file_with_io(
                    &mut file,
                    ops,
                    &mut |f| f.metadata().map(|m| m.len()),
                    &mut |_| Err(RunnerError::Io { operation: "prop write", detail: "wf".to_owned() }),
                    &mut |_| Ok(()),
                    &mut |_, _| Err(io::Error::other("tfail")),
                );
                let is_trunc_fail = matches!(
                    trunc_fail,
                    Ok(LockedAppendResult::RollbackFailed(RunnerError::Io {
                        operation: "prop rollback",
                        ref detail,
                    })) if detail.contains("tfail")
                );
                prop_assert!(is_trunc_fail);

                let rb_sync_fail = append_locked_file_with_io(
                    &mut file,
                    ops,
                    &mut |f| f.metadata().map(|m| m.len()),
                    &mut |f| write_locked_bytes(f, b"x\n", "prop write"),
                    &mut |_| Err(io::Error::other("s2fail")),
                    &mut std::fs::File::set_len,
                );
                let is_rb_sync_fail = matches!(
                    rb_sync_fail,
                    Ok(LockedAppendResult::RollbackFailed(RunnerError::Io {
                        operation: "prop rollback",
                        ref detail,
                    })) if detail.contains("s2fail")
                );
                prop_assert!(is_rb_sync_fail);
            }
            drop(fs::remove_file(&path));
        }
    }
}

mod append_locked_file {
    use std::io;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn preserves_pre_append_bytes_across_commit_and_rollback(
            seed in "[a-z]{1,8}",
            payload in "[0-9]{1,8}",
            tag in 1u16..10_000,
        ) {
            let ops = LockedAppendOps {
                inspect: "inspect",
                sync: "sync",
                rollback: "rollback",
            };
            let n = TYPES_PROP_TMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "symbiote-babl-runner-append-file-prop-{}-{tag}-{n}.jsonl",
                std::process::id()
            ));
            let initial = format!("{seed}\n");
            if fs::write(&path, initial.as_bytes()).is_ok()
                && let Ok(mut file) = OpenOptions::new().read(true).append(true).open(&path)
            {
                let mut sync_calls = 0usize;
                let rb = append_locked_file(
                    &mut file,
                    ops,
                    &mut |f| write_locked_bytes(f, b"rolled_back\n", "write"),
                    &mut |_| {
                        sync_calls += 1;
                        if sync_calls == 1 { Err(io::Error::other("sfail")) } else { Ok(()) }
                    },
                );
                let is_rb = matches!(
                    rb,
                    Ok(LockedAppendResult::RolledBack(RunnerError::Io { operation: "sync", .. }))
                );
                prop_assert!(is_rb);
                prop_assert_eq!(fs::read_to_string(&path).ok(), Some(initial.clone()));

                let ok = append_locked_file(
                    &mut file,
                    ops,
                    &mut |f| write_locked_bytes(f, format!("{payload}\n").as_bytes(), "write"),
                    &mut |_| Ok(()),
                );
                prop_assert_eq!(ok, Ok(LockedAppendResult::Committed));
                prop_assert_eq!(fs::read_to_string(&path).ok(), Some(format!("{initial}{payload}\n")));
            }
            drop(fs::remove_file(&path));
        }
    }
}

mod exclusive_file_guard {
    use symbiote_babl_runner::ExclusiveFileGuard;

    use super::*;

    mod try_lock {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn rejects_contending_open_until_guard_drops(tag in "[a-z0-9]{1,8}") {
                let n = TYPES_PROP_TMP.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "symbiote-babl-runner-try-lock-prop-{}-{tag}-{n}.lock",
                    std::process::id()
                ));
                if let Ok(first) = OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(&path)
                    && let Ok(guard) = ExclusiveFileGuard::try_lock(first)
                {
                    if let Ok(second) = OpenOptions::new()
                        .create(true)
                        .read(true)
                        .write(true)
                        .truncate(false)
                        .open(&path)
                    {
                        let would_block = matches!(
                            ExclusiveFileGuard::try_lock(second),
                            Err(fs::TryLockError::WouldBlock)
                        );
                        prop_assert!(would_block);
                    }
                    drop(guard);
                    if let Ok(third) = OpenOptions::new()
                        .create(true)
                        .read(true)
                        .write(true)
                        .truncate(false)
                        .open(&path)
                    {
                        let reacquired = ExclusiveFileGuard::try_lock(third);
                        prop_assert!(reacquired.is_ok());
                        drop(reacquired);
                    }
                }
                drop(fs::remove_file(&path));
            }
        }
    }
}

mod committed_jsonl_prefix_len {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn returns_exact_last_newline_boundary(bytes in prop::collection::vec(any::<u8>(), 0..64)) {
            let out = committed_jsonl_prefix_len(&bytes);
            let expected = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
            prop_assert_eq!(out, expected);
            prop_assert!(out <= bytes.len());
            prop_assert!(out == 0 || bytes[out - 1] == b'\n');
            prop_assert!(!bytes[out..].contains(&b'\n'));
        }
    }
}

mod committed_jsonl_prefix_utf8 {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        #[test]
        fn preserves_valid_committed_prefix_ignores_torn_tail_and_rejects_bad_committed_utf8(
            lines in prop::collection::vec("[a-z0-9]{1,12}", 0..4),
            tail in prop::collection::vec(any::<u8>().prop_filter("no newline", |&b| b != b'\n'), 0..16),
        ) {
            let mut committed = String::new();
            for line in &lines {
                committed.push_str(line);
                committed.push('\n');
            }
            let mut bytes = committed.as_bytes().to_vec();
            bytes.extend_from_slice(&tail);
            let expected_health = if tail.is_empty() {
                LogTailHealth::Clean
            } else {
                LogTailHealth::TornTrailingLine
            };
            prop_assert_eq!(
                committed_jsonl_prefix_utf8(&bytes, "signal_log"),
                Ok((committed.as_str(), expected_health))
            );

            let mut invalid = committed.as_bytes().to_vec();
            invalid.extend_from_slice(b"\xff\xfe\n");
            let is_err = matches!(
                committed_jsonl_prefix_utf8(&invalid, "signal_log"),
                Err(RunnerError::InvalidConfig { field: "signal_log", ref detail })
                    if detail.contains("invalid UTF-8")
            );
            prop_assert!(is_err);
        }
    }
}

mod read_and_repair_locked_jsonl_with_io {
    use std::io;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn exercises_read_clean_torn_and_truncate_error_paths(
            prefix in "[a-z0-9]{1,8}",
            tail in "[a-z0-9]{1,8}",
            tag in 1u16..10_000,
        ) {
            let ops = LockedTailRepairOps { read: "prop read", truncate: "prop truncate" };
            let n = TYPES_PROP_TMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "symbiote-babl-runner-repair-io-prop-{}-{tag}-{n}.jsonl",
                std::process::id()
            ));
            let clean_bytes = format!("{prefix}\n").into_bytes();
            let mut torn_bytes = clean_bytes.clone();
            torn_bytes.extend_from_slice(tail.as_bytes());
            if fs::write(&path, &clean_bytes).is_ok()
                && let Ok(mut file) = OpenOptions::new().read(true).append(true).open(&path)
            {
                let read_err = read_and_repair_locked_jsonl_with_io(
                    &mut file,
                    ops,
                    &mut |_, _| Err(io::Error::other("prop read err")),
                    &mut |_, _| Ok(()),
                );
                let is_read_err = matches!(
                    read_err,
                    Err(RunnerError::Io { operation: "prop read", .. })
                );
                prop_assert!(is_read_err);

                let mut clean_trunc = false;
                let clean = read_and_repair_locked_jsonl_with_io(
                    &mut file,
                    ops,
                    &mut |_, buf| {
                        buf.extend_from_slice(&clean_bytes);
                        Ok(clean_bytes.len())
                    },
                    &mut |_, _| {
                        clean_trunc = true;
                        Ok(())
                    },
                );
                prop_assert_eq!(clean, Ok((clean_bytes.clone(), LogTailHealth::Clean)));
                prop_assert!(!clean_trunc);

                let trunc_err = read_and_repair_locked_jsonl_with_io(
                    &mut file,
                    ops,
                    &mut |_, buf| {
                        buf.extend_from_slice(&torn_bytes);
                        Ok(torn_bytes.len())
                    },
                    &mut |_, _| Err(io::Error::other("prop trunc err")),
                );
                let is_trunc_err = matches!(
                    trunc_err,
                    Err(RunnerError::Io { operation: "prop truncate", .. })
                );
                prop_assert!(is_trunc_err);

                let mut seen_len = None;
                let repaired = read_and_repair_locked_jsonl_with_io(
                    &mut file,
                    ops,
                    &mut |_, buf| {
                        buf.extend_from_slice(&torn_bytes);
                        Ok(torn_bytes.len())
                    },
                    &mut |_, len| {
                        seen_len = Some(len);
                        Ok(())
                    },
                );
                prop_assert_eq!(repaired, Ok((clean_bytes.clone(), LogTailHealth::TornTrailingLine)));
                prop_assert_eq!(seen_len, Some(clean_bytes.len() as u64));
            }
            drop(fs::remove_file(&path));
        }
    }
}

mod read_and_repair_locked_jsonl {
    use core::cell::Cell;
    use std::io;
    use std::rc::Rc;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn repairs_torn_tails_durably_on_disk_and_leaves_clean_files_unsynced(
            prefix in "[a-z0-9]{1,8}",
            tail in "[a-z0-9]{1,8}",
            tag in 1u16..10_000,
        ) {
            let ops = LockedTailRepairOps { read: "prop read", truncate: "prop truncate" };
            let n = TYPES_PROP_TMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "symbiote-babl-runner-repair-file-prop-{}-{tag}-{n}.jsonl",
                std::process::id()
            ));
            let clean_bytes = format!("{prefix}\n").into_bytes();
            let mut torn_bytes = clean_bytes.clone();
            torn_bytes.extend_from_slice(tail.as_bytes());

            if fs::write(&path, &clean_bytes).is_ok()
                && let Ok(mut clean_f) = OpenOptions::new().read(true).append(true).open(&path)
            {
                let syncs = Rc::new(Cell::new(0usize));
                let syncs_ref = Rc::clone(&syncs);
                let clean = symbiote_runtime::sync_probe::with_sync(
                    Rc::new(move |_| {
                        syncs_ref.set(syncs_ref.get() + 1);
                        Ok(())
                    }),
                    || read_and_repair_locked_jsonl(&mut clean_f, ops),
                );
                prop_assert_eq!(clean, Ok((clean_bytes.clone(), LogTailHealth::Clean)));
                prop_assert_eq!(syncs.get(), 0);
            }

            if let Ok(mut wo_f) = OpenOptions::new().write(true).open(&path) {
                let is_read_err = matches!(
                    read_and_repair_locked_jsonl(&mut wo_f, ops),
                    Err(RunnerError::Io { operation: "prop read", .. })
                );
                prop_assert!(is_read_err);
            }

            if fs::write(&path, &torn_bytes).is_ok()
                && let Ok(mut fail_f) = OpenOptions::new().read(true).append(true).open(&path)
            {
                let sync_fail = symbiote_runtime::sync_probe::with_sync(
                    Rc::new(|_| Err(io::Error::other("prop sync fail"))),
                    || read_and_repair_locked_jsonl(&mut fail_f, ops),
                );
                let is_trunc_err = matches!(
                    sync_fail,
                    Err(RunnerError::Io { operation: "prop truncate", .. })
                );
                prop_assert!(is_trunc_err);
            }

            if fs::write(&path, &torn_bytes).is_ok()
                && let Ok(mut torn_f) = OpenOptions::new().read(true).append(true).open(&path)
            {
                let syncs = Rc::new(Cell::new(0usize));
                let syncs_ref = Rc::clone(&syncs);
                let repaired = symbiote_runtime::sync_probe::with_sync(
                    Rc::new(move |_| {
                        syncs_ref.set(syncs_ref.get() + 1);
                        Ok(())
                    }),
                    || read_and_repair_locked_jsonl(&mut torn_f, ops),
                );
                prop_assert_eq!(repaired, Ok((clean_bytes.clone(), LogTailHealth::TornTrailingLine)));
                prop_assert_eq!(syncs.get(), 1);
                prop_assert_eq!(fs::read(&path).ok(), Some(clean_bytes));
            }
            drop(fs::remove_file(&path));
        }
    }
}

mod load_and_repair_locked_jsonl {
    use core::cell::Cell;
    use std::io;
    use std::rc::Rc;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn validates_committed_prefix_before_truncating_torn_tail(
            prefix in "[a-z0-9]{1,8}",
            tail in "[a-z0-9]{1,8}",
            tag in 1u16..10_000,
        ) {
            let ops = LockedTailRepairOps { read: "prop read", truncate: "prop truncate" };
            let n = TYPES_PROP_TMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "symbiote-babl-runner-load-repair-prop-{}-{tag}-{n}.jsonl",
                std::process::id()
            ));
            let clean_str = format!("{prefix}\n");
            let torn_str = format!("{clean_str}{tail}");

            if fs::write(&path, clean_str.as_bytes()).is_ok()
                && let Ok(mut wo) = OpenOptions::new().write(true).open(&path)
            {
                let is_read_err = matches!(
                    load_and_repair_locked_jsonl(&mut wo, "log", ops, &mut |s| Ok(s.to_owned())),
                    Err(RunnerError::Io { operation: "prop read", .. })
                );
                prop_assert!(is_read_err);
            }

            let mut bad_utf8 = b"\xff\xfe\n".to_vec();
            bad_utf8.extend_from_slice(tail.as_bytes());
            if fs::write(&path, &bad_utf8).is_ok()
                && let Ok(mut f) = OpenOptions::new().read(true).append(true).open(&path)
            {
                let is_utf8_err = matches!(
                    load_and_repair_locked_jsonl(&mut f, "log", ops, &mut |s| Ok(s.to_owned())),
                    Err(RunnerError::InvalidConfig { field: "log", .. })
                );
                prop_assert!(is_utf8_err);
                prop_assert_eq!(fs::read(&path).ok(), Some(bad_utf8));
            }

            if fs::write(&path, torn_str.as_bytes()).is_ok()
                && let Ok(mut f) = OpenOptions::new().read(true).append(true).open(&path)
            {
                let is_dec_err = matches!(
                    load_and_repair_locked_jsonl::<String>(&mut f, "log", ops, &mut |_| {
                        Err(RunnerError::InvalidConfig { field: "log", detail: "bad".to_owned() })
                    }),
                    Err(RunnerError::InvalidConfig { field: "log", .. })
                );
                prop_assert!(is_dec_err);
                prop_assert_eq!(fs::read_to_string(&path).ok(), Some(torn_str.clone()));
            }

            if fs::write(&path, clean_str.as_bytes()).is_ok()
                && let Ok(mut f) = OpenOptions::new().read(true).append(true).open(&path)
            {
                let syncs = Rc::new(Cell::new(0usize));
                let syncs_ref = Rc::clone(&syncs);
                let clean = symbiote_runtime::sync_probe::with_sync(
                    Rc::new(move |_| {
                        syncs_ref.set(syncs_ref.get() + 1);
                        Ok(())
                    }),
                    || load_and_repair_locked_jsonl(&mut f, "log", ops, &mut |s| Ok(s.to_owned())),
                );
                prop_assert_eq!(clean, Ok((clean_str.clone(), LogTailHealth::Clean)));
                prop_assert_eq!(syncs.get(), 0);
            }

            if fs::write(&path, torn_str.as_bytes()).is_ok()
                && let Ok(mut f) = OpenOptions::new().read(true).append(true).open(&path)
            {
                let sync_err = symbiote_runtime::sync_probe::with_sync(
                    Rc::new(|_| Err(io::Error::other("prop sync fail"))),
                    || load_and_repair_locked_jsonl(&mut f, "log", ops, &mut |s| Ok(s.to_owned())),
                );
                let is_trunc_err = matches!(
                    sync_err,
                    Err(RunnerError::Io { operation: "prop truncate", .. })
                );
                prop_assert!(is_trunc_err);
            }

            if fs::write(&path, torn_str.as_bytes()).is_ok()
                && let Ok(mut f) = OpenOptions::new().read(true).append(true).open(&path)
            {
                let syncs = Rc::new(Cell::new(0usize));
                let syncs_ref = Rc::clone(&syncs);
                let repaired = symbiote_runtime::sync_probe::with_sync(
                    Rc::new(move |_| {
                        syncs_ref.set(syncs_ref.get() + 1);
                        Ok(())
                    }),
                    || load_and_repair_locked_jsonl(&mut f, "log", ops, &mut |s| Ok(s.to_owned())),
                );
                prop_assert_eq!(repaired, Ok((clean_str.clone(), LogTailHealth::TornTrailingLine)));
                prop_assert_eq!(syncs.get(), 1);
                prop_assert_eq!(fs::read_to_string(&path).ok(), Some(clean_str));
            }
            drop(fs::remove_file(&path));
        }
    }
}

mod map_signal_log_lock_error {
    use std::io;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn maps_would_block_and_io_variants_deterministically(
            log_path in "/tmp/[a-z0-9_-]{1,16}\\.jsonl",
            detail in "[a-z0-9 _-]{1,20}",
        ) {
            prop_assert_eq!(
                map_signal_log_lock_error(&log_path, "prop lock", fs::TryLockError::WouldBlock),
                RunnerError::SignalLogLocked { signal_log: log_path.clone() }
            );
            let mapped = map_signal_log_lock_error(
                &log_path,
                "prop lock",
                fs::TryLockError::Error(io::Error::other(detail.clone())),
            );
            let is_io = matches!(
                mapped,
                RunnerError::Io { operation: "prop lock", detail: ref d } if d.contains(&detail)
            );
            prop_assert!(is_io);
        }
    }
}

mod lock_signal_log_file {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn returns_signal_log_locked_while_held_and_reacquires_after_drop(tag in 1u16..10_000) {
            let n = TYPES_PROP_TMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "symbiote-babl-runner-siglock-prop-{}-{tag}-{n}.jsonl",
                std::process::id()
            ));
            if let (Ok(f1), Ok(f2), Ok(f3)) = (
                OpenOptions::new().create(true).read(true).append(true).open(&path),
                OpenOptions::new().create(true).read(true).append(true).open(&path),
                OpenOptions::new().create(true).read(true).append(true).open(&path),
            ) {
                let g1 = lock_signal_log_file(f1, &path, "prop lock");
                prop_assert!(g1.is_ok());
                if let Ok(guard) = g1 {
                    let g2 = lock_signal_log_file(f2, &path, "prop lock");
                    prop_assert_eq!(
                        g2.err(),
                        Some(RunnerError::SignalLogLocked {
                            signal_log: path.display().to_string(),
                        })
                    );
                    drop(guard);
                }
                prop_assert!(lock_signal_log_file(f3, &path, "prop lock").is_ok());
            }
            drop(fs::remove_file(&path));
        }
    }
}

mod read_locked_jsonl_prefix {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn decodes_committed_prefix_without_mutating_file_and_reports_torn_offset(
            prefix in "[a-z0-9]{1,12}",
            tail in "[a-z0-9]{1,12}",
            tag in 1u16..10_000,
        ) {
            let n = TYPES_PROP_TMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "symbiote-babl-runner-read-prefix-prop-{}-{tag}-{n}.jsonl",
                std::process::id()
            ));
            let clean_str = format!("{prefix}\n");
            let torn_str = format!("{clean_str}{tail}");

            if fs::write(&path, clean_str.as_bytes()).is_ok()
                && let Ok(mut wo) = OpenOptions::new().write(true).open(&path)
            {
                let is_read_err = matches!(
                    read_locked_jsonl_prefix(&mut wo, "log", "prop read", &mut |s| Ok(s.to_owned())),
                    Err(RunnerError::Io { operation: "prop read", .. })
                );
                prop_assert!(is_read_err);
            }

            let mut bad_utf8 = b"\xff\xfe\n".to_vec();
            bad_utf8.extend_from_slice(tail.as_bytes());
            if fs::write(&path, &bad_utf8).is_ok()
                && let Ok(mut f) = OpenOptions::new().read(true).append(true).open(&path)
            {
                let is_utf8_err = matches!(
                    read_locked_jsonl_prefix(&mut f, "log", "prop read", &mut |s| Ok(s.to_owned())),
                    Err(RunnerError::InvalidConfig { field: "log", .. })
                );
                prop_assert!(is_utf8_err);
                prop_assert_eq!(fs::read(&path).ok(), Some(bad_utf8));
            }

            if fs::write(&path, torn_str.as_bytes()).is_ok()
                && let Ok(mut f) = OpenOptions::new().read(true).append(true).open(&path)
            {
                let is_dec_err = matches!(
                    read_locked_jsonl_prefix::<String>(&mut f, "log", "prop read", &mut |_| {
                        Err(RunnerError::InvalidConfig { field: "log", detail: "bad".to_owned() })
                    }),
                    Err(RunnerError::InvalidConfig { field: "log", .. })
                );
                prop_assert!(is_dec_err);
                prop_assert_eq!(fs::read_to_string(&path).ok(), Some(torn_str.clone()));
            }

            if fs::write(&path, clean_str.as_bytes()).is_ok()
                && let Ok(mut f) = OpenOptions::new().read(true).append(true).open(&path)
            {
                let res = read_locked_jsonl_prefix(&mut f, "log", "prop read", &mut |s| {
                    Ok(s.to_owned())
                });
                prop_assert_eq!(res, Ok((clean_str.clone(), None)));
            }

            if fs::write(&path, torn_str.as_bytes()).is_ok()
                && let Ok(mut f) = OpenOptions::new().read(true).append(true).open(&path)
            {
                let res = read_locked_jsonl_prefix(&mut f, "log", "prop read", &mut |s| {
                    Ok(s.to_owned())
                });
                prop_assert_eq!(res, Ok((clean_str.clone(), Some(clean_str.len() as u64))));
                prop_assert_eq!(fs::read_to_string(&path).ok(), Some(torn_str));
            }
            drop(fs::remove_file(&path));
        }
    }
}
