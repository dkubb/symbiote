//! Deterministic full-disk (`ENOSPC`) fault-injection track for durable stores.
//!
//! Uses `symbiote_runtime::sync_probe::with_sync` to simulate a volume that
//! truncates newly appended bytes mid-record and returns `ENOSPC` (`os error 28`),
//! both when rollback succeeds (1 sync failure) and when rollback sync also
//! fails (2 sync failures -> store poisoned). Verifies:
//! - typed `StoreError::Io { kind: StorageFull, .. }` or `StoreError::RollbackFailed`,
//! - repaired logs preserve prior bytes verbatim and accept retry + subsequent writes,
//! - failed-repair logs report `is_poisoned()` and refuse all subsequent writes with `Poisoned`,
//! - reopening from disk recovers the exact confirmed record sequence and nothing else,
//! - `save_contexts` under `ENOSPC` preserves the previous snapshot and leaks zero temp files.

use std::cell::Cell;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_context::{Context, ContextId, ContextStore};
use symbiote_event_log::EventId;
use symbiote_runtime::sync_probe::with_sync;
use symbiote_runtime::{
    ContextStoreSink, EventLogStore, FileContextLog, FileEventLogStore, SessionPersistence,
    StoreError,
};
use symbiote_sim::{OracleError, SimError, SimRng, is_enospc_store_error};

