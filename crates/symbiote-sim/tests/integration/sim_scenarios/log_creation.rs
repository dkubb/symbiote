//! Opening the two logs of a session while the disk or another process gets in the way.
//!
//! A session directory starts with each log absent, whole, or with a torn last line. One of the
//! syncs of the open then fails, or another process replaces a log or the whole directory just
//! before that sync. Or the directory becomes read-only, so that no file in it can be made or
//! removed any more. Every file that existed is known byte by byte.
//!
//! Oracles:
//! - an open that fails leaves every file that it found with its bytes, less at most the torn
//!   end of a line, and leaves no file of its own: no new log and no temporary file. In a
//!   directory that is read-only it may leave one, but then it says that its repair failed;
//! - a log or directory that another process put there is never removed or changed, and the
//!   open does not succeed on it;
//! - after the fault the same directory opens, with the complete lines and nothing else;
//! - a refused guard, or a commit that fails, changes nothing either, and the caller gets
//!   its own error back.
//!
//! Each directory is first opened as a copy, without trouble. That gives the number of syncs,
//! so that the trouble always comes at one that there is.

use core::num::NonZeroU32;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use symbiote_context::{Context, ContextId};
use symbiote_event_log::EventId;
use symbiote_runtime::sync_probe::{SyncFn, with_sync};
use symbiote_runtime::{
    ContextStoreSink, EventLogStore, OsTempIdPort, SessionPersistence, StoreError, TempIdPort,
};

use symbiote_sim::{OracleError, SimError, SimRng};

const EVENTS: &str = "event_log.jsonl";
const CONTEXTS: &str = "contexts.jsonl";
const CASES: usize = 8;
const BROKEN: &str = "scripted sync failure";
/// Lines of the other process. Not valid in a log, so nobody can take them for ours.
const FOREIGN: &[u8] = b"written by another process\n";

/// Counters returned by [`run_log_creation_chaos`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LogCreationReport {
    /// Opens that failed and left the directory as it was.
    rolled_back: usize,
    /// Opens that met a file or directory of another process.
    replaced: usize,
    /// Opens that were refused by the guard or the commit.
    refused: usize,
    /// Opens in a read-only directory that failed.
    read_only: usize,
    /// Opens in a read-only directory that left a file, and said so.
    stuck: usize,
    /// Opens without any trouble.
    opened: usize,
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn check(holds: bool, field: &'static str) -> Result<(), SimError> {
    if holds { Ok(()) } else { Err(fail(field)) }
}

fn disk<E>(_: E) -> SimError {
    fail("log_creation_fixture")
}

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self, SimError> {
        let pid = std::process::id();
        let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("symbiote-sim-log-creation-{pid}-{seq}"));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir(&dir).map_err(disk)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

type Files = BTreeMap<String, Vec<u8>>;

fn files(dir: &Path) -> Result<Files, SimError> {
    let mut found = Files::new();
    for entry in fs::read_dir(dir).map_err(disk)? {
        let entry = entry.map_err(disk)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let _new = found.insert(name, fs::read(entry.path()).map_err(disk)?);
    }
    Ok(found)
}

/// A log before the open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    Absent,
    Whole,
    Torn,
}

/// What goes wrong at one sync of the open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trouble {
    /// That sync fails, and the ones after it work.
    Once,
    /// That sync and all after it fail.
    ForGood,
    ReplacedEvents,
    ReplacedContexts,
    ReplacedDirectory,
    /// The directory is read-only from the start.
    ReadOnly,
    /// The directory becomes read-only when the name for a new log is asked for.
    ReadOnlyAtName,
    /// The directory becomes read-only at that sync, which works.
    ReadOnlyLater,
    /// The directory becomes read-only at that sync, which fails.
    ReadOnlyAndFails,
    /// Nothing at a sync, but the caller says no.
    GuardRefuses,
    CommitFails,
}

impl Trouble {
    const fn replaces(self) -> bool {
        matches!(self, Self::ReplacedEvents | Self::ReplacedContexts | Self::ReplacedDirectory)
    }

    const fn is_read_only(self) -> bool {
        matches!(
            self,
            Self::ReadOnly | Self::ReadOnlyAtName | Self::ReadOnlyLater | Self::ReadOnlyAndFails
        )
    }
}

