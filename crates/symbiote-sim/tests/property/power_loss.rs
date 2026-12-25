use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;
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
use crate::SimError;
use crate::oracle::OracleError;
use crate::rng::SimRng;

static PROP_POWER_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct PropScratchDir(PathBuf);

impl PropScratchDir {
    fn new(label: &str) -> Self {
        let seq = PROP_POWER_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-sim-prop-power-{label}-{}-{seq}", std::process::id()));
        drop(fs::create_dir_all(&path));
        Self(path)
    }
}

impl Drop for PropScratchDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

mod counting_order {
    use super::*;

    proptest! {
        #[test]
        fn orders_prefixed_unsigned_counters_monotonically(a in 0u64..=100_000, b in 0u64..=100_000) {
            let na = OsString::from(format!("tmp-{a}.jsonl"));
            let nb = OsString::from(format!("tmp-{b}.jsonl"));
            prop_assert_eq!(counting_order(&na).cmp(&counting_order(&nb)), a.cmp(&b));
        }
    }
}

mod power_loss_model {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn sync_explained_errors_durability_renames_and_recorder_laws_hold(seed in any::<u64>()) {
            // 1) Sync-explained error classification partitions backend I/O vs unrelated errors.
            let io_err = SimError::Runtime(RuntimeError::Store(StoreError::Io {
                op: StoreIoOp::WriteFile,
                kind: StoreIoErrorKind::Other,
            }));
            let poisoned_err =
                SimError::Runtime(RuntimeError::Store(StoreError::Poisoned(StoreKind::EventLog)));
            let rollback_err = SimError::Runtime(RuntimeError::Store(StoreError::RollbackFailed {
                primary: None,
                phase: StoreRollbackPhase::LogRollback,
            }));
            let artifact_err = SimError::Runtime(RuntimeError::Artifact(
                ArtifactStoreError::Backend("disk sync failed".to_owned()),
            ));
            prop_assert!(is_sync_explained_error(&io_err));
            prop_assert!(is_sync_explained_error(&poisoned_err));
            prop_assert!(is_sync_explained_error(&rollback_err));
            prop_assert!(is_sync_explained_error(&artifact_err));
            if let Ok(eid) = EventId::try_new(1, 1) {
                let dup_err = SimError::Runtime(RuntimeError::Store(StoreError::DuplicateEvent(eid)));
                prop_assert!(!is_sync_explained_error(&dup_err));
            }
            let lock_err = SimError::Runtime(RuntimeError::Store(StoreError::LockHeld));
            let kern_err =
                SimError::Runtime(RuntimeError::Kernel(KernelError::SessionAlreadyStarted));
            let work_err = SimError::Runtime(RuntimeError::Worker(WorkerError::DispatchRejected(
                "worker bug".to_owned(),
            )));
            let oracle_err = SimError::Oracle(OracleError::StateMismatch { field: "unrelated" });
            let budget_err = SimError::TickBudgetExceeded { limit: 10 };
            prop_assert!(!is_sync_explained_error(&lock_err));
            prop_assert!(!is_sync_explained_error(&kern_err));
            prop_assert!(!is_sync_explained_error(&work_err));
            prop_assert!(!is_sync_explained_error(&oracle_err));
            prop_assert!(!is_sync_explained_error(&budget_err));

            // 2) Atomic rename grouping keeps either old or new name, never both or neither.
            let rename_dir = PropScratchDir::new("rename");
            let old_p = rename_dir.0.join("t-9.tmp");
            let new_p = rename_dir.0.join("t-10.tmp");
            prop_assert!(fs::write(&old_p, b"synced").is_ok());
            if let Ok(disk) = PowerDisk::mount(&rename_dir.0, DirOrder::Posix) {
                prop_assert_eq!(disk.order(), DirOrder::Posix);
                prop_assert!(fs::rename(&old_p, &new_p).is_ok());
                let mut rng = SimRng::from_u64(seed ^ 0x4d59_5df4);
                let mut saw_old = false;
                let mut saw_new = false;
                for _ in 0..32 {
                    if let Ok(PowerNode::Dir(entries)) = disk.lose_power(&mut rng) {
                        let has_old = entries.contains_key(OsStr::new("t-9.tmp"));
                        let has_new = entries.contains_key(OsStr::new("t-10.tmp"));
                        prop_assert_ne!(has_old, has_new);
                        saw_old |= has_old;
                        saw_new |= has_new;
                    }
                }
                prop_assert!(saw_old && saw_new);
            }

