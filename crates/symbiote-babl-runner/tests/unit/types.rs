use core::num::{NonZeroU16, NonZeroU32};
use core::str::FromStr as _;
use std::fs::{self, OpenOptions};
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_babl_runner::{
    LockedAppendOps, LockedAppendOutcome, LockedAppendResult, LockedAppendSettlement, OutputFormat,
    PlanPath, PollIntervalMs, RunnerError, SeedCount, append_locked_file,
    append_locked_file_with_io, lock_exclusive_file, write_locked_bytes,
};

static TYPES_UNIT_TMP: AtomicU64 = AtomicU64::new(0);

#[test]
fn validates_shared_domains_and_exclusive_file_locking() {
    assert_eq!(OutputFormat::from_str("text"), Ok(OutputFormat::Text));
    assert_eq!(OutputFormat::from_str("json"), Ok(OutputFormat::Json));
    assert!(OutputFormat::from_str("yaml").is_err());

    for &member in LockedAppendOutcome::members() {
        assert_eq!(LockedAppendOutcome::from_str(member.as_str()), Ok(member));
    }
    assert!(LockedAppendOutcome::from_str("unknown").is_err());

    assert!(PlanPath::try_new("plan.yaml".to_owned()).is_ok());
    assert!(PlanPath::try_new("   ".to_owned()).is_err());

    let poll = NonZeroU16::new(50).and_then(|n| PollIntervalMs::try_new(n).ok());
    assert_eq!(poll.map(PollIntervalMs::as_u16), Some(50));
    assert_eq!(poll.map(PollIntervalMs::as_u64), Some(50));
    assert!(NonZeroU16::new(60_001).is_some_and(|n| PollIntervalMs::try_new(n).is_err()));

    let seeds = NonZeroU32::new(25).and_then(|n| SeedCount::try_new(n).ok());
    assert_eq!(seeds.map(SeedCount::as_u32), Some(25));
    assert_eq!(seeds.map(SeedCount::as_u64), Some(25));
    assert!(NonZeroU32::new(100_001).is_some_and(|n| SeedCount::try_new(n).is_err()));

    let n = TYPES_UNIT_TMP.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir()
        .join(format!("symbiote-babl-runner-types-unit-{}-{n}.lock", std::process::id()));
    if let (Ok(first), Ok(second), Ok(third)) = (
        OpenOptions::new().create(true).read(true).append(true).open(&path),
        OpenOptions::new().read(true).append(true).open(&path),
        OpenOptions::new().read(true).append(true).open(&path),
    ) {
        let g1 = lock_exclusive_file(first, "lock test");
        assert!(g1.is_ok());
        if let Ok(mut guard) = g1 {
            assert!(guard.file().metadata().is_ok());
            assert!(guard.file_mut().metadata().is_ok());
            assert!(matches!(
                lock_exclusive_file(second, "lock test"),
                Err(RunnerError::Io { operation: "lock test", .. })
            ));
            drop(guard);
        }
        assert!(lock_exclusive_file(third, "lock test").is_ok());
    }
    drop(fs::remove_file(&path));
}

mod lock_exclusive_file {
    use super::*;

    #[test]
    fn enforces_single_writer_exclusion_and_releases_lock_on_drop() {
        let n = TYPES_UNIT_TMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-babl-runner-lock-unit-{}-{n}.lock", std::process::id()));
        if let (Ok(f1), Ok(f2), Ok(f3)) = (
            OpenOptions::new().create(true).read(true).append(true).open(&path),
            OpenOptions::new().read(true).append(true).open(&path),
            OpenOptions::new().read(true).append(true).open(&path),
        ) {
            let g1 = symbiote_babl_runner::lock_exclusive_file(f1, "rti-lock");
            assert!(g1.is_ok());
            if let Ok(mut guard) = g1 {
                assert!(guard.file().metadata().is_ok());
                assert!(guard.file_mut().metadata().is_ok());
                let contended = symbiote_babl_runner::lock_exclusive_file(f2, "rti-lock");
                assert!(matches!(
                    contended,
                    Err(RunnerError::Io { operation: "rti-lock", ref detail }) if !detail.is_empty()
                ));
                drop(guard);
            }
            assert!(symbiote_babl_runner::lock_exclusive_file(f3, "rti-lock").is_ok());
        }
        drop(fs::remove_file(&path));
    }
}