fn pick<T: Copy>(rng: &mut SimRng, items: &[T]) -> T {
    items[rng.next_usize_below(items.len())]
}

fn context(text: &str) -> Context<String> {
    Context::try_new(vec![text.to_owned()]).unwrap_or_default()
}

/// Complete lines of both logs, written by the product itself.
fn template(root: &Path, rng: &mut SimRng) -> Result<Files, SimError> {
    let dir = root.join("template");
    let persistence = SessionPersistence::open(&dir).map_err(disk)?;
    let (mut events, mut contexts, _) = persistence.open_session_logs::<String>().map_err(disk)?;
    for line in 1..=1 + rng.next_u64() % 3 {
        let id = EventId::try_new(2, line).map_err(disk)?;
        events.persist_rejected(id, &format!("reason {line}")).map_err(disk)?;
        let id = ContextId::try_from_u64(line).ok_or_else(|| fail("log_creation_fixture"))?;
        contexts.persist_context(id, &context(&format!("item {line}"))).map_err(disk)?;
    }
    drop((events, contexts));
    files(&dir)
}

/// Write one log in the state `found`. Gives the bytes that a repair would keep.
fn lay(
    dir: &Path,
    name: &str,
    found: Found,
    lines: &[u8],
    rng: &mut SimRng,
) -> Result<Option<Vec<u8>>, SimError> {
    let mut bytes = lines.to_vec();
    match found {
        Found::Absent => return Ok(None),
        Found::Whole => {}
        Found::Torn => {
            // Part of one more line, without its end.
            let part = 1 + rng.next_usize_below(lines.len().min(40) - 1);
            bytes.extend(&lines[..part]);
            if bytes.last() == Some(&b'\n') {
                let _end = bytes.pop();
            }
        }
    }
    fs::write(dir.join(name), bytes).map_err(disk)?;
    Ok(Some(lines.to_vec()))
}

/// Another process puts its own file or directory in the place of ours.
fn replace(dir: &Path, aside: &Path, trouble: Trouble) -> io::Result<()> {
    let put = |name: &str| {
        let path = dir.join(name);
        if path.exists() {
            fs::rename(&path, aside.with_extension(name))?;
        }
        fs::write(path, FOREIGN)
    };
    match trouble {
        Trouble::ReplacedEvents => put(EVENTS),
        Trouble::ReplacedContexts => put(CONTEXTS),
        Trouble::ReplacedDirectory => {
            fs::rename(dir, aside)?;
            fs::create_dir(dir)?;
            fs::write(dir.join(EVENTS), FOREIGN)
        }
        Trouble::Once
        | Trouble::ForGood
        | Trouble::ReadOnly
        | Trouble::ReadOnlyAtName
        | Trouble::ReadOnlyLater
        | Trouble::ReadOnlyAndFails
        | Trouble::GuardRefuses
        | Trouble::CommitFails => Ok(()),
    }
}

/// Open both logs and say how many lines each has.
fn open<T: TempIdPort + Clone>(
    persistence: &SessionPersistence<T>,
) -> Result<(usize, usize), StoreError> {
    let (events, contexts, _) = persistence.open_session_logs::<String>()?;
    Ok((events.rejected_reasons().len(), contexts.len()))
}

/// How many lines each log has when only `kept` is left.
fn lines_in(kept: &Files) -> (usize, usize) {
    let count =
        |name: &str| kept.get(name).map_or(0, |text| text.split(|byte| *byte == b'\n').count() - 1);
    (count(EVENTS), count(CONTEXTS))
}

/// Open a copy of the directory without trouble. Gives the number of syncs.
fn open_copy(dir: &Path, before: &Files, kept: &Files) -> Result<usize, SimError> {
    fs::create_dir(dir).map_err(disk)?;
    for (name, bytes) in before {
        fs::write(dir.join(name), bytes).map_err(disk)?;
    }
    let persistence = SessionPersistence::open(dir).map_err(disk)?;
    let count = Rc::new(Cell::new(0));
    let hook = {
        let count = Rc::clone(&count);
        move |_: &File| {
            count.set(count.get() + 1);
            Ok(())
        }
    };
    let lengths = with_sync(Rc::new(hook), || open(&persistence));
    let lengths = lengths.map_err(|_| fail("log_creation_failed_without_a_fault"))?;
    check(lengths == lines_in(kept), "log_creation_lines_after_open")?;
    check(count.get() > 0, "log_creation_without_a_sync")?;
    Ok(count.get())
}

