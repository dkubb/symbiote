use core::num::{NonZeroU16, NonZeroU32};
use core::str::FromStr as _;
use std::fs::{self, OpenOptions};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;
use symbiote_babl_runner::{
    LockedAppendOps, LockedAppendOutcome, LockedAppendResult, LockedAppendSettlement, OutputFormat,
    PlanPath, PollIntervalMs, RunnerError, SeedCount, append_locked_file,
    append_locked_file_with_io, lock_exclusive_file, write_locked_bytes,
};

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
        }
        if let Some(nz) = NonZeroU32::new(seed_raw)
            && let Ok(s) = SeedCount::try_new(nz)
        {
            prop_assert_eq!(s.as_u32(), seed_raw);
            prop_assert_eq!(s.as_u64(), u64::from(seed_raw));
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