mod locked_append_result {
    use super::*;

    mod outcome {
        use super::*;

        #[test]
        fn maps_each_variant_to_its_closed_outcome() {
            assert_eq!(LockedAppendResult::Committed.outcome(), LockedAppendOutcome::Committed);
            assert_eq!(
                LockedAppendResult::RolledBack(RunnerError::Io {
                    operation: "sync",
                    detail: "e".to_owned(),
                })
                .outcome(),
                LockedAppendOutcome::RolledBack
            );
            assert_eq!(
                LockedAppendResult::RollbackFailed(RunnerError::Io {
                    operation: "rollback",
                    detail: "e".to_owned(),
                })
                .outcome(),
                LockedAppendOutcome::RollbackFailed
            );
        }
    }

    mod settle_cursor {
        use super::*;

        #[test]
        fn advances_cursor_only_on_commit_and_returns_errors_otherwise() {
            let mut seq = 7u64;
            let settled = LockedAppendResult::Committed.settle_cursor(&mut seq, 8);
            assert_eq!(
                settled,
                Ok(LockedAppendSettlement {
                    outcome: LockedAppendOutcome::Committed,
                    next_seq: 8,
                    file_matches_cursor: true,
                })
            );
            assert_eq!(seq, 8);

            let rollback_err = RunnerError::Io { operation: "sync", detail: "rb".to_owned() };
            assert_eq!(
                LockedAppendResult::RolledBack(rollback_err.clone()).settle_cursor(&mut seq, 9),
                Err(rollback_err)
            );
            assert_eq!(seq, 8);

            let fatal_err = RunnerError::Io { operation: "rollback", detail: "rf".to_owned() };
            assert_eq!(
                LockedAppendResult::RollbackFailed(fatal_err.clone()).settle_cursor(&mut seq, 9),
                Err(fatal_err)
            );
            assert_eq!(seq, 8);
        }
    }

    mod into_result {
        use super::*;

        #[test]
        fn converts_commit_to_ok_and_failure_variants_to_err() {
            assert_eq!(LockedAppendResult::Committed.into_result(), Ok(()));
            let rb = RunnerError::Io { operation: "sync", detail: "rb".to_owned() };
            assert_eq!(LockedAppendResult::RolledBack(rb.clone()).into_result(), Err(rb));
            let rf = RunnerError::Io { operation: "rollback", detail: "rf".to_owned() };
            assert_eq!(LockedAppendResult::RollbackFailed(rf.clone()).into_result(), Err(rf));
        }
    }
}

mod write_locked_bytes {
    use std::io;

    use super::*;

    struct FailingWriter;

    impl io::Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("disk full"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn writes_exact_bytes_and_maps_io_errors() {
        let mut buf = Vec::new();
        assert_eq!(write_locked_bytes(&mut buf, b"abc\n", "write op"), Ok(()));
        assert_eq!(buf, b"abc\n");

        let mut fail = FailingWriter;
        assert!(matches!(
            write_locked_bytes(&mut fail, b"abc", "write op"),
            Err(RunnerError::Io { operation: "write op", ref detail })
                if detail.contains("disk full")
        ));
    }
}

mod append_locked_file_with_io {
    use std::io::{self, Write as _};

    use super::*;