/// The error that the caller gives. No open gives it by itself, because no record is this large.
const fn refusal() -> StoreError {
    StoreError::RecordTooLarge { actual: 4_242, limit: 1 }
}

/// The open failed with the error that the trouble gave it.
const fn names_failed_sync(opened: &Result<(), StoreError>, trouble: Trouble) -> bool {
    match opened {
        Err(StoreError::Io { .. }) => true,
        // Only a disk that stays broken may also fail the repair.
        Err(StoreError::RollbackFailed { .. }) => matches!(trouble, Trouble::ForGood),
        _ => false,
    }
}

/// The directory after a failed open against what it was before.
fn check_left(before: &Files, kept: &Files, after: &Files) -> Result<(), SimError> {
    check(before.keys().eq(after.keys()), "log_creation_files_left")?;
    for (name, bytes) in after {
        let same = before.get(name) == Some(bytes) || kept.get(name) == Some(bytes);
        check(same, "log_creation_bytes_changed")?;
    }
    Ok(())
}

/// Let files be made and removed in `dir`, or not.
fn allow_changes(dir: &Path, are_allowed: bool) -> io::Result<()> {
    let mode = if are_allowed { 0o755 } else { 0o555 };
    fs::set_permissions(dir, fs::Permissions::from_mode(mode))
}

/// Gives the names for temporary files. The directory is read-only from the last one of `left`.
#[derive(Debug, Clone)]
struct Names {
    ids: OsTempIdPort,
    dir: PathBuf,
    left: Arc<AtomicUsize>,
    asked: Arc<AtomicBool>,
}

impl TempIdPort for Names {
    fn temp_dir(&self) -> PathBuf {
        self.ids.temp_dir()
    }

    fn owner_id(&self) -> NonZeroU32 {
        self.ids.owner_id()
    }

    fn next_seq(&self) -> u64 {
        let left = self.left.load(Ordering::Relaxed);
        self.left.store(left.saturating_sub(1), Ordering::Relaxed);
        if left == 1 {
            self.asked.store(allow_changes(&self.dir, false).is_ok(), Ordering::Relaxed);
        }
        self.ids.next_seq()
    }

    fn next_nonce(&self, attempt: u64) -> u64 {
        self.ids.next_nonce(attempt)
    }
}

/// An open in a directory that is, or became, read-only.
fn check_read_only(
    dir: &Path,
    trouble: Trouble,
    opened: &Result<(), StoreError>,
    [before, kept]: [&Files; 2],
    report: &mut LogCreationReport,
) -> Result<(), SimError> {
    let after = files(dir)?;
    // Files that were there keep their bytes, whatever happens.
    let found = |files: &Files| -> Files {
        let names = files.iter().filter(|(name, _)| before.contains_key(*name));
        names.map(|(name, bytes)| (name.clone(), bytes.clone())).collect()
    };
    check_left(before, kept, &found(&after))?;
    match opened {
        Ok(()) => {
            check(trouble != Trouble::ReadOnlyAndFails, "log_creation_failed_sync_ignored")?;
            return Ok(());
        }
        Err(StoreError::RollbackFailed { .. }) => {
            let has_new = after.keys().any(|name| !before.contains_key(name));
            check(has_new, "log_creation_nothing_to_repair")?;
            report.stuck += 1;
        }
        Err(StoreError::Io { .. }) => check_left(before, kept, &after)?,
        Err(_) => return Err(fail("log_creation_other_error")),
    }
    // A log that is left has no line, because none was written.
    for name in [EVENTS, CONTEXTS].into_iter().filter(|name| !before.contains_key(*name)) {
        let is_empty = after.get(name).is_none_or(Vec::is_empty);
        check(is_empty, "log_creation_new_log_has_bytes")?;
    }
    report.read_only += 1;
    Ok(())
}

