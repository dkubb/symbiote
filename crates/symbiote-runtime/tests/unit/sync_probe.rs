//! Unit tests for the replaceable durable sync entry point.

use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{Synced, sync_all, sync_data, truncate_and_sync_file, write_and_sync_file};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempProbeFile {
    path: PathBuf,
}

impl TempProbeFile {
    fn new(label: &str, content: &[u8]) -> Option<Self> {
        let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-sync-probe-{}-{seq}-{label}", std::process::id()));
        fs::write(&path, content).ok()?;
        Some(Self { path })
    }
}

impl Drop for TempProbeFile {
    fn drop(&mut self) {
        drop(fs::remove_file(&self.path));
    }
}

#[test]
fn real_sync_all_sync_data_write_and_truncate_succeed_and_fail_on_readonly_handle() {
    let checked = (|| -> Option<()> {
        let tmp = TempProbeFile::new("real", b"old")?;
        let mut rw = OpenOptions::new().read(true).append(true).open(&tmp.path).ok()?;
        sync_all(&rw).ok()?;
        sync_data(&rw).ok()?;
        let Synced { .. } = write_and_sync_file(&mut rw, b" new").ok()?;
        assert_eq!(fs::read(&tmp.path).ok()?, b"old new");
        let Synced { .. } = truncate_and_sync_file(&mut rw, 3).ok()?;
        assert_eq!(fs::read(&tmp.path).ok()?, b"old");

        let mut ro = File::open(&tmp.path).ok()?;
        assert!(write_and_sync_file(&mut ro, b"x").is_err());
        assert!(truncate_and_sync_file(&mut ro, 0).is_err());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[cfg(feature = "sync-probe")]
mod probe_tests {
    use std::cell::{Cell, RefCell};
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read as _, Seek as _};
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
    use std::rc::Rc;

    use super::{
        Synced, TempProbeFile, sync_all, sync_data, truncate_and_sync_file, write_and_sync_file,
    };
    use crate::sync_probe::{SyncFn, with_sync};

    fn counter() -> (Rc<Cell<usize>>, SyncFn) {
        let calls = Rc::new(Cell::new(0));
        let sink = Rc::clone(&calls);
        let count: SyncFn = Rc::new(move |_| {
            sink.set(sink.get() + 1);
            Ok(())
        });
        (calls, count)
    }

    fn this_dir() -> io::Result<File> {
        File::open(env!("CARGO_MANIFEST_DIR"))
    }

    #[test]
    fn both_syncs_use_the_stand_in() {
        let checked = (|| -> Option<()> {
            let (calls, count) = counter();
            with_sync(count, || {
                this_dir()
                    .and_then(|dir| sync_all(&dir))
                    .and_then(|()| this_dir().and_then(|dir| sync_data(&dir)))
            })
            .ok()?;
            assert_eq!(calls.get(), 2);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn returns_the_error_of_the_stand_in() {
        let fail: SyncFn = Rc::new(|_| Err(io::Error::other("no sync")));
        let result = with_sync(fail, || this_dir().and_then(|dir| sync_data(&dir)));
        assert_eq!(result.map_err(|err| err.to_string()), Err("no sync".to_owned()));
    }

    #[test]
    fn syncs_for_real_after_the_body() {
        let checked = (|| -> Option<()> {
            let (calls, count) = counter();
            with_sync(count, || {});
            this_dir().and_then(|dir| sync_all(&dir)).ok()?;
            assert_eq!(calls.get(), 0);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn restores_the_outer_stand_in_after_an_unwind() {
        let checked = (|| -> Option<()> {
            let (calls, count) = counter();
            let kill: SyncFn = Rc::new(|_| resume_unwind(Box::new("killed")));

            with_sync(count, || {
                let killed = catch_unwind(AssertUnwindSafe(|| {
                    with_sync(kill, || this_dir().and_then(|dir| sync_all(&dir)))
                }));
                assert!(killed.is_err());
                this_dir().and_then(|dir| sync_all(&dir)).ok()
            })?;

            assert_eq!(calls.get(), 1);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn a_stand_in_that_syncs_reaches_the_real_sync() {
        let checked = (|| -> Option<()> {
            let calls = Rc::new(Cell::new(0));
            let sink = Rc::clone(&calls);
            let forward: SyncFn = Rc::new(move |file| {
                sink.set(sink.get() + 1);
                sync_all(file)
            });

            with_sync(forward, || {
                this_dir().and_then(|dir| sync_all(&dir).and_then(|()| sync_all(&dir)))
            })
            .ok()?;

            assert_eq!(calls.get(), 2);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    fn content_at_each_sync(
        name: &str,
        before: &[u8],
        change: impl FnOnce(&mut File) -> io::Result<Synced>,
    ) -> Option<Vec<Vec<u8>>> {
        let tmp = TempProbeFile::new(name, before)?;
        let seen = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&seen);
        let record: SyncFn = Rc::new(move |mut synced: &File| {
            let mut content = Vec::new();
            synced.rewind()?;
            let _ = synced.read_to_end(&mut content)?;
            sink.borrow_mut().push(content);
            Ok(())
        });

        let changed = with_sync(record, || {
            let mut file = OpenOptions::new().read(true).append(true).open(&tmp.path)?;
            change(&mut file)
        });
        let Synced { .. } = changed.ok()?;
        Some(seen.take())
    }

    #[test]
    fn write_and_sync_file_syncs_once_after_the_bytes_are_written() {
        let seen = content_at_each_sync("write", b"old", |file| write_and_sync_file(file, b" new"));
        assert_eq!(seen.as_deref(), Some(&[b"old new".to_vec()][..]));
    }

    #[test]
    fn truncate_and_sync_file_syncs_once_after_the_cut() {
        let seen =
            content_at_each_sync("truncate", b"old new", |file| truncate_and_sync_file(file, 3));
        assert_eq!(seen.as_deref(), Some(&[b"old".to_vec()][..]));
    }

    #[test]
    fn a_failed_sync_gives_no_proof_of_a_sync() {
        let checked = (|| -> Option<()> {
            let tmp = TempProbeFile::new("failed", b"old")?;
            let mut file = OpenOptions::new().read(true).append(true).open(&tmp.path).ok()?;
            let fail: SyncFn = Rc::new(|_| Err(io::Error::other("no sync")));

            let (written, cut) = with_sync(fail, || {
                (write_and_sync_file(&mut file, b"new"), truncate_and_sync_file(&mut file, 0))
            });

            let reason = |result: io::Result<Synced>| result.map_err(|err| err.to_string()).err();
            assert_eq!(reason(written).as_deref(), Some("no sync"));
            assert_eq!(reason(cut).as_deref(), Some("no sync"));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}