/// POSIX `ENOSPC` error number on Linux and macOS.
const NO_SPACE: i32 = 28;

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct EnospcReport {
    recovered: usize,
    stopped: usize,
    snapshots: usize,
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn check(holds: bool, field: &'static str) -> Result<(), SimError> {
    if holds { Ok(()) } else { Err(fail(field)) }
}

fn works<T, E>(result: Result<T, E>) -> Result<T, SimError> {
    result.or(Err(fail("enospc_write_without_a_fault")))
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Result<Self, SimError> {
        let pid = std::process::id();
        let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("symbiote-sim-{tag}-{pid}-{seq}"));
        fs::create_dir_all(&dir).or(Err(fail("enospc_scratch_create")))?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

/// Run `write` on a simulated full disk with room for `room` bytes past `len`.
/// `failures` consecutive `sync_all` calls fail with `ENOSPC`.
fn on_full_disk<R>(len: u64, room: u64, failures: usize, write: impl FnOnce() -> R) -> R {
    let left = Cell::new(failures);
    let sync = move |file: &File| {
        let Some(after) = left.get().checked_sub(1) else {
            return file.sync_all();
        };
        if left.replace(after) == failures {
            let end = file.metadata()?.len();
            file.set_len(end.min(len + room))?;
        }
        Err(io::Error::from_raw_os_error(NO_SPACE))
    };
    with_sync(Rc::new(sync), write)
}

fn check_full(result: &Result<(), StoreError>, repaired: bool) -> Result<(), SimError> {
    let ok = match result {
        Err(err) if repaired => is_enospc_store_error(err),
        Err(StoreError::Poisoned(_)) if !repaired => true,
        Err(_) | Ok(()) => false,
    };
    check(ok, "enospc_not_reported")
}

trait Log: Sized {
    const FILE: &'static str;
    type Record: PartialEq;
    fn record(n: u64, text: &str) -> Option<Self::Record>;
    fn open(dir: &Path) -> Result<Self, StoreError>;
    fn write(&mut self, record: &Self::Record) -> Result<(), StoreError>;
    fn is_stopped(&self) -> bool;
    fn records(&self) -> Vec<Self::Record>;
    fn count(&self) -> Option<usize>;
}

impl Log for FileEventLogStore {
    const FILE: &'static str = "event_log.jsonl";
    type Record = (EventId, String);

    fn record(n: u64, text: &str) -> Option<Self::Record> {
        Some((EventId::try_new(2, n).ok()?, text.to_owned()))
    }

    fn open(dir: &Path) -> Result<Self, StoreError> {
        Self::open(dir)
    }

    fn write(&mut self, (id, text): &Self::Record) -> Result<(), StoreError> {
        self.persist_rejected(*id, text)
    }

    fn is_stopped(&self) -> bool {
        self.is_poisoned()
    }

    fn records(&self) -> Vec<Self::Record> {
        self.rejected_reasons().to_vec()
    }

    fn count(&self) -> Option<usize> {
        let accepted = self.load_snapshot().ok()?.accepted.len();
        (accepted == 0).then(|| self.rejected_reasons().len())
    }
}

struct Contexts {
    log: FileContextLog<String>,
    found: ContextStore<String>,
}

impl Log for Contexts {
    const FILE: &'static str = "contexts.jsonl";
    type Record = (ContextId, Context<String>);

    fn record(n: u64, text: &str) -> Option<Self::Record> {
        Some((ContextId::try_from_u64(n)?, context(text)))
    }

    fn open(dir: &Path) -> Result<Self, StoreError> {
        FileContextLog::open(dir).map(|(log, found)| Self { log, found })
    }

    fn write(&mut self, (id, ctx): &Self::Record) -> Result<(), StoreError> {
        self.log.persist_context(*id, ctx)
    }

    fn is_stopped(&self) -> bool {
        self.log.is_poisoned()
    }

    fn records(&self) -> Vec<Self::Record> {
        self.found.entries()
    }

    fn count(&self) -> Option<usize> {
        (self.log.len() == self.found.len()).then(|| self.log.len())
    }
}

fn context(text: &str) -> Context<String> {
    Context::try_new(vec![text.to_owned(), "end".to_owned()]).unwrap_or_default()
}

fn text(n: u64, rng: &mut SimRng) -> String {
    format!("{n}-{}", "x".repeat(rng.next_usize_below(6000)))
}

fn probe_log<L: Log>(
    dir: &Path,
    rng: &mut SimRng,
    report: &mut EnospcReport,
) -> Result<(), SimError> {
    let record = |n, txt: &str| L::record(n, txt).ok_or(fail("enospc_record"));
    let mut log = works(L::open(dir))?;
    let mut confirmed = Vec::new();
    let last = 2 + rng.next_u64() % 3;
    for n in 1..last {
        let rec = record(n, &text(n, rng))?;
        works(log.write(&rec))?;
        confirmed.push(rec);
    }
    let path = dir.join(L::FILE);
    let before = works(fs::read(&path))?;
    let len = works(u64::try_from(before.len()))?;
    let refused_text = text(last, rng);
    let [next, later] = [record(last + 1, "after")?, record(last + 2, "later")?];
    let room = rng.next_u64() % works(u64::try_from(refused_text.len()))?;
    let refused = record(last, &refused_text)?;
    let repaired = rng.chance_percent(60);
    let failures = if repaired { 1 } else { 2 };
    check_full(&on_full_disk(len, room, failures, || log.write(&refused)), repaired)?;
    check(log.is_stopped() != repaired, "enospc_wrong_state_after_failure")?;
    if repaired {
        check(log.write(&refused).is_ok(), "enospc_retry_refused")?;
        check(log.write(&next).is_ok(), "enospc_next_write_refused")?;
        let now = works(fs::read(&path))?;
        check(now.starts_with(&before), "enospc_old_bytes_changed")?;
        confirmed.extend([refused, next]);
        report.recovered += 1;
    } else {
        for rec in [&refused, &next, &later] {
            check(
                matches!(log.write(rec), Err(StoreError::Poisoned(_))),
                "enospc_write_after_failed_repair",
            )?;
        }
        report.stopped += 1;
    }
    drop(log);
    let reopened = L::open(dir).or(Err(fail("enospc_cannot_open_again")))?;
    check(reopened.count() == Some(confirmed.len()), "enospc_count_after_reopen")?;
    check(reopened.records() == confirmed, "enospc_records_after_reopen")
}

fn names(dir: &Path) -> io::Result<Vec<std::ffi::OsString>> {
    let mut found =
        fs::read_dir(dir)?.map(|entry| Ok(entry?.file_name())).collect::<io::Result<Vec<_>>>()?;
    found.sort();
    Ok(found)
}

fn probe_snapshot(dir: &Path, rng: &mut SimRng, report: &mut EnospcReport) -> Result<(), SimError> {
    let persistence = works(SessionPersistence::open(dir))?;
    let mut contexts = ContextStore::new();
    let _id = contexts.intern(context(&text(1, rng)));
    works(persistence.save_contexts(&contexts))?;
    let (old, before) = (contexts.clone(), works(names(dir))?);
    let _id = contexts.intern(context(&text(2, rng)));
    let room = rng.next_u64() % 100;
    check_full(&on_full_disk(0, room, 1, || persistence.save_contexts(&contexts)), true)?;
    check(works(names(dir))? == before, "enospc_snapshot_file_left")?;
    let kept = persistence.load_contexts::<String>();
    check(kept.is_ok_and(|kept| kept == old), "enospc_old_snapshot_lost")?;
    works(persistence.save_contexts(&contexts))?;
    let saved = persistence.load_contexts::<String>();
    check(saved.is_ok_and(|saved| saved == contexts), "enospc_snapshot_retry")?;
    report.snapshots += 1;
    Ok(())
}

fn run_enospc_track(seed: u64) -> Result<EnospcReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0xe205_9c00_0000_0001);
    let root = Scratch::new(&format!("enospc-{seed}"))?;
    let mut report = EnospcReport::default();
    probe_log::<FileEventLogStore>(&root.0.join("events"), &mut rng, &mut report)?;
    probe_log::<Contexts>(&root.0.join("contexts"), &mut rng, &mut report)?;
    probe_snapshot(&root.0.join("snapshot"), &mut rng, &mut report)?;
    Ok(report)
}

#[test]
fn enospc_full_disk_truncation_rollback_poisoning_and_snapshot_atomicity() {
    let mut recovered = 0usize;
    let mut stopped = 0usize;
    let mut snapshots = 0usize;
    for seed in 1u64..=16 {
        let rep = run_enospc_track(seed);
        assert!(rep.is_ok(), "enospc seed {seed} failed: {rep:?}");
        if let Ok(r) = rep {
            recovered += r.recovered;
            stopped += r.stopped;
            snapshots += r.snapshots;
        }
    }
    assert!(recovered > 0, "expected repaired ENOSPC writes across seeds");
    assert!(stopped > 0, "expected failed-repair poisoned logs across seeds");
    assert_eq!(snapshots, 16);
}

/// Check one full-disk seed for the seed-window sweep.
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
pub(crate) fn check_seed(seed: u64) -> Result<(), SimError> {
    run_enospc_track(seed).map(drop)
}