            // 3) Synced prefix durability + unsynced append/overwrite/hard-link/unlink + journaled mode + write_to errors.
            let model_dir = PropScratchDir::new("model");
            let sub = model_dir.0.join("sub");
            prop_assert!(fs::create_dir(&sub).is_ok());
            let log = sub.join("log.jsonl");
            prop_assert!(fs::write(&log, b"line1\n").is_ok());
            if let Ok(mut disk) = PowerDisk::mount(&model_dir.0, DirOrder::Posix) {
                if let Ok(mut f) = OpenOptions::new().append(true).open(&log) {
                    prop_assert!(f.write_all(b"line2\n").is_ok());
                    prop_assert!(disk.completed(&f).is_ok());
                    prop_assert!(f.write_all(b"line3-unsynced\n").is_ok());
                }
                let rewrite = model_dir.0.join("rewrite.bin");
                prop_assert!(fs::write(&rewrite, b"abcdef").is_ok());
                if let Ok(rf) = File::open(&rewrite) {
                    prop_assert!(disk.completed(&rf).is_ok());
                }
                if let Ok(df) = File::open(&model_dir.0) {
                    prop_assert!(disk.completed(&df).is_ok());
                }
                prop_assert!(fs::write(&rewrite, b"XY").is_ok());
                let link = model_dir.0.join("rewrite-link.bin");
                prop_assert!(fs::hard_link(&rewrite, &link).is_ok());
                if let Ok(df) = File::open(&model_dir.0) {
                    prop_assert!(disk.completed(&df).is_ok());
                }
                let gone = model_dir.0.join("gone.bin");
                prop_assert!(fs::write(&gone, b"durable-gone").is_ok());
                if let Ok(gf) = File::open(&gone) {
                    prop_assert!(disk.completed(&gf).is_ok());
                }
                if let Ok(df) = File::open(&model_dir.0) {
                    prop_assert!(disk.completed(&df).is_ok());
                }
                prop_assert!(fs::remove_file(&gone).is_ok());

                let mut rng = SimRng::from_u64(seed ^ 0x19);
                let mut saw_durable = false;
                let mut saw_full = false;
                let mut saw_prefix = false;
                for _ in 0..48 {
                    if let Ok(PowerNode::Dir(root_map)) = disk.lose_power(&mut rng)
                        && let Some(PowerNode::Dir(sub_map)) = root_map.get(OsStr::new("sub"))
                        && let Some(PowerNode::File(bytes)) = sub_map.get(OsStr::new("log.jsonl"))
                    {
                        prop_assert!(bytes.starts_with(b"line1\nline2\n"));
                        if bytes == b"line1\nline2\n" {
                            saw_durable = true;
                        } else if bytes == b"line1\nline2\nline3-unsynced\n" {
                            saw_full = true;
                        } else {
                            saw_prefix = true;
                        }
                    }
                }
                prop_assert!(saw_durable && saw_full && saw_prefix);

                if let Ok(mut jd) = PowerDisk::mount(&model_dir.0, DirOrder::Journaled)
                    && let Ok(df) = File::open(&sub)
                {
                    prop_assert_eq!(jd.order(), DirOrder::Journaled);
                    prop_assert!(jd.completed(&df).is_ok());
                }
                let out_dir = model_dir.0.join("out");
                if let Ok(node) = disk.lose_power(&mut rng) {
                    prop_assert!(node.write_to(&out_dir).is_ok());
                    prop_assert!(node.write_to(&out_dir).is_err());
                }
            }
            prop_assert!(PowerDisk::mount(&model_dir.0.join("missing"), DirOrder::Posix).is_err());
            let empty = std::collections::BTreeMap::new();
            prop_assert_eq!(linked_names(&empty, &empty), Vec::<Vec<OsString>>::new());

            // 4) PowerRecorder DirOrder selection, reservoir replacement, and broken-root error propagation.
            let rec_dir = PropScratchDir::new("recorder");
            let target = rec_dir.0.join("data.txt");
            let mut saw_posix = false;
            let mut saw_journaled = false;
            for offset in 0u64..16 {
                let s = seed.wrapping_add(offset);
                if let Ok(rec) = PowerRecorder::new(&rec_dir.0, s, 2) {
                    match rec.order() {
                        DirOrder::Posix => saw_posix = true,
                        DirOrder::Journaled => saw_journaled = true,
                    }
                    if offset < 2 {
                        rec.run(|| {
                            drop(fs::write(&target, b"step-1"));
                            if let Ok(f) = File::open(&target) {
                                drop(symbiote_runtime::sync_probe::sync_all(&f));
                            }
                        });
                        rec.acknowledge(1);
                        rec.run(|| {
                            drop(fs::write(&target, b"step-2"));
                            if let Ok(f) = File::open(&target) {
                                drop(symbiote_runtime::sync_probe::sync_data(&f));
                            }
                        });
                        rec.acknowledge(2);
                        let crashes = rec.crashes();
                        prop_assert!(crashes.is_ok());
                        if let Ok(list) = crashes {
                            prop_assert_eq!(list.len(), 2);
                            let dest = rec_dir.0.join(format!("replay-{offset}"));
                            prop_assert!(list[0].acknowledged() <= 2);
                            prop_assert!(list[0].write_to(&dest).is_ok());
                        }
                    }
                }
            }
            prop_assert!(saw_posix && saw_journaled);
            prop_assert!(
                PowerRecorder::with_order(&rec_dir.0.join("missing"), DirOrder::Posix, seed, 2)
                    .is_err()
            );
            let plain_file = rec_dir.0.join("plain.txt");
            prop_assert!(fs::write(&plain_file, b"not-a-dir").is_ok());
            prop_assert!(PowerRecorder::with_order(&plain_file, DirOrder::Posix, seed, 2).is_err());

            let vanishing = PropScratchDir::new("vanish");
            if let Ok(rec) = PowerRecorder::with_order(&vanishing.0, DirOrder::Posix, seed, 2) {
                let dummy = rec_dir.0.join("dummy.txt");
                prop_assert!(fs::write(&dummy, b"x").is_ok());
                prop_assert!(fs::remove_dir_all(&vanishing.0).is_ok());
                rec.run(|| {
                    if let Ok(f) = File::open(&dummy) {
                        drop(symbiote_runtime::sync_probe::sync_all(&f));
                    }
                });
                prop_assert!(rec.crashes().is_err());
            }
        }
    }
}
