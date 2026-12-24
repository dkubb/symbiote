use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_event_log::EventId;
use symbiote_kernel::KernelError;
use symbiote_runtime::{
    ArtifactStoreError, RuntimeError, StoreError, StoreIoErrorKind, StoreIoOp, StoreKind,
    StoreRollbackPhase, WorkerError,
};

use super::{
    DirOrder, PowerDisk, PowerNode, PowerRecorder, counting_order, is_sync_explained_error,
    linked_names,
};
use crate::oracle::OracleError;
use crate::rng::SimRng;
use crate::scenario::SimError;

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(label: &str) -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-sim-power-{label}-{}-{seq}", std::process::id()));
        drop(fs::create_dir_all(&path));
        Self(path)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

mod is_sync_explained_error {
    use super::*;

    #[test]
    fn excuses_only_store_io_poisoned_rollback_and_artifact_backend_errors() {
        assert!(is_sync_explained_error(&SimError::Runtime(RuntimeError::Store(StoreError::Io {
            op: StoreIoOp::WriteFile,
            kind: StoreIoErrorKind::Other
        }))));
        assert!(is_sync_explained_error(&SimError::Runtime(RuntimeError::Store(
            StoreError::Poisoned(StoreKind::EventLog)
        ))));
        assert!(is_sync_explained_error(&SimError::Runtime(RuntimeError::Store(
            StoreError::RollbackFailed { primary: None, phase: StoreRollbackPhase::LogRollback }
        ))));
        assert!(is_sync_explained_error(&SimError::Runtime(RuntimeError::Artifact(
            ArtifactStoreError::Backend("disk sync failed".to_owned())
        ))));

        // Negative controls: failed sync MUST NEVER excuse unrelated runtime, kernel, worker, or oracle errors.
        let dup = EventId::try_new(1, 1).ok();
        assert!(dup.is_some());
        if let Some(eid) = dup {
            assert!(!is_sync_explained_error(&SimError::Runtime(RuntimeError::Store(
                StoreError::DuplicateEvent(eid)
            ))));
        }
        assert!(!is_sync_explained_error(&SimError::Runtime(RuntimeError::Store(
            StoreError::LockHeld
        ))));
        assert!(!is_sync_explained_error(&SimError::Runtime(RuntimeError::Kernel(
            KernelError::SessionAlreadyStarted
        ))));
        assert!(!is_sync_explained_error(&SimError::Runtime(RuntimeError::Worker(
            WorkerError::DispatchRejected("worker bug".to_owned())
        ))));
        assert!(!is_sync_explained_error(&SimError::Oracle(OracleError::StateMismatch {
            field: "unrelated_oracle_bug",
        })));
        assert!(!is_sync_explained_error(&SimError::TickBudgetExceeded { limit: 10 }));
    }
}

mod power_disk {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn counting_order_sorts_numeric_counters_by_value_and_groups_renames() {
        assert!(counting_order(OsStr::new("t-9.tmp")) < counting_order(OsStr::new("t-10.tmp")));
        assert!(counting_order(OsStr::new("t-10.tmp")) < counting_order(OsStr::new("t-100.tmp")));

        let scratch = ScratchDir::new("rename-group");
        let a = scratch.0.join("t-9.tmp");
        let b = scratch.0.join("t-10.tmp");
        assert!(fs::write(&a, b"synced").is_ok());
        let mut disk = PowerDisk::mount(&scratch.0, DirOrder::Posix).ok();
        assert!(disk.is_some());
        let Some(ref mut disk) = disk else {
            return;
        };
        assert_eq!(disk.order(), DirOrder::Posix);
        assert!(fs::rename(&a, &b).is_ok());

        // Every sampled crash must keep EITHER `t-9.tmp` OR `t-10.tmp` (atomic rename, never both or neither).
        let mut saw_old = false;
        let mut saw_new = false;
        let mut rng = SimRng::from_u64(77);
        for _ in 0..32 {
            let node = disk.lose_power(&mut rng);
            assert!(node.is_ok());
            if let Ok(PowerNode::Dir(entries)) = node {
                let has_a = entries.contains_key(OsStr::new("t-9.tmp"));
                let has_b = entries.contains_key(OsStr::new("t-10.tmp"));
                assert_ne!(has_a, has_b, "rename must be atomic");
                saw_old |= has_a;
                saw_new |= has_b;
            }
        }
        assert!(saw_old && saw_new);
    }