/// What the open left behind, against what it found.
fn check_case(
    dir: &Path,
    trouble: Trouble,
    hit: bool,
    opened: &Result<(), StoreError>,
    [before, kept]: [&Files; 2],
    report: &mut LogCreationReport,
) -> Result<(), SimError> {
    check(hit, "log_creation_trouble_did_not_come")?;
    match trouble {
        Trouble::GuardRefuses | Trouble::CommitFails => {
            check(*opened == Err(refusal()), "log_creation_refusal_lost")?;
            let after = files(dir)?;
            if trouble == Trouble::GuardRefuses {
                check(after == *before, "log_creation_guard_changed_files")?;
            }
            check_left(before, kept, &after)?;
            report.refused += 1;
        }
        Trouble::Once | Trouble::ForGood => {
            check(names_failed_sync(opened, trouble), "log_creation_failed_sync_ignored")?;
            check_left(before, kept, &files(dir)?)?;
            report.rolled_back += 1;
        }
        Trouble::ReadOnly
        | Trouble::ReadOnlyAtName
        | Trouble::ReadOnlyLater
        | Trouble::ReadOnlyAndFails => {
            check_read_only(dir, trouble, opened, [before, kept], report)?;
        }
        Trouble::ReplacedEvents | Trouble::ReplacedContexts | Trouble::ReplacedDirectory => {
            check(opened.is_err(), "log_creation_opened_a_foreign_file")?;
            let foreign = if trouble == Trouble::ReplacedContexts { CONTEXTS } else { EVENTS };
            let after = files(dir)?;
            check(
                after.get(foreign).is_some_and(|bytes| bytes == FOREIGN),
                "log_creation_foreign_file_touched",
            )?;
            if trouble == Trouble::ReplacedDirectory {
                check(after.len() == 1, "log_creation_wrote_into_foreign_directory")?;
            } else {
                // The log beside it is as it was.
                let others = |files: &Files| {
                    let mut files = files.clone();
                    drop(files.remove(foreign));
                    files
                };
                check_left(&others(before), kept, &others(&after))?;
            }
            report.replaced += 1;
        }
    }
    Ok(())
}

/// Bring the trouble at sync number `at`, and say in `hit` that it came.
fn trouble_at_sync(
    trouble: Trouble,
    at: usize,
    hit: Rc<Cell<bool>>,
    dir: PathBuf,
    aside: PathBuf,
) -> SyncFn {
    let count = Cell::new(0);
    Rc::new(move |_: &File| {
        let now = count.replace(count.get() + 1);
        let broken = || Err(io::Error::other(BROKEN));
        match trouble {
            Trouble::ReadOnly
            | Trouble::ReadOnlyAtName
            | Trouble::GuardRefuses
            | Trouble::CommitFails => Ok(()),
            Trouble::ForGood if now >= at => {
                hit.set(true);
                broken()
            }
            _ if now != at => Ok(()),
            Trouble::Once => {
                hit.set(true);
                broken()
            }
            Trouble::ReadOnlyLater => {
                hit.set(true);
                allow_changes(&dir, false)
            }
            Trouble::ReadOnlyAndFails => {
                hit.set(true);
                allow_changes(&dir, false)?;
                broken()
            }
            Trouble::ForGood
            | Trouble::ReplacedEvents
            | Trouble::ReplacedContexts
            | Trouble::ReplacedDirectory => {
                hit.set(true);
                replace(&dir, &aside, trouble)
            }
        }
    })
}