    #[test]
    fn covers_inspect_error_commit_rollback_and_rollback_failures() {
        let ops =
            LockedAppendOps { inspect: "inspect len", sync: "sync log", rollback: "rollback log" };
        let n = TYPES_UNIT_TMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-babl-runner-append-io-unit-{}-{n}.jsonl", std::process::id()));
        let checked = (|| -> Option<()> {
            fs::write(&path, b"base\n").ok()?;
            let mut file = OpenOptions::new().read(true).append(true).open(&path).ok()?;

            // Inspect error short-circuits before write.
            let inspect_err = append_locked_file_with_io(
                &mut file,
                ops,
                &mut |_| Err(io::Error::other("stat failed")),
                &mut |_| Ok(()),
                &mut |_| Ok(()),
                &mut |_, _| Ok(()),
            );
            assert!(matches!(
                inspect_err,
                Err(RunnerError::Io { operation: "inspect len", ref detail })
                    if detail.contains("stat failed")
            ));

            // Commit path writes and syncs cleanly.
            let committed = append_locked_file_with_io(
                &mut file,
                ops,
                &mut |f| f.metadata().map(|m| m.len()),
                &mut |f| write_locked_bytes(f, b"ok\n", "write log"),
                &mut |_| Ok(()),
                &mut std::fs::File::set_len,
            );
            assert_eq!(committed, Ok(LockedAppendResult::Committed));
            assert_eq!(fs::read(&path).ok()?, b"base\nok\n");

            // Write failure rolls back partial bytes cleanly.
            let write_rb = append_locked_file_with_io(
                &mut file,
                ops,
                &mut |f| f.metadata().map(|m| m.len()),
                &mut |f| {
                    drop(f.write_all(b"partial"));
                    Err(RunnerError::Io {
                        operation: "write log",
                        detail: "short write".to_owned(),
                    })
                },
                &mut |_| Ok(()),
                &mut std::fs::File::set_len,
            );
            assert_eq!(
                write_rb,
                Ok(LockedAppendResult::RolledBack(RunnerError::Io {
                    operation: "write log",
                    detail: "short write".to_owned(),
                }))
            );
            assert_eq!(fs::read(&path).ok()?, b"base\nok\n");

            // Sync failure followed by clean rollback sync restores file.
            let mut sync_calls = 0usize;
            let sync_rb = append_locked_file_with_io(
                &mut file,
                ops,
                &mut |f| f.metadata().map(|m| m.len()),
                &mut |f| write_locked_bytes(f, b"unsynced\n", "write log"),
                &mut |_| {
                    sync_calls += 1;
                    if sync_calls == 1 { Err(io::Error::other("append sync err")) } else { Ok(()) }
                },
                &mut std::fs::File::set_len,
            );
            assert!(matches!(
                sync_rb,
                Ok(LockedAppendResult::RolledBack(RunnerError::Io {
                    operation: "sync log",
                    ref detail,
                })) if detail.contains("append sync err")
            ));
            assert_eq!(sync_calls, 2);
            assert_eq!(fs::read(&path).ok()?, b"base\nok\n");

            Some(())
        })();
        drop(fs::remove_file(&path));
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fails_closed_when_rollback_truncate_or_sync_fails() {
        let ops =
            LockedAppendOps { inspect: "inspect len", sync: "sync log", rollback: "rollback log" };
        let n = TYPES_UNIT_TMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "symbiote-babl-runner-append-io-rb-fail-unit-{}-{n}.jsonl",
            std::process::id()
        ));
        let checked = (|| -> Option<()> {
            fs::write(&path, b"base\nok\n").ok()?;
            let mut file = OpenOptions::new().read(true).append(true).open(&path).ok()?;

            // Truncate failure during rollback returns RollbackFailed explicitly.
            let trunc_fail = append_locked_file_with_io(
                &mut file,
                ops,
                &mut |f| f.metadata().map(|m| m.len()),
                &mut |f| {
                    drop(f.write_all(b"dirty"));
                    Err(RunnerError::Io { operation: "write log", detail: "werr".to_owned() })
                },
                &mut |_| Ok(()),
                &mut |_, _| Err(io::Error::other("ftruncate denied")),
            );
            assert!(matches!(
                trunc_fail,
                Ok(LockedAppendResult::RollbackFailed(RunnerError::Io {
                    operation: "rollback log",
                    ref detail,
                })) if detail.contains("werr")
                    && detail.contains("rollback to 8 bytes failed: ftruncate denied")
            ));

            // Rollback sync failure returns RollbackFailed explicitly.
            let rb_sync_fail = append_locked_file_with_io(
                &mut file,
                ops,
                &mut |f| f.metadata().map(|m| m.len()),
                &mut |f| write_locked_bytes(f, b"dirty2\n", "write log"),
                &mut |_| Err(io::Error::other("sync dead")),
                &mut std::fs::File::set_len,
            );
            assert!(matches!(
                rb_sync_fail,
                Ok(LockedAppendResult::RollbackFailed(RunnerError::Io {
                    operation: "rollback log",
                    ref detail,
                })) if detail.contains("sync dead") && detail.contains("rollback to 13 bytes failed")
            ));

            Some(())
        })();
        drop(fs::remove_file(&path));
        assert_eq!(checked, Some(()));
    }
}