    #[test]
    fn preserves_synced_data_samples_unsynced_appends_truncates_and_journaled_dirs() {
        let scratch = ScratchDir::new("model");
        let sub = scratch.0.join("sub");
        assert!(fs::create_dir(&sub).is_ok());
        let log = sub.join("log.jsonl");
        assert!(fs::write(&log, b"line1\n").is_ok());

        let mut disk = PowerDisk::mount(&scratch.0, DirOrder::Posix).ok();
        assert!(disk.is_some());
        let Some(ref mut disk) = disk else {
            return;
        };

        // Synced file fast-path in Posix mode + append sampling (durable, full, prefix).
        let f_append = OpenOptions::new().append(true).open(&log);
        assert!(f_append.is_ok());
        if let Ok(mut f) = f_append {
            assert!(f.write_all(b"line2\n").is_ok());
            assert!(disk.completed(&f).is_ok());
            assert!(f.write_all(b"line3-unsynced\n").is_ok());
        }

        // Unsynced overwrite (not a prefix) and unsynced unlinked file.
        let rewrite = scratch.0.join("rewrite.bin");
        assert!(fs::write(&rewrite, b"abcdef").is_ok());
        if let Ok(rf) = File::open(&rewrite) {
            assert!(disk.completed(&rf).is_ok());
        }
        if let Ok(df) = File::open(&scratch.0) {
            assert!(disk.completed(&df).is_ok());
        }
        assert!(fs::write(&rewrite, b"XY").is_ok());

        // Hard link to exercise shared-inode caching in sample_entry.
        let link = scratch.0.join("rewrite-link.bin");
        assert!(fs::hard_link(&rewrite, &link).is_ok());
        if let Ok(df) = File::open(&scratch.0) {
            assert!(disk.completed(&df).is_ok());
        }

        let gone = scratch.0.join("gone.bin");
        assert!(fs::write(&gone, b"durable-gone").is_ok());
        if let Ok(gf) = File::open(&gone) {
            assert!(disk.completed(&gf).is_ok());
        }
        if let Ok(df) = File::open(&scratch.0) {
            assert!(disk.completed(&df).is_ok());
        }
        assert!(fs::remove_file(&gone).is_ok());

        let mut rng = SimRng::from_u64(19);
        let mut saw_durable = false;
        let mut saw_full = false;
        let mut saw_prefix = false;
        for _ in 0..48 {
            if let Ok(PowerNode::Dir(root_map)) = disk.lose_power(&mut rng)
                && let Some(PowerNode::Dir(sub_map)) = root_map.get(OsStr::new("sub"))
                && let Some(PowerNode::File(bytes)) = sub_map.get(OsStr::new("log.jsonl"))
            {
                assert!(bytes.starts_with(b"line1\nline2\n"));
                if bytes == b"line1\nline2\n" {
                    saw_durable = true;
                } else if bytes == b"line1\nline2\nline3-unsynced\n" {
                    saw_full = true;
                } else {
                    saw_prefix = true;
                }
            }
        }
        assert!(saw_durable && saw_full && saw_prefix);

        // Journaled mode makes all prior dirs durable on any sync.
        let j_disk = PowerDisk::mount(&scratch.0, DirOrder::Journaled);
        assert!(j_disk.is_ok());
        if let Ok(mut jd) = j_disk
            && let Ok(df) = File::open(&sub)
        {
            assert_eq!(jd.order(), DirOrder::Journaled);
            assert!(jd.completed(&df).is_ok());
        }

        // Write materialized tree and exercise write_to error on pre-existing target dir.
        let out_dir = scratch.0.join("out");
        let snapshot = disk.lose_power(&mut rng);
        assert!(snapshot.is_ok());
        if let Ok(node) = snapshot {
            assert!(node.write_to(&out_dir).is_ok());
            assert!(node.write_to(&out_dir).is_err());
        }

        // Error path: mounting nonexistent root fails cleanly.
        assert!(PowerDisk::mount(&scratch.0.join("missing"), DirOrder::Posix).is_err());

        // Direct linked_names check on empty listings.
        let empty = std::collections::BTreeMap::new();
        assert_eq!(linked_names(&empty, &empty), Vec::<Vec<std::ffi::OsString>>::new());
    }
}

mod power_recorder {
    use super::*;

    #[test]
    fn records_syncs_acknowledgements_reservoir_samples_and_propagates_errors() {
        let scratch = ScratchDir::new("recorder");
        let target = scratch.0.join("data.txt");

        // Cover both DirOrder selections across seeds and reservoir replacement.
        let mut saw_posix = false;
        let mut saw_journaled = false;
        for seed in 1u64..=16 {
            let recorder = PowerRecorder::new(&scratch.0, seed, 2);
            assert!(recorder.is_ok());
            if let Ok(rec) = recorder {
                match rec.order() {
                    DirOrder::Posix => saw_posix = true,
                    DirOrder::Journaled => saw_journaled = true,
                }
                if seed > 4 {
                    continue;
                }
                rec.run(|| {
                    assert!(fs::write(&target, b"step-1").is_ok());
                    if let Ok(f) = File::open(&target) {
                        assert!(symbiote_runtime::sync_probe::sync_all(&f).is_ok());
                    }
                });
                rec.acknowledge(1);
                rec.run(|| {
                    assert!(fs::write(&target, b"step-2").is_ok());
                    if let Ok(f) = File::open(&target) {
                        assert!(symbiote_runtime::sync_probe::sync_data(&f).is_ok());
                    }
                });
                rec.acknowledge(2);
                let crashes = rec.crashes();
                assert!(crashes.is_ok());
                if let Ok(list) = crashes {
                    assert_eq!(list.len(), 2);
                    let dest = scratch.0.join(format!("replay-{seed}"));
                    assert!(list[0].acknowledged() <= 2);
                    assert!(list[0].write_to(&dest).is_ok());
                }
            }
        }
        assert!(saw_posix && saw_journaled);

        // Error propagation if root does not exist, is a regular file, or disappears during recording.
        assert!(
            PowerRecorder::with_order(&scratch.0.join("does-not-exist"), DirOrder::Posix, 1, 2)
                .is_err()
        );
        let plain_file = scratch.0.join("plain-file.txt");
        assert!(fs::write(&plain_file, b"not-a-dir").is_ok());
        assert!(PowerRecorder::with_order(&plain_file, DirOrder::Posix, 1, 2).is_err());

        let vanishing = ScratchDir::new("vanish");
        let rec = PowerRecorder::with_order(&vanishing.0, DirOrder::Posix, 1, 2);
        assert!(rec.is_ok());
        if let Ok(rec) = rec {
            let dummy = scratch.0.join("dummy.txt");
            assert!(fs::write(&dummy, b"x").is_ok());
            assert!(fs::remove_dir_all(&vanishing.0).is_ok());
            rec.run(|| {
                if let Ok(f) = File::open(&dummy) {
                    assert!(symbiote_runtime::sync_probe::sync_all(&f).is_ok());
                }
            });
            assert!(rec.crashes().is_err());
        }
    }
}