fn run_case(
    root: &Path,
    case: usize,
    lines: &Files,
    rng: &mut SimRng,
    report: &mut LogCreationReport,
) -> Result<(), SimError> {
    let states = [Found::Absent, Found::Absent, Found::Whole, Found::Torn];
    let dir = root.join(format!("case-{case}"));
    let aside = root.join(format!("aside-{case}"));
    fs::create_dir(&dir).map_err(disk)?;
    let mut kept = Files::new();
    for name in [EVENTS, CONTEXTS] {
        let whole = lines.get(name).ok_or_else(|| fail("log_creation_fixture"))?;
        let state = pick(rng, &states);
        if let Some(bytes) = lay(&dir, name, state, whole, rng)? {
            let _new = kept.insert(name.to_owned(), bytes);
        }
    }
    let before = files(&dir)?;
    let trouble = pick(
        rng,
        &[
            Trouble::Once,
            Trouble::Once,
            Trouble::ForGood,
            Trouble::ReplacedEvents,
            Trouble::ReplacedContexts,
            Trouble::ReplacedDirectory,
            Trouble::ReadOnly,
            Trouble::ReadOnlyAtName,
            Trouble::ReadOnlyLater,
            Trouble::ReadOnlyAndFails,
            Trouble::GuardRefuses,
            Trouble::CommitFails,
        ],
    );
    let syncs = open_copy(&root.join(format!("copy-{case}")), &before, &kept)?;
    report.opened += 1;
    let at = rng.next_usize_below(syncs);
    let absent = 2 - before.len();
    // Without a new log there is no name to ask for.
    let at_name = trouble == Trouble::ReadOnlyAtName;
    let trouble = if at_name && absent == 0 { Trouble::ReadOnly } else { trouble };
    let left = if at_name && absent > 0 { 1 + rng.next_usize_below(absent) } else { 0 };
    let asked = Arc::new(AtomicBool::new(false));
    let names = Names {
        ids: OsTempIdPort::new(),
        dir: dir.clone(),
        left: Arc::new(AtomicUsize::new(left)),
        asked: Arc::clone(&asked),
    };
    let persistence = SessionPersistence::open_with_temp_id(&dir, names).map_err(disk)?;

    let hit = Rc::new(Cell::new(false));
    let hook = trouble_at_sync(trouble, at, Rc::clone(&hit), dir.clone(), aside);
    let refuse = || {
        hit.set(true);
        Err(refusal())
    };
    if trouble == Trouble::ReadOnly {
        hit.set(true);
        allow_changes(&dir, false).map_err(disk)?;
    }
    let opened = with_sync(hook, || match trouble {
        Trouble::GuardRefuses => persistence
            .open_session_logs_with_guard::<String, StoreError, _>(|_, _| refuse())
            .map(drop),
        Trouble::CommitFails => persistence
            .open_session_logs_with_commit::<String, StoreError, _, _, _, ()>(
                |_, _, _| Ok(()),
                |_, verify| verify().and_then(|()| refuse()),
                |()| Ok(()),
            )
            .map(drop),
        Trouble::Once
        | Trouble::ForGood
        | Trouble::ReadOnly
        | Trouble::ReadOnlyAtName
        | Trouble::ReadOnlyLater
        | Trouble::ReadOnlyAndFails
        | Trouble::ReplacedEvents
        | Trouble::ReplacedContexts
        | Trouble::ReplacedDirectory => open(&persistence).map(drop),
    });

    if trouble.is_read_only() {
        allow_changes(&dir, true).map_err(disk)?;
    }
    let hit = hit.get() || asked.load(Ordering::Relaxed);
    check_case(&dir, trouble, hit, &opened, [&before, &kept], report)?;
    if trouble.replaces() {
        return Ok(());
    }
    let lengths = open(&persistence).map_err(|_| fail("log_creation_cannot_open_again"))?;
    check(lengths == lines_in(&kept), "log_creation_lines_after_reopen")
}

/// Open session logs over seeded directories with one fault each.
pub(crate) fn run_log_creation_chaos(seed: u64) -> Result<LogCreationReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x106c_4ea7_e000_0001);
    let root = Scratch::new()?;
    let lines = template(&root.0, &mut rng)?;
    let mut report = LogCreationReport::default();
    for case in 0..CASES {
        run_case(&root.0, case, &lines, &mut rng, &mut report)?;
    }
    Ok(report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-31`).
#[test]
fn log_creation_keeps_every_file_and_meets_each_kind_of_trouble() {
    let mut total = LogCreationReport::default();
    for seed in 1u64..=6 {
        let report = run_log_creation_chaos(seed);
        assert!(report.is_ok(), "log creation seed {seed}: {report:?}");
        let report = report.unwrap_or_default();
        total.rolled_back += report.rolled_back;
        total.replaced += report.replaced;
        total.refused += report.refused;
        total.read_only += report.read_only;
        total.stuck += report.stuck;
        total.opened += report.opened;
    }
    assert!(total.rolled_back > 0 && total.replaced > 0 && total.refused > 0, "{total:?}");
    assert!(total.read_only > total.stuck && total.stuck > 0, "{total:?}");
    assert_eq!(total.opened, 6 * CASES);
}