mod append_locked_file {
    use std::io;

    use super::*;

    #[test]
    fn commits_and_rolls_back_using_real_metadata_and_set_len() {
        let ops = LockedAppendOps { inspect: "inspect", sync: "sync", rollback: "rollback" };
        let n = TYPES_UNIT_TMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "symbiote-babl-runner-append-file-unit-{}-{n}.jsonl",
            std::process::id()
        ));
        let checked = (|| -> Option<()> {
            fs::write(&path, b"seed\n").ok()?;
            let mut file = OpenOptions::new().read(true).append(true).open(&path).ok()?;

            let ok = append_locked_file(
                &mut file,
                ops,
                &mut |f| write_locked_bytes(f, b"line1\n", "write"),
                &mut |_| Ok(()),
            );
            assert_eq!(ok, Ok(LockedAppendResult::Committed));
            assert_eq!(fs::read(&path).ok()?, b"seed\nline1\n");

            let mut sync_calls = 0usize;
            let rb = append_locked_file(
                &mut file,
                ops,
                &mut |f| write_locked_bytes(f, b"line2\n", "write"),
                &mut |_| {
                    sync_calls += 1;
                    if sync_calls == 1 { Err(io::Error::other("sync1")) } else { Ok(()) }
                },
            );
            assert!(matches!(
                rb,
                Ok(LockedAppendResult::RolledBack(RunnerError::Io { operation: "sync", .. }))
            ));
            assert_eq!(fs::read(&path).ok()?, b"seed\nline1\n");

            Some(())
        })();
        drop(fs::remove_file(&path));
        assert_eq!(checked, Some(()));
    }
}

mod exclusive_file_guard {
    use symbiote_babl_runner::ExclusiveFileGuard;

    use super::*;

    mod try_lock {
        use super::*;

        #[test]
        fn acquires_non_blocking_lock_and_returns_would_block_while_held() {
            let n = TYPES_UNIT_TMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "symbiote-babl-runner-try-lock-unit-{}-{n}.lock",
                std::process::id()
            ));
            let checked = (|| -> Option<()> {
                let first = OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(&path)
                    .ok()?;
                let guard = ExclusiveFileGuard::try_lock(first).ok()?;
                assert!(guard.file().metadata().is_ok());

                let second = OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(&path)
                    .ok()?;
                assert!(matches!(
                    ExclusiveFileGuard::try_lock(second),
                    Err(fs::TryLockError::WouldBlock)
                ));
                drop(guard);

                let third = OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(&path)
                    .ok()?;
                let reacquired = ExclusiveFileGuard::try_lock(third).ok()?;
                drop(reacquired);
                Some(())
            })();
            drop(fs::remove_file(&path));
            assert_eq!(checked, Some(()));
        }
    }
}
